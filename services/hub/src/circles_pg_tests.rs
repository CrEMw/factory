use std::time::Duration;

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode},
};
use serde_json::{Value, json};
use sqlx::{PgPool, postgres::PgPoolOptions};
use tower::ServiceExt;

use crate::{app, callers, directory_identity::DirectoryIdentity, migrations, tx};

const SECRET: &str = "synthetic-hub-web-secret-for-circles";
const NODES: &str = "/api/property-graph/nodes";

async fn request(
    hub: &Router,
    user: &str,
    method: &str,
    path: &str,
    body: Value,
) -> (StatusCode, Value) {
    let response = hub
        .clone()
        .oneshot(
            Request::builder()
                .method(method)
                .uri(path)
                .header("content-type", "application/json")
                .header("authorization", format!("Bearer {SECRET}"))
                .header(callers::CALLER_HEADER, "hub-web")
                .header(tx::ACTOR_HEADER, format!("user:{user}"))
                .header(tx::ACTOR_KIND_HEADER, "human")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .unwrap();
    let response = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
    (status, response)
}

async fn read(hub: &Router, user: &str, path: &str) -> Value {
    let (status, body) = request(hub, user, "GET", path, Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{user} {path}: {body}");
    body
}

#[tokio::test]
#[ignore = "needs HUB_TEST_DB_URI: sh tools/test-graph-pg.sh"]
async fn another_circle_does_not_change_the_visible_graph() {
    let uri = std::env::var("HUB_TEST_DB_URI").unwrap();
    let admin = PgPool::connect(&uri).await.unwrap();
    let database = format!("hub_circles_{}", std::process::id());
    sqlx::query(&format!("create database {database}"))
        .execute(&admin)
        .await
        .unwrap();
    let (base, _) = uri.rsplit_once('/').unwrap();
    let scoped_uri = format!("{base}/{database}");
    let owner = PgPool::connect(&scoped_uri).await.unwrap();
    migrations::baseline().run(&owner).await.unwrap();
    sqlx::raw_sql(include_str!("../tests/mandatory_circle_authorization.sql"))
        .execute(&owner)
        .await
        .unwrap();
    sqlx::raw_sql(include_str!("../tests/node_anchored_circles.sql"))
        .execute(&owner)
        .await
        .unwrap();
    sqlx::raw_sql(include_str!(
        "../tests/policy_virtual_team_registration.sql"
    ))
    .execute(&owner)
    .await
    .unwrap();
    sqlx::query("select public.seed_instance('demo', 'Etc/UTC', 20, null, '{}')")
        .execute(&owner)
        .await
        .unwrap();
    let db = PgPoolOptions::new()
        .after_connect(|conn, _| {
            Box::pin(async move {
                sqlx::query("set role hub").execute(conn).await?;
                Ok(())
            })
        })
        .connect(&scoped_uri)
        .await
        .unwrap();
    let hub = app(
        db.clone(),
        callers::Callers::from_set(callers::CallerSet::new([("hub-web", SECRET)]).unwrap()),
    );
    for (method, path, input) in [
        ("GET", "/api/ontology", Value::Null),
        ("GET", "/api/property-graph", Value::Null),
        ("GET", "/api/graph-events", Value::Null),
        ("GET", "/api/tickets", Value::Null),
        (
            "POST",
            crate::ontology::CIRCLE_POLICY_PATH,
            json!({"expected_revision": 0, "request_key": "unauthorized", "policy": {
                "circles": [{"id": "home", "home": true}]
            }}),
        ),
        (
            "POST",
            NODES,
            json!({"label": "shared_record", "name": "Missing policy"}),
        ),
    ] {
        let response = request(&hub, "alice", method, path, input).await;
        assert_eq!(
            response.0,
            StatusCode::FORBIDDEN,
            "{method} {path}: {response:?}"
        );
    }
    sqlx::raw_sql(
        "insert into auth.\"user\" (id, name, email, \"emailVerified\", \"updatedAt\") values
           ('operator', 'Policy operator', 'operator@example.com', true, now()),
           ('alice', 'Alice', 'alice@example.com', true, now()),
           ('bob', 'Bob', 'bob@example.com', true, now());
         insert into graph.circle_policy_admin (user_id) values ('operator');",
    )
    .execute(&owner)
    .await
    .unwrap();
    assert_eq!(
        read(&hub, "operator", "/api/ontology").await,
        json!({"scoped":true,"control_only":true,"circle_policy_revision":0,"node_kinds":[],"edge_types":[]})
    );
    let operator_data = request(&hub, "operator", "GET", "/api/property-graph", Value::Null).await;
    assert_eq!(operator_data.0, StatusCode::FORBIDDEN, "{operator_data:?}");
    let operator_events = request(&hub, "operator", "GET", "/api/graph-events", Value::Null).await;
    assert_eq!(
        operator_events.0,
        StatusCode::FORBIDDEN,
        "{operator_events:?}"
    );
    let policy = json!({"expected_revision": 0, "request_key": "initial-policy", "policy": {
        "circles": [{"id":"home","home":true},{"id":"alpha","home":false},{"id":"beta","home":false}],
        "parents": [{"child":"alpha","parent":"home"},{"child":"beta","parent":"home"}],
        "memberships": [
            {"circle":"alpha","userId":"alice","canWrite":true,"agentRead":false,"canSchema":false,"isOwner":false},
            {"circle":"beta","userId":"bob","canWrite":true,"agentRead":false,"canSchema":false,"isOwner":false},
            {"circle":"home","userId":"alice","canWrite":false,"agentRead":false,"canSchema":false,"isOwner":false}
        ]
    }});
    let path = crate::ontology::CIRCLE_POLICY_PATH;
    let first = request(&hub, "operator", "POST", path, policy.clone()).await;
    assert_eq!(first, (StatusCode::OK, json!({"revision": 1})), "{first:?}");
    assert_eq!(
        request(&hub, "operator", "POST", path, policy.clone()).await,
        first
    );
    assert_eq!(
        read(&hub, "operator", "/api/ontology").await["circle_policy_revision"],
        1
    );
    sqlx::query("delete from graph.circle_policy_admin where user_id = 'operator'")
        .execute(&owner)
        .await
        .unwrap();
    let revoked_policy = request(&hub, "operator", "POST", path, policy).await;
    assert_eq!(
        revoked_policy.0,
        StatusCode::FORBIDDEN,
        "{revoked_policy:?}"
    );
    let revoked_catalog = request(&hub, "operator", "GET", "/api/ontology", Value::Null).await;
    assert_eq!(
        revoked_catalog.0,
        StatusCode::FORBIDDEN,
        "{revoked_catalog:?}"
    );

    sqlx::raw_sql(
        "insert into graph.node_kind (kind, circle_labels, writer_circle)
           values ('shared_record', array['home'], 'home');
         insert into graph.node_write_policy (kind) values ('shared_record');
         insert into graph.rel_shape (rel, src_kind, dst_kind, acyclic)
           values ('ordered_after', 'shared_record', 'shared_record', true),
                  ('related_record', 'shared_record', 'shared_record', false);",
    )
    .execute(&owner)
    .await
    .unwrap();
    let alice_record = json!({
        "label": "shared_record", "name": "Alpha record",
        "circle_labels": ["alpha"], "writer_circle": "alpha"
    });
    let (created, detail) = request(&hub, "alice", "POST", NODES, alice_record.clone()).await;
    assert_eq!(created, StatusCode::CREATED, "{detail}");
    let first_alpha = detail["id"].clone();

    let schema = read(&hub, "alice", "/api/ontology").await;
    let shapes = schema["edge_types"].as_array().unwrap();
    for (label, linkable) in [("ordered_after", false), ("related_record", true)] {
        let shape = shapes.iter().find(|r| r["label"] == label).unwrap();
        assert_eq!(shape["linkable"], linkable, "{label}");
    }
    let graph = read(&hub, "alice", "/api/property-graph").await;
    assert_eq!(graph["total"], 1);
    sqlx::query("delete from graph.circle_parent where child = 'beta' and parent = 'home'")
        .execute(&owner)
        .await
        .unwrap();
    let disconnected = request(&hub, "alice", "GET", "/api/property-graph", Value::Null).await;
    assert_eq!(disconnected.0, StatusCode::FORBIDDEN, "{disconnected:?}");
    sqlx::query("insert into graph.circle_parent (child, parent) values ('beta', 'home')")
        .execute(&owner)
        .await
        .unwrap();
    assert_eq!(graph, read(&hub, "alice", "/api/property-graph").await);
    let alice_before = read(&hub, "alice", "/api/graph-events").await;
    let bob_before = read(&hub, "bob", "/api/graph-events").await;

    sqlx::raw_sql(
        "insert into graph.node_kind (kind, circle_labels, writer_circle)
           values ('private_record', array['beta'], 'beta');
         insert into graph.node_write_policy (kind) values ('private_record');
         insert into graph.property_definition (node_kind, key, descriptor, circle_labels, writer_circle)
           values ('shared_record', 'private_rank', '{\"type\":\"integer\",\"required\":true}', array['beta'], 'beta');",
    )
    .execute(&owner)
    .await
    .unwrap();
    let mut beta_shared = json!({
        "label": "shared_record", "name": "Beta record",
        "circle_labels": ["beta"], "writer_circle": "beta"
    });
    let (invalid, detail) = request(&hub, "bob", "POST", NODES, beta_shared.clone()).await;
    assert_eq!(invalid, StatusCode::UNPROCESSABLE_ENTITY, "{detail}");
    assert!(detail.to_string().contains("private_rank"), "{detail}");
    beta_shared["properties"] = json!({"private_rank": 2});
    let (created, ranked) = request(&hub, "bob", "POST", NODES, beta_shared).await;
    assert_eq!(created, StatusCode::CREATED, "{ranked}");
    assert_eq!(ranked["properties"]["private_rank"], 2);

    let (created, private) = request(
        &hub,
        "bob",
        "POST",
        NODES,
        json!({"label": "private_record", "name": "Private record"}),
    )
    .await;
    assert_eq!(created, StatusCode::CREATED, "{private}");
    let private_id = private["id"].as_str().unwrap();

    assert_eq!(schema, read(&hub, "alice", "/api/ontology").await);
    assert_eq!(graph, read(&hub, "alice", "/api/property-graph").await);
    let mut probe = alice_record.clone();
    probe["properties"] = json!({"unknown_rank": 2});
    let unknown = request(&hub, "alice", "POST", NODES, probe.clone()).await;
    probe["properties"] = json!({"private_rank": 2});
    let hidden_property = request(&hub, "alice", "POST", NODES, probe).await;
    assert_eq!(unknown.0, StatusCode::FORBIDDEN, "{unknown:?}");
    assert_eq!(hidden_property, unknown);

    let bob_schema = read(&hub, "bob", "/api/ontology").await;
    assert!(bob_schema.to_string().contains("private_record"));
    assert!(bob_schema.to_string().contains("private_rank"));
    let bob_graph = read(&hub, "bob", "/api/property-graph").await;
    assert_eq!(bob_graph["total"], 2);
    let records = bob_graph["items"].as_array().unwrap();
    assert!(records.iter().any(|record| record["id"] == private_id));
    assert!(records.iter().any(|record| record["id"] == ranked["id"]
        && record["properties"]["private_rank"] == 2));

    let hidden = format!("/api/property-graph?id={private_id}");
    let missing = "/api/property-graph?id=00000000-0000-4000-8000-000000000001";
    assert_eq!(
        read(&hub, "alice", &hidden).await,
        read(&hub, "alice", missing).await
    );
    let historical_id: i64 =
        sqlx::query_scalar("select id from graph.node where scope_id = $1::uuid")
            .bind(private_id)
            .fetch_one(&owner)
            .await
            .unwrap();
    let historical = format!("/api/property-graph?id={historical_id}");
    assert_eq!(
        read(&hub, "bob", &historical).await,
        read(&hub, "bob", &hidden).await
    );
    assert_eq!(
        read(&hub, "alice", &historical).await,
        read(&hub, "alice", missing).await
    );
    let outside = request(&hub, "outside", "GET", "/api/property-graph", Value::Null).await;
    assert_eq!(outside.0, StatusCode::FORBIDDEN, "{outside:?}");
    // The domain routes serve the same scope: alice sees no ticket of the private circle.
    let domain = request(&hub, "alice", "GET", "/api/tickets", Value::Null).await;
    assert_eq!(domain, (StatusCode::OK, json!([])), "{domain:?}");

    let since = |page: &Value| {
        format!(
            "/api/graph-events?after={}",
            page["cursor"].as_str().unwrap()
        )
    };
    let bob_path = since(&bob_before);
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let changes = read(&hub, "bob", &bob_path).await;
            if changes["items"]
                .as_array()
                .unwrap()
                .iter()
                .any(|e| e["nodeId"] == private_id)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("Bob never received the private record change");
    let alice_changes = read(&hub, "alice", &since(&alice_before)).await;
    assert_eq!(alice_changes["items"], json!([]));
    let (created, detail) = request(&hub, "alice", "POST", NODES, alice_record).await;
    assert_eq!(created, StatusCode::CREATED, "{detail}");
    let acyclic = request(
        &hub,
        "alice",
        "POST",
        "/api/property-graph/edges",
        json!({"from":first_alpha,"to":detail["id"],"label":"ordered_after"}),
    )
    .await;
    assert_eq!(acyclic.0, StatusCode::FORBIDDEN, "{acyclic:?}");
    let unsupported = request(
        &hub,
        "alice",
        "POST",
        "/api/property-graph/edges?representation=graph",
        json!({"from":first_alpha,"to":detail["id"],"label":"ordered_after"}),
    )
    .await;
    assert_eq!(
        unsupported,
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            json!({"error":"read_only_shape"})
        )
    );
    let (status, typed) = request(
        &hub,
        "alice",
        "POST",
        "/api/property-graph/edges?representation=graph",
        json!({"from":first_alpha,"to":detail["id"],"label":"related_record","state":"confirmed",
            "expected_from_label":"shared_record","expected_to_label":"shared_record"}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{typed}");
    assert_eq!(typed["from_label"], "shared_record");
    assert_eq!(typed["to_label"], "shared_record");
    assert_eq!(typed["properties"], json!({}));
    let related = "/api/property-graph?kind=edge&label=related_record";
    assert_eq!(read(&hub, "alice", related).await["items"], json!([typed]));
    assert_eq!(read(&hub, "bob", related).await["total"], 0);

    sqlx::raw_sql(
        "update graph.circle_member set can_write = true where (circle,principal) = ('home','user:alice');
         insert into graph.circle_member (circle,principal,can_write) values ('home','user:bob',true);
         insert into graph.node (kind,key,name,circle_labels,writer_circle)
           values ('shared_record','record:home:historical-key','Historical record',array['home'],'home');",
    )
    .execute(&owner)
    .await
    .unwrap();
    let alpha_keyed = json!({
        "label": "shared_record", "name": "Alpha keyed record", "key": "reused-key",
        "circle_labels": ["alpha", "home"], "writer_circle": "home"
    });
    let alpha = request(&hub, "alice", "POST", NODES, alpha_keyed.clone()).await;
    assert_eq!(alpha.0, StatusCode::CREATED, "{alpha:?}");
    let mut reordered = alpha_keyed;
    reordered["circle_labels"] = json!(["home", "alpha"]);
    assert_eq!(
        request(&hub, "alice", "POST", NODES, reordered).await,
        (StatusCode::OK, alpha.1.clone())
    );
    let home_keyed = json!({
        "label": "shared_record", "name": "Home keyed record", "key": "reused-key",
        "circle_labels": ["home"], "writer_circle": "home"
    });
    let home_record = request(&hub, "bob", "POST", NODES, home_keyed.clone()).await;
    assert_eq!(home_record.0, StatusCode::CREATED, "{home_record:?}");
    assert_ne!(home_record.1["id"], alpha.1["id"]);
    assert_eq!(
        request(&hub, "bob", "POST", NODES, home_keyed).await,
        (StatusCode::OK, home_record.1)
    );
    let historical = json!({
        "label": "shared_record", "name": "Historical record", "key": "historical-key",
        "circle_labels": ["home"], "writer_circle": "home"
    });
    assert_eq!(
        request(&hub, "bob", "POST", NODES, historical).await.0,
        StatusCode::OK
    );

    let newest_alpha = request(
        &hub,
        "alice",
        "POST",
        NODES,
        json!({"label":"shared_record","name":"Newest alpha record",
            "circle_labels":["alpha"],"writer_circle":"alpha"}),
    )
    .await;
    assert_eq!(newest_alpha.0, StatusCode::CREATED, "{newest_alpha:?}");
    let alice_latest = read(&hub, "alice", "/api/graph-events").await;
    sqlx::query(
        "delete from graph.circle_member where (circle, principal) = ('alpha', 'user:alice')",
    )
    .execute(&owner)
    .await
    .unwrap();
    let partial = read(&hub, "alice", &since(&alice_latest)).await;
    assert_eq!(partial["items"], json!([]));
    sqlx::query("insert into graph.circle_member (circle,principal,can_write) values ('alpha','user:alice',true)")
        .execute(&owner)
        .await
        .unwrap();
    let regranted = read(&hub, "alice", &since(&partial)).await;
    assert_eq!(regranted["items"], json!([]));
    sqlx::query("delete from graph.circle_member where principal = 'user:alice'")
        .execute(&owner)
        .await
        .unwrap();
    assert_eq!(
        request(&hub, "alice", "GET", "/api/property-graph", Value::Null).await,
        outside
    );
    for path in ["/api/ontology", since(&alice_before).as_str()] {
        let revoked = request(&hub, "alice", "GET", path, Value::Null).await;
        assert_eq!(revoked.0, StatusCode::FORBIDDEN, "{path}: {revoked:?}");
    }

    let mut transaction = owner.begin().await.unwrap();
    sqlx::raw_sql(
        "select set_config('hub.actor', 'fixture', true), set_config('hub.actor_kind', 'seed', true);
         insert into public.tickets (code, project, summary) values ('sc01', 'demo', 'Scoped ticket');
         update graph.node n set circle_labels = array['home'], writer_circle = 'home'
           from graph.ticket gt join public.tickets t on t.seq = gt.ticket_seq
           where (n.account, n.id) = (gt.account, gt.node_id) and t.code = 'sc01';
         insert into plan.ticket_estimate (ticket_seq, effort_sp)
           select seq, 3 from public.tickets where code = 'sc01';
         insert into plan.ticket_wsjf (ticket_seq, business_value, time_criticality, risk_opportunity)
           select seq, 5, 3, 2 from public.tickets where code = 'sc01';",
    )
    .execute(&mut *transaction)
    .await
    .unwrap();
    transaction.commit().await.unwrap();
    let tickets = read(&hub, "bob", "/api/property-graph?label=ticket").await;
    assert_eq!(tickets["total"], 1);
    assert_eq!(tickets["items"][0]["properties"]["wsjf"], 333);
    assert_eq!(
        request(&hub, "alice", "GET", "/api/property-graph", Value::Null).await,
        outside
    );

    let bob = tx::resolve("hub-web", Some("human"), Some("user:bob")).unwrap();
    let tenant = "aa000000-0000-4000-8000-000000000001";
    let object = "bb000000-0000-4000-8000-000000000002";
    let directory: DirectoryIdentity =
        serde_json::from_value(json!({"tenant_id": tenant, "object_id": object})).unwrap();
    let mut setup = owner.begin().await.unwrap();
    tx::set_identity(&mut setup, &bob).await.unwrap();
    tx::set_fresh(&mut setup).await.unwrap();
    sqlx::raw_sql(
        "with n as (insert into graph.node (kind, key, circle_labels, writer_circle)
             values ('person', 'bob', array['beta'], 'beta') returning id)
         insert into graph.person (node_id, handle, name) select id, 'bob', 'Bob' from n;",
    )
    .execute(&mut *setup)
    .await
    .unwrap();
    sqlx::query(
        "insert into graph.person_directory_identity (handle, tenant_id, object_id, registered_by, registered_kind)
         values ('bob', $1::text::uuid, $2::text::uuid, 'user:synthetic-directory-admin', 'human')",
    )
    .bind(tenant)
    .bind(object)
    .execute(&mut *setup)
    .await
    .unwrap();
    directory.set_verified(&mut setup).await.unwrap();
    sqlx::query("insert into graph.person_login (user_id, handle) values ('bob', 'bob')")
        .execute(&mut *setup)
        .await
        .unwrap();
    setup.commit().await.unwrap();
    let mut actor_tx = db.begin().await.unwrap();
    let handle = tx::set_actor(&mut actor_tx, &bob).await.unwrap();
    assert_eq!(handle.as_deref(), Some("bob"));
    actor_tx.rollback().await.unwrap();

    let team = json!({
        "label": "virtual_team", "name": "Example virtual team", "key": "example-team",
        "circle_labels": ["beta"], "writer_circle": "beta"
    });
    let denied = request(&hub, "bob", "POST", NODES, team.clone()).await;
    assert_eq!(denied.0, StatusCode::FORBIDDEN, "{denied:?}");
    sqlx::query("insert into graph.circle_policy_admin (user_id) values ('bob')")
        .execute(&owner)
        .await
        .unwrap();
    let registered = request(&hub, "bob", "POST", NODES, team.clone()).await;
    assert_eq!(registered.0, StatusCode::CREATED, "{registered:?}");
    assert_eq!(registered.1["label"], "virtual_team");
    assert_eq!(
        request(&hub, "bob", "POST", NODES, team).await,
        (StatusCode::OK, registered.1)
    );

    drop(hub);
    db.close().await;
    owner.close().await;
    sqlx::query(&format!("drop database {database}"))
        .execute(&admin)
        .await
        .unwrap();
}
