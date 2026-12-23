//! Projects as graph records and repository membership as graph edges, on a scoped database with every baseline
//! migration. The database comes from `tools/test-graph-pg.sh` (`HUB_TEST_DB_URI`).

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode},
};
use serde_json::{Value, json};
use sqlx::{PgPool, postgres::PgPoolOptions};
use tower::ServiceExt;

use crate::{app, callers, delivery_graph, migrations, seed, tx};

const SECRET: &str = "synthetic-hub-web-secret-for-projects";
const NODES: &str = "/api/property-graph/nodes";
const EDGES: &str = "/api/property-graph/edges?representation=graph";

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
    let body = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
    (status, body)
}

async fn live_memberships(owner: &PgPool, repo: &str) -> i64 {
    sqlx::query_scalar(
        "select count(*) from graph.edge e join graph.node r on r.id = e.src \
         where r.kind = 'repository' and r.key = $1 and e.rel = 'in_project' and e.valid_to is null",
    )
    .bind(repo)
    .fetch_one(owner)
    .await
    .unwrap()
}

#[tokio::test]
#[ignore = "needs HUB_TEST_DB_URI: sh tools/test-graph-pg.sh"]
async fn projects_and_repository_membership_are_graph_writes() {
    let uri = std::env::var("HUB_TEST_DB_URI").unwrap();
    let admin = PgPool::connect(&uri).await.unwrap();
    let database = format!("hub_projects_{}", std::process::id());
    sqlx::query(sqlx::AssertSqlSafe(format!("create database {database}")))
        .execute(&admin)
        .await
        .unwrap();
    let (base, _) = uri.rsplit_once('/').unwrap();
    let scoped_uri = format!("{base}/{database}");
    let owner = PgPool::connect(&scoped_uri).await.unwrap();
    migrations::baseline().run(&owner).await.unwrap();
    sqlx::query("select public.seed_instance('acme', 'Etc/UTC', 20, null, '{}')")
        .execute(&owner)
        .await
        .unwrap();
    sqlx::raw_sql(
        "insert into auth.\"user\" (id, name, email, \"emailVerified\", \"updatedAt\") values
           ('alice', 'Alice', 'alice@example.com', true, now()),
           ('bob', 'Bob', 'bob@example.com', true, now());
         insert into graph.circle (id, home) values ('home', true), ('beta', false);
         insert into graph.circle_parent (child, parent) values ('beta', 'home');
         insert into graph.circle_member (circle, principal, can_write) values
           ('home', 'user:alice', true), ('home', 'user:bob', false), ('beta', 'user:bob', true);
         select set_config('hub.actor', 'fixture', false), set_config('hub.actor_kind', 'seed', false);
         insert into graph.node (kind, key, circle_labels, writer_circle) values
           ('repository', 'https://github.com/acme/widgets', array['home'], 'home');",
    )
    .execute(&owner)
    .await
    .unwrap();

    // Only the project kind opens for generic writes, and every project key stays a slug, also from an older Hub.
    for statement in [
        "insert into graph.node_write_policy (kind) values ('ticket')",
        "insert into graph.node (kind, key, circle_labels, writer_circle) \
         values ('project', 'scoped-record:home:widgets', array['home'], 'home')",
    ] {
        let error = sqlx::query(statement).execute(&owner).await.unwrap_err();
        assert_eq!(
            error.as_database_error().and_then(|e| e.code()).as_deref(),
            Some("GPRVL"),
            "{statement}"
        );
    }

    // The ontology seed declares installation properties once; a repeat adds nothing, a different type conflicts.
    let ontology = r#"{"properties":[{"nodeKind":"project","key":"code","type":"string"},
        {"nodeKind":"project","key":"url","type":"string"}]}"#;
    seed::apply_ontology(&owner, Some(ontology)).await.unwrap();
    seed::apply_ontology(&owner, Some(ontology)).await.unwrap();
    let (definitions, revision): (i64, i32) = sqlx::query_as(
        "select (select count(*) from graph.property_definition \
            where account = 'acme' and node_kind = 'project' and key in ('code', 'url')), \
         (select revision from graph.ontology_revision)",
    )
    .fetch_one(&owner)
    .await
    .unwrap();
    assert_eq!((definitions, revision), (2, 1));
    let conflict = r#"{"properties":[{"nodeKind":"project","key":"code","type":"integer"}]}"#;
    assert!(seed::apply_ontology(&owner, Some(conflict)).await.is_err());
    assert!(
        seed::apply_ontology(&owner, Some(r#"{"nodeKinds":[]}"#))
            .await
            .is_err()
    );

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

    let catalog = request(&hub, "alice", "GET", "/api/ontology", Value::Null)
        .await
        .1;
    let project = catalog["node_kinds"]
        .as_array()
        .unwrap()
        .iter()
        .find(|kind| kind["label"] == "project")
        .unwrap();
    assert_eq!(project["writable"], true, "{project}");
    let membership = catalog["edge_types"]
        .as_array()
        .unwrap()
        .iter()
        .find(|shape| shape["label"] == "in_project" && shape["from"] == "repository")
        .unwrap();
    assert_eq!(membership["linkable"], true, "{membership}");

    let widgets = json!({"label": "project", "name": "Widgets", "key": "widgets",
        "properties": {"code": "WID"}, "circle_labels": ["home"], "writer_circle": "home"});
    let (status, created) = request(&hub, "alice", "POST", NODES, widgets.clone()).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    assert_eq!(created["properties"]["code"], "WID");
    let project_id = created["id"].as_str().unwrap().to_owned();
    let replay = request(&hub, "alice", "POST", NODES, widgets.clone()).await;
    assert_eq!(replay, (StatusCode::OK, created.clone()));
    let key: String =
        sqlx::query_scalar("select key from graph.node where kind = 'project' and id::text = $1")
            .bind(&project_id)
            .fetch_one(&owner)
            .await
            .unwrap();
    assert_eq!(
        key, "widgets",
        "tickets and plans refer to the project slug"
    );

    for (input, want) in [
        (json!({"key": "Widgets"}), StatusCode::BAD_REQUEST),
        (json!({"key": null}), StatusCode::BAD_REQUEST),
        (
            json!({"key": "gadgets", "properties": {"code": 5}}),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
    ] {
        let mut body = widgets.clone();
        body.as_object_mut()
            .unwrap()
            .extend(input.as_object().unwrap().clone());
        let response = request(&hub, "alice", "POST", NODES, body).await;
        assert_eq!(response.0, want, "{input}: {response:?}");
    }
    let denied = request(
        &hub,
        "bob",
        "POST",
        NODES,
        json!({"label": "project", "name": "Gadgets", "key": "gadgets",
            "circle_labels": ["home"], "writer_circle": "home"}),
    )
    .await;
    assert_eq!(denied.0, StatusCode::FORBIDDEN, "{denied:?}");

    // Squatting: circle labels outside the caller's writable circles are refused by the same check as any write.
    let project_in = |key: &str, circle: &str| json!({"label": "project", "name": key, "key": key, "circle_labels": [circle], "writer_circle": circle});
    let squat = request(
        &hub,
        "alice",
        "POST",
        NODES,
        project_in("beta-squat", "beta"),
    )
    .await;
    assert_eq!(squat.0, StatusCode::FORBIDDEN, "{squat:?}");
    // A writer of a child circle cannot claim an installation-wide slug: projects belong to the home circle.
    let scoped_claim = request(&hub, "bob", "POST", NODES, project_in("beta-claim", "beta")).await;
    assert_eq!(scoped_claim, squat, "{scoped_claim:?}");
    let squatted: bool = sqlx::query_scalar(
        "select exists (select from graph.node where kind = 'project' and key in ('beta-squat', 'beta-claim'))",
    )
    .fetch_one(&owner)
    .await
    .unwrap();
    assert!(!squatted);
    // A slug taken by a project the caller cannot see answers exactly like an unauthorized write.
    sqlx::raw_sql(
        "select set_config('hub.actor', 'fixture', false), set_config('hub.actor_kind', 'seed', false);
         insert into graph.node (kind, key, circle_labels, writer_circle) values
           ('project', 'hidden-slug', array['beta'], 'home'), ('project', 'beta-owned', array['beta'], 'beta');",
    )
    .execute(&owner)
    .await
    .unwrap();
    let probe = request(
        &hub,
        "alice",
        "POST",
        NODES,
        project_in("hidden-slug", "home"),
    )
    .await;
    assert_eq!(
        probe, squat,
        "a hidden project slug must not be an existence oracle"
    );
    // A visible conflict still reports the conflict.
    let mut renamed = widgets.clone();
    renamed["name"] = json!("Other widgets");
    let visible = request(&hub, "alice", "POST", NODES, renamed).await;
    assert_eq!(visible.0, StatusCode::CONFLICT, "{visible:?}");

    let node = format!("{NODES}/{project_id}");
    let (status, updated) = request(
        &hub,
        "alice",
        "PATCH",
        &node,
        json!({"name": "Widget platform", "properties": {"url": "https://example.com/widgets"}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    assert_eq!(updated["name"], "Widget platform");
    assert_eq!(
        updated["properties"],
        json!({"code": "WID", "url": "https://example.com/widgets"})
    );
    let denied = request(&hub, "bob", "PATCH", &node, json!({"name": "Renamed"})).await;
    assert_eq!(denied.0, StatusCode::NOT_FOUND, "{denied:?}");

    // Membership: a writer connects and disconnects it; the closed edge stays as history.
    let repo_id: String = sqlx::query_scalar(
        "select id::text from graph.node where kind = 'repository' and key = 'https://github.com/acme/widgets'",
    )
    .fetch_one(&owner)
    .await
    .unwrap();
    let link = json!({"from": repo_id, "to": project_id, "label": "in_project",
        "expected_from_label": "repository", "expected_to_label": "project"});
    let denied = request(&hub, "bob", "POST", EDGES, link.clone()).await;
    assert_eq!(denied.0, StatusCode::FORBIDDEN, "{denied:?}");
    let (status, edge) = request(&hub, "alice", "POST", EDGES, link.clone()).await;
    assert_eq!(status, StatusCode::CREATED, "{edge}");
    let edge_path = format!("/api/property-graph/edges/{}", edge["id"].as_str().unwrap());
    let denied = request(
        &hub,
        "bob",
        "PATCH",
        &edge_path,
        json!({"reason": "removed"}),
    )
    .await;
    assert_eq!(denied.0, StatusCode::FORBIDDEN, "{denied:?}");
    let (status, closed) = request(
        &hub,
        "alice",
        "PATCH",
        &edge_path,
        json!({"reason": "removed"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{closed}");
    assert_eq!(closed["changed"], true);
    let (closed_edges, closed_by): (i64, Option<String>) = sqlx::query_as(
        "select count(*), max(closed_by) from graph.edge \
         where rel = 'in_project' and src_kind = 'repository' and valid_to is not null",
    )
    .fetch_one(&owner)
    .await
    .unwrap();
    assert_eq!(
        (closed_edges, closed_by.as_deref()),
        (1, Some("user:alice"))
    );

    // The delivery seed never resurrects a membership closed through the graph, places a new repository once,
    // and without a project only imports delivery records.
    let delivery = json!({"project": "widgets", "repositories": [
        {"name": "acme/widgets"}, {"name": "acme/widgets-api"}
    ]})
    .to_string();
    for _ in 0..2 {
        delivery_graph::seed(&owner, Some(&delivery)).await.unwrap();
    }
    assert_eq!(
        live_memberships(&owner, "https://github.com/acme/widgets").await,
        0
    );
    assert_eq!(
        live_memberships(&owner, "https://github.com/acme/widgets-api").await,
        1
    );
    // The seed resolves a project by its slug and the home writer circle, not by the slug alone.
    let circle_owned =
        json!({"project": "beta-owned", "repositories": [{"name": "acme/beta-tools"}]}).to_string();
    assert!(
        delivery_graph::seed(&owner, Some(&circle_owned))
            .await
            .is_err()
    );
    assert_eq!(
        live_memberships(&owner, "https://github.com/acme/beta-tools").await,
        0
    );
    let unassigned = json!({"repositories": [{"name": "acme/gadgets"}]}).to_string();
    delivery_graph::seed(&owner, Some(&unassigned))
        .await
        .unwrap();
    let (repositories, memberships): (i64, i64) = sqlx::query_as(
        "select count(*), count(e.id) from graph.node r \
         left join graph.edge e on e.src = r.id and e.rel = 'in_project' \
         where r.kind = 'repository' and r.key = 'https://github.com/acme/gadgets'",
    )
    .fetch_one(&owner)
    .await
    .unwrap();
    assert_eq!((repositories, memberships), (1, 0));

    db.close().await;
    owner.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "drop database {database} with (force)"
    )))
    .execute(&admin)
    .await
    .unwrap();
}
