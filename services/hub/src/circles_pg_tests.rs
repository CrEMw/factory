use std::time::Duration;

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode},
};
use serde_json::{Value, json};
use sqlx::{PgPool, postgres::PgPoolOptions};
use tower::ServiceExt;

use crate::{app, callers, migrations, tx};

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
    sqlx::raw_sql(
        "select public.seed_instance('demo', 'Etc/UTC', 20, null, '{}');
         insert into graph.circle (id, home) values ('home', true), ('alpha', false), ('beta', false);
         insert into graph.circle_parent (child, parent) values ('alpha', 'home'), ('beta', 'home');
         insert into graph.circle_member (circle, principal, can_write) values
           ('alpha', 'user:alice', true), ('beta', 'user:bob', true);
         insert into graph.node_kind (kind, circle_labels, writer_circle)
           values ('shared_record', array['home'], 'home');
         insert into graph.node_write_policy (kind) values ('shared_record');
         insert into graph.rel_shape (rel, src_kind, dst_kind, acyclic)
           values ('ordered_after', 'shared_record', 'shared_record', true),
                  ('related_record', 'shared_record', 'shared_record', false);",
    )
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
    let outside = request(&hub, "outside", "GET", "/api/property-graph", Value::Null).await;
    assert!(
        outside.0 == StatusCode::FORBIDDEN || outside.1["total"] == 0,
        "{outside:?}"
    );
    let legacy = request(&hub, "alice", "GET", "/api/tickets", Value::Null).await;
    assert_eq!(legacy.0, StatusCode::FORBIDDEN, "{legacy:?}");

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

    sqlx::query(
        "delete from graph.circle_member where (circle, principal) = ('alpha', 'user:alice')",
    )
    .execute(&owner)
    .await
    .unwrap();
    assert_eq!(
        request(&hub, "alice", "GET", "/api/property-graph", Value::Null).await,
        outside
    );
    let revoked = read(&hub, "alice", "/api/ontology").await;
    assert!(schema.to_string().contains("shared_record"));
    assert_eq!(revoked["node_kinds"], json!([]));

    let mut transaction = owner.begin().await.unwrap();
    sqlx::raw_sql(
        "select set_config('hub.actor', 'fixture', true), set_config('hub.actor_kind', 'seed', true);
         insert into public.tickets (code, project, summary) values ('sc01', 'demo', 'Scoped ticket');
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

    drop(hub);
    db.close().await;
    owner.close().await;
    sqlx::query(&format!("drop database {database}"))
        .execute(&admin)
        .await
        .unwrap();
}
