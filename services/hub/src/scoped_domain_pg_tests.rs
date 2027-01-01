//! The domain API (tickets, estimates, WSJF, plans, documents, mailbox) under mandatory circle authorization, on a
//! scoped database with every baseline migration. The database comes from `tools/test-graph-pg.sh` (`HUB_TEST_DB_URI`).

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode},
};
use serde_json::{Value, json};
use sqlx::{PgPool, postgres::PgPoolOptions};
use tower::ServiceExt;

use crate::{app, callers, migrations, plan, seed, tx};

pub(crate) const WEB: &str = "synthetic-hub-web-secret-for-scoped-domain";
const WIDGETS: &str = "synthetic-docs-widgets-secret-for-scoped-domain";
const APPS: &str = "synthetic-docs-apps-secret-for-scoped-domain";
const REPOSITORIES: &str = "[[repository]]\nrepo = \"acme/widgets\"\nproject = \"widgets\"\ncaller = \"docs-widgets\"\n\n\
     [[repository]]\nrepo = \"acme/apps\"\nproject = \"apps\"\ncaller = \"docs-apps\"\n";
const REVISION: &str = "0123456789abcdef0123456789abcdef01234567";
const TENANT: &str = "aa000000-0000-4000-8000-000000000001";
const DORA: &str = "bb000000-0000-4000-8000-000000000001";
const ERIN: &str = "bb000000-0000-4000-8000-000000000002";

pub(crate) async fn send(hub: &Router, request: Request<Body>) -> (StatusCode, Value) {
    let response = hub.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .unwrap();
    let body = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
    (status, body)
}

/// A hub-web call for a signed-in user: `kind` is `human` or `agent`.
pub(crate) async fn call(
    hub: &Router,
    user: &str,
    kind: &str,
    method: &str,
    path: &str,
    body: Value,
) -> (StatusCode, Value) {
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header("authorization", format!("Bearer {WEB}"))
        .header(callers::CALLER_HEADER, "hub-web")
        .header(tx::ACTOR_HEADER, format!("user:{user}"))
        .header(tx::ACTOR_KIND_HEADER, kind);
    if kind == "agent" {
        request = request.header(
            tx::ACTOR_META_HEADER,
            r#"{"claim":{"why":"Scoped domain API test.","session":"s-1"}}"#,
        );
    }
    let body = if body.is_null() {
        Body::empty()
    } else {
        request = request.header("content-type", "application/json");
        Body::from(body.to_string())
    };
    send(hub, request.body(body).unwrap()).await
}

async fn ok(hub: &Router, user: &str, kind: &str, method: &str, path: &str, body: Value) -> Value {
    let (status, out) = call(hub, user, kind, method, path, body).await;
    assert!(
        status.is_success(),
        "{user} {kind} {method} {path}: {status} {out}"
    );
    out
}

async fn sync(hub: &Router, caller: &str, secret: &str, repo: &str) -> StatusCode {
    let documents =
        json!([{"path": "docs/superpowers/specs/scoped.md", "body": "# Scoped spec\n"}]);
    sync_documents(hub, caller, secret, repo, documents).await.0
}

async fn sync_documents(
    hub: &Router,
    caller: &str,
    secret: &str,
    repo: &str,
    documents: Value,
) -> (StatusCode, Value) {
    let snapshot = json!({"repo": repo, "revision": REVISION, "ancestors": [REVISION], "documents": documents});
    let request = Request::post("/api/documents/sync")
        .header("authorization", format!("Bearer {secret}"))
        .header(callers::CALLER_HEADER, caller)
        .header("content-type", "application/json")
        .body(Body::from(snapshot.to_string()))
        .unwrap();
    send(hub, request).await
}

/// A fresh hub-web call of a human with a verified directory sign-in.
async fn login(hub: &Router, user: &str, path: &str, object_id: &str) -> (StatusCode, Value) {
    let request = Request::post(path)
        .header("authorization", format!("Bearer {WEB}"))
        .header(callers::CALLER_HEADER, "hub-web")
        .header(tx::ACTOR_HEADER, format!("user:{user}"))
        .header(tx::ACTOR_KIND_HEADER, "human")
        .header(tx::FRESH_HEADER, "1")
        .header("x-hub-entra-tenant-id", TENANT)
        .header("x-hub-entra-object-id", object_id)
        .header("content-type", "application/json")
        .body(Body::from(json!({"handle": "dora"}).to_string()))
        .unwrap();
    send(hub, request).await
}

pub(crate) async fn fixture(prefix: &str) -> (PgPool, String, PgPool, PgPool, Router) {
    fixture_at(prefix, None).await
}

/// With a version, stop at that migration and own the schema as an ordinary role, as an installation does.
pub(crate) async fn fixture_at(
    prefix: &str,
    version: Option<i64>,
) -> (PgPool, String, PgPool, PgPool, Router) {
    let _ = tracing_subscriber::fmt().with_test_writer().try_init();
    let uri = std::env::var("HUB_TEST_DB_URI").unwrap();
    let admin = PgPool::connect(&uri).await.unwrap();
    let database = format!("hub_{prefix}_{}", std::process::id());
    sqlx::query(sqlx::AssertSqlSafe(format!("create database {database}")))
        .execute(&admin)
        .await
        .unwrap();
    let (base, _) = uri.rsplit_once('/').unwrap();
    let scoped_uri = format!("{base}/{database}");
    let mut owner = PgPool::connect(&scoped_uri).await.unwrap();
    let mut migrator = migrations::baseline();
    if let Some(version) = version {
        let role = format!("{database}_owner");
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "create role {role} nosuperuser createrole; grant hub, hub_web to {role} with admin option;
             alter database {database} owner to {role}"
        )))
        .execute(&owner)
        .await
        .unwrap();
        owner = PgPoolOptions::new()
            .after_connect(move |conn, _| {
                let set = format!("set role {role}");
                Box::pin(async move {
                    sqlx::query(sqlx::AssertSqlSafe(set.as_str()))
                        .execute(conn)
                        .await?;
                    Ok(())
                })
            })
            .connect(&scoped_uri)
            .await
            .unwrap();
        migrator.migrations = migrator
            .iter()
            .filter(|m| m.version <= version)
            .cloned()
            .collect();
    }
    migrator.run(&owner).await.unwrap();
    sqlx::query("select public.seed_instance('acme', 'Etc/UTC', 20, null, '{docs/superpowers}')")
        .execute(&owner)
        .await
        .unwrap();
    sqlx::raw_sql(
        "insert into auth.\"user\" (id, name, email, \"emailVerified\", \"updatedAt\") values
           ('operator', 'Operator', 'operator@example.com', true, now()),
           ('alice', 'Alice', 'alice@example.com', true, now()),
           ('bob', 'Bob', 'bob@example.com', true, now()),
           ('carol', 'Carol', 'carol@example.com', true, now()),
           ('mallory', 'Mallory', 'mallory@example.com', true, now());
         insert into graph.circle_policy_admin (user_id) values ('operator');",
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
        callers::Callers::from_set(
            callers::CallerSet::new([
                ("hub-web", WEB),
                ("docs-widgets", WIDGETS),
                ("docs-apps", APPS),
            ])
            .unwrap(),
        ),
    );

    (admin, database, owner, db, hub)
}

#[tokio::test]
#[ignore = "needs HUB_TEST_DB_URI: sh tools/test-graph-pg.sh"]
async fn domain_routes_follow_circle_grants() {
    let (admin, database, owner, db, hub) = fixture("scoped_domain").await;
    // Before a policy exists, the domain routes stay closed.
    let (status, _) = call(&hub, "alice", "human", "GET", "/api/tickets", Value::Null).await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // agentWrite is a membership grant of its own, and it requires canWrite.
    let member = |user: &str, write: bool, agent_write: Option<bool>| {
        let mut m = json!({"circle": "home", "userId": user, "canWrite": write, "agentRead": true,
            "canSchema": false, "isOwner": false});
        if let Some(agent_write) = agent_write {
            m["agentWrite"] = json!(agent_write);
        }
        m
    };
    let policy = |key: &str, memberships: Vec<Value>| {
        json!({"expected_revision": 0, "request_key": key, "policy": {
            "circles": [{"id": "home", "home": true}],
            "memberships": memberships
        }})
    };
    let path = crate::ontology::CIRCLE_POLICY_PATH;
    let (status, _) = call(
        &hub,
        "operator",
        "human",
        "POST",
        path,
        policy("invalid", vec![member("carol", false, Some(true))]),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let grants = policy(
        "domain-policy",
        vec![
            member("alice", true, Some(true)),
            member("bob", true, Some(false)),
            member("carol", true, None),
        ],
    );
    let first = call(&hub, "operator", "human", "POST", path, grants.clone()).await;
    assert_eq!(first, (StatusCode::OK, json!({"revision": 1})), "{first:?}");
    assert_eq!(
        call(&hub, "operator", "human", "POST", path, grants).await,
        first
    );
    let stored: Vec<(String, bool)> = sqlx::query_as(
        "select principal, agent_write from graph.circle_member where circle = 'home' order by principal",
    )
    .fetch_all(&owner)
    .await
    .unwrap();
    assert_eq!(
        stored,
        [
            ("user:alice".to_owned(), true),
            ("user:bob".to_owned(), false),
            ("user:carol".to_owned(), false)
        ]
    );

    // Seeds go in with `hub migrate` as the schema owner; their records land in the home circle.
    let seeds = seed::Seeds {
        repositories: Some(REPOSITORIES.to_owned()),
        ..seed::Seeds::load(Some(&seed::example_dir()), true).unwrap()
    };
    seed::apply_domain(&owner, &seeds).await.unwrap();
    let unlabeled: (i64, i64, i64) = sqlx::query_as(
        "select (select count(*) from graph.node where kind in ('person', 'component', 'project') \
                 and circle_labels is null), \
                (select count(*) from graph.edge where circle_labels is null), \
                (select count(*) from graph.edge where rel = 'component_of')",
    )
    .fetch_one(&owner)
    .await
    .unwrap();
    assert_eq!(unlabeled.0, 0);
    assert_eq!(
        unlabeled.1, 0,
        "seeded edges carry the labels of their endpoints"
    );
    assert!(
        unlabeled.2 > 0,
        "the example seeds link components to projects"
    );

    // A human with canWrite creates and updates a ticket, and sets its estimate and WSJF.
    let created = ok(
        &hub,
        "carol",
        "human",
        "POST",
        "/api/tickets",
        json!({"project": "widgets", "summary": "Human ticket"}),
    )
    .await;
    let human = created["code"].as_str().unwrap().to_owned();
    ok(
        &hub,
        "carol",
        "human",
        "PATCH",
        &format!("/api/tickets/{human}"),
        json!({"status": "doing"}),
    )
    .await;
    ok(
        &hub,
        "carol",
        "human",
        "PUT",
        &format!("/api/tickets/{human}/estimate"),
        json!({"effort_sp": 3}),
    )
    .await;
    let wsjf = ok(
        &hub,
        "carol",
        "human",
        "PUT",
        &format!("/api/tickets/{human}/wsjf"),
        json!({"business_value": 5, "time_criticality": 3, "risk_opportunity": 2}),
    )
    .await;
    assert_eq!(wsjf["cost_of_delay"], json!(10));

    // An agent with agentWrite does the same.
    let created = ok(
        &hub,
        "alice",
        "agent",
        "POST",
        "/api/tickets",
        json!({"project": "widgets", "summary": "Agent ticket"}),
    )
    .await;
    let agent = created["code"].as_str().unwrap().to_owned();
    ok(
        &hub,
        "alice",
        "agent",
        "PATCH",
        &format!("/api/tickets/{agent}"),
        json!({"summary": "Agent ticket, edited"}),
    )
    .await;
    ok(
        &hub,
        "alice",
        "agent",
        "PUT",
        &format!("/api/tickets/{agent}/estimate"),
        json!({"effort_sp": 2}),
    )
    .await;
    ok(
        &hub,
        "alice",
        "agent",
        "PUT",
        &format!("/api/tickets/{agent}/wsjf"),
        json!({"business_value": 3, "time_criticality": 2, "risk_opportunity": 1}),
    )
    .await;
    let edge = json!({"src": {"kind": "ticket", "key": agent}, "rel": "part_of", "dst": {"kind": "ticket", "key": human}});
    ok(&hub, "alice", "agent", "POST", "/api/edges", edge).await;

    // The refusal of a cycle does not name its path to an actor who does not see every circle.
    let side = json!({"expected_revision": 1, "request_key": "side-circle", "policy": {
        "circles": [{"id": "side", "home": false}], "parents": [{"child": "side", "parent": "home"}]
    }});
    assert_eq!(
        call(&hub, "operator", "human", "POST", path, side).await,
        (StatusCode::OK, json!({"revision": 2}))
    );
    let blocks = json!({"src": {"kind": "ticket", "key": human}, "rel": "blocks", "dst": {"kind": "ticket", "key": agent}});
    let (status, out) = call(&hub, "carol", "human", "POST", "/api/edges", blocks).await;
    assert_eq!(
        (status, out),
        (StatusCode::CONFLICT, json!({"error": "cycle", "path": []}))
    );

    // An agent without agentWrite reads, but every write is refused. A human with the same membership writes.
    // The scope seed also created the root ticket of its example scope in the home circle.
    let tickets = ok(&hub, "bob", "agent", "GET", "/api/tickets", Value::Null).await;
    let mut codes: Vec<&str> = tickets
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["code"].as_str().unwrap())
        .collect();
    codes.sort_unstable();
    let mut want = vec![human.as_str(), agent.as_str(), "w1"];
    want.sort_unstable();
    assert_eq!(codes, want);
    for (method, path, body) in [
        (
            "POST",
            "/api/tickets".to_owned(),
            json!({"project": "widgets", "summary": "Refused"}),
        ),
        (
            "PATCH",
            format!("/api/tickets/{human}"),
            json!({"summary": "Refused"}),
        ),
        (
            "PUT",
            format!("/api/tickets/{human}/estimate"),
            json!({"effort_sp": 5}),
        ),
        (
            "PUT",
            format!("/api/tickets/{human}/wsjf"),
            json!({"business_value": 1, "time_criticality": 1, "risk_opportunity": 1}),
        ),
    ] {
        let (status, out) = call(&hub, "bob", "agent", method, &path, body).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{method} {path}: {out}");
    }
    ok(
        &hub,
        "bob",
        "human",
        "PATCH",
        &format!("/api/tickets/{human}"),
        json!({"body": "Human edit"}),
    )
    .await;

    // A reader outside the circle sees nothing: the routes refuse, and row security hides every row.
    for path in [
        "/api/tickets",
        "/api/backlog",
        "/api/scopes",
        "/api/documents",
    ] {
        let (status, _) = call(&hub, "mallory", "human", "GET", path, Value::Null).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{path}");
    }
    let mut outside = tx::begin(
        &db,
        &tx::Actor {
            id: "user:mallory".into(),
            kind: "human".into(),
            meta: None,
        },
    )
    .await
    .unwrap();
    let visible: (i64, i64, i64) = sqlx::query_as(
        "select (select count(*) from tickets), (select count(*) from plan.ticket_estimate), \
         (select count(*) from plan.scope)",
    )
    .fetch_one(&mut *outside)
    .await
    .unwrap();
    assert_eq!(visible, (0, 0, 0));
    drop(outside);

    // The plan service recomputes a scope under its own actor; members read the stored plan.
    ok(
        &hub,
        "carol",
        "human",
        "POST",
        "/api/scopes",
        json!({"root": human}),
    )
    .await;
    let today = chrono::Utc::now().date_naive();
    assert!(plan::recompute_dirty(&db, today).await.unwrap() >= 1);
    let stored = ok(
        &hub,
        "alice",
        "agent",
        "GET",
        &format!("/api/plan/{human}"),
        Value::Null,
    )
    .await;
    assert_eq!(
        (&stored["source"], &stored["pending"]),
        (&json!("stored"), &json!(false))
    );
    let backlog = ok(&hub, "bob", "agent", "GET", "/api/backlog", Value::Null).await;
    assert_eq!(backlog["scopes"].as_array().unwrap().len(), 2, "{backlog}");

    // Document sync: a docs caller writes only its own repository; the new facts land in the home circle.
    assert_eq!(
        sync(&hub, "docs-widgets", WIDGETS, "acme/widgets").await,
        StatusCode::OK
    );
    assert_eq!(
        sync(&hub, "docs-widgets", WIDGETS, "acme/apps").await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        sync(&hub, "docs-apps", APPS, "acme/widgets").await,
        StatusCode::FORBIDDEN
    );
    let documents = ok(&hub, "carol", "human", "GET", "/api/documents", Value::Null).await;
    assert_eq!(documents.as_array().unwrap().len(), 1, "{documents}");
    let mut hub_role = tx::begin(
        &db,
        &tx::Actor {
            id: "user:carol".into(),
            kind: "human".into(),
            meta: None,
        },
    )
    .await
    .unwrap();
    let direct = sqlx::query("select public.sync_repository_documents('{}'::jsonb)")
        .execute(&mut *hub_role)
        .await;
    assert!(
        direct.is_err(),
        "an invoker sync without the bound caller fails"
    );
    drop(hub_role);

    // The registry and its sync state show on the document page of a home reader.
    let page = ok(
        &hub,
        "carol",
        "human",
        "GET",
        "/api/document-page",
        Value::Null,
    )
    .await;
    let repos = page["repos"].as_array().unwrap();
    assert_eq!(repos.len(), 2, "{page}");
    assert!(
        repos.iter().any(|r| r["revision"] == json!(REVISION)),
        "{page}"
    );

    // A document that nobody changed for a year is stale until someone who writes in its circle checks it (migration 1062).
    let document = page["items"][0].clone();
    sqlx::query("update public.documents set synced_at = now() - interval '1 year' where repo = $1 and path = $2")
        .bind(document["repo"].as_str())
        .bind(document["path"].as_str())
        .execute(&owner)
        .await
        .unwrap();
    let stale = || async {
        let path = "/api/document-page?stale=90";
        ok(&hub, "carol", "human", "GET", path, Value::Null).await["total"].clone()
    };
    assert_eq!(stale().await, 1);
    let check = json!({"repo": document["repo"], "path": document["path"]});
    for (user, kind, body, want) in [
        ("bob", "agent", &check, StatusCode::FORBIDDEN),
        ("mallory", "human", &check, StatusCode::FORBIDDEN),
        (
            "carol",
            "human",
            &json!({"repo": "a/b", "path": "none.md"}),
            StatusCode::NOT_FOUND,
        ),
        ("carol", "human", &check, StatusCode::NO_CONTENT),
    ] {
        let path = "/api/document-check";
        let (status, out) = call(&hub, user, kind, "POST", path, body.clone()).await;
        assert_eq!(status, want, "{user}: {out}");
    }
    assert_eq!(stale().await, 0);

    // People and components: a writer of the home circle creates them; an agent, a reader without canWrite and an
    // actor outside the circle are refused.
    ok(
        &hub,
        "carol",
        "human",
        "POST",
        "/api/people",
        json!({"handle": "dora", "name": "Dora"}),
    )
    .await;
    ok(
        &hub,
        "carol",
        "human",
        "POST",
        "/api/people",
        json!({"handle": "erin", "name": "Erin"}),
    )
    .await;
    ok(
        &hub,
        "carol",
        "human",
        "POST",
        "/api/components",
        json!({"slug": "gears", "title": "Gears"}),
    )
    .await;
    for (user, kind, path, body) in [
        (
            "alice",
            "agent",
            "/api/people",
            json!({"handle": "fay", "name": "Fay"}),
        ),
        (
            "mallory",
            "human",
            "/api/people",
            json!({"handle": "fay", "name": "Fay"}),
        ),
        (
            "mallory",
            "human",
            "/api/components",
            json!({"slug": "cogs", "title": "Cogs"}),
        ),
    ] {
        let (status, out) = call(&hub, user, kind, "POST", path, body).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{user} {path}: {out}");
    }
    let reader = json!({"expected_revision": 2, "request_key": "reader", "policy": {
        "memberships": [member("dave", false, None)]
    }});
    sqlx::query(
        "insert into auth.\"user\" (id, name, email, \"emailVerified\", \"updatedAt\") \
         values ('dave', 'Dave', 'dave@example.com', true, now())",
    )
    .execute(&owner)
    .await
    .unwrap();
    assert_eq!(
        call(&hub, "operator", "human", "POST", path, reader).await,
        (StatusCode::OK, json!({"revision": 3}))
    );
    let (status, out) = call(
        &hub,
        "dave",
        "human",
        "POST",
        "/api/components",
        json!({"slug": "cogs", "title": "Cogs"}),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{out}");

    // Login bindings: a human binds and retires only its own login, for a person it sees.
    sqlx::query(
        "insert into graph.person_directory_identity (handle, tenant_id, object_id, registered_by, registered_kind) \
         values ('dora', $1::uuid, $2::uuid, 'user:operator', 'human'), \
                ('erin', $1::uuid, $3::uuid, 'user:operator', 'human')",
    )
    .bind(TENANT)
    .bind(DORA)
    .bind(ERIN)
    .execute(&owner)
    .await
    .unwrap();
    let (status, out) = login(&hub, "carol", "/api/people/logins", DORA).await;
    assert_eq!(status, StatusCode::CREATED, "{out}");
    let (status, out) = login(&hub, "alice", "/api/people/logins/dora/retire", DORA).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{out}");
    let (status, out) = login(&hub, "carol", "/api/people/logins/dora/retire", DORA).await;
    assert_eq!(status, StatusCode::OK, "{out}");
    let mut outsider = tx::begin(
        &db,
        &tx::Actor {
            id: "user:mallory".into(),
            kind: "human".into(),
            meta: None,
        },
    )
    .await
    .unwrap();
    // The person exists, but row security hides it from an actor outside the circle.
    sqlx::query(
        "select set_config('hub.fresh', 'on', true), set_config('hub.entra_tenant_id', $1, true), \
                set_config('hub.entra_object_id', $2, true)",
    )
    .bind(TENANT)
    .bind(ERIN)
    .execute(&mut *outsider)
    .await
    .unwrap();
    let refused =
        sqlx::query("insert into graph.person_login (user_id, handle) values ('mallory', 'erin')")
            .execute(&mut *outsider)
            .await;
    let code = refused
        .as_ref()
        .err()
        .and_then(|e| e.as_database_error())
        .and_then(|e| e.code())
        .map(|c| c.into_owned());
    assert_eq!(code.as_deref(), Some("42501"), "{refused:?}");
    drop(outsider);

    // A narrower circle: alice sees it, carol does not. Its ticket hangs under the root of carol's scope.
    let narrow = json!({"expected_revision": 3, "request_key": "side-member", "policy": {
        "memberships": [{"circle": "side", "userId": "alice", "canWrite": true, "agentRead": true,
                         "canSchema": false, "isOwner": false}]
    }});
    assert_eq!(
        call(&hub, "operator", "human", "POST", path, narrow).await,
        (StatusCode::OK, json!({"revision": 4}))
    );
    let mut transaction = owner.begin().await.unwrap();
    sqlx::query(
        "select set_config('hub.actor', 'fixture', true), set_config('hub.actor_kind', 'seed', true)",
    )
    .execute(&mut *transaction)
    .await
    .unwrap();
    for statement in [
        "insert into public.tickets (code, project, summary) values ('pvt1', 'widgets', 'Narrow ticket')",
        "update graph.node n set circle_labels = array['side'], writer_circle = 'side' \
         from graph.ticket gt join public.tickets t on t.seq = gt.ticket_seq \
         where (n.account, n.id) = (gt.account, gt.node_id) and t.code = 'pvt1'",
        "insert into plan.ticket_estimate (ticket_seq, effort_sp) select seq, 5 from public.tickets where code = 'pvt1'",
    ] {
        sqlx::query(statement)
            .execute(&mut *transaction)
            .await
            .unwrap();
    }
    sqlx::query(
        "insert into graph.edge (src, src_kind, rel, dst, dst_kind) \
         select c.node_id, 'ticket', 'part_of', r.node_id, 'ticket' from graph.ticket c, graph.ticket r \
         where c.ticket_seq = (select seq from public.tickets where code = 'pvt1') \
           and r.ticket_seq = (select seq from public.tickets where code = $1)",
    )
    .bind(&human)
    .execute(&mut *transaction)
    .await
    .unwrap();
    sqlx::query("select plan.mark_all_now(public.instance_account())")
        .execute(&mut *transaction)
        .await
        .unwrap();
    transaction.commit().await.unwrap();
    let narrow_seq: i64 = sqlx::query_scalar("select seq from public.tickets where code = 'pvt1'")
        .fetch_one(&owner)
        .await
        .unwrap();

    // The plan service sees only the home view, so the stored plan that every home reader gets has no narrow facts.
    plan::recompute_dirty(&db, today).await.unwrap();
    let pending: bool = sqlx::query_scalar(
        "select marked > done from plan.dirty where root_seq = (select seq from public.tickets where code = $1)",
    )
    .bind(&human)
    .fetch_one(&owner)
    .await
    .unwrap();
    assert!(!pending, "the plan service recomputed the scope");
    let leaked: bool = sqlx::query_scalar(
        "select exists (select from plan.current c cross join lateral jsonb_array_elements(c.result -> 'tasks') x \
         where (x ->> 'seq')::int8 = $1)",
    )
    .bind(narrow_seq)
    .fetch_one(&owner)
    .await
    .unwrap();
    assert!(
        !leaked,
        "a derived plan carries a ticket of a narrower circle"
    );
    let stored = ok(
        &hub,
        "carol",
        "human",
        "GET",
        &format!("/api/plan/{human}"),
        Value::Null,
    )
    .await;
    assert_eq!(stored["source"], json!("stored"), "{stored}");
    assert!(!stored.to_string().contains("pvt1"), "{stored}");

    // A baseline is approved only from a view that adds nothing beyond the root's labels.
    let approve = format!("/api/plan/{human}/baseline");
    let (status, out) = call(
        &hub,
        "alice",
        "human",
        "POST",
        &approve,
        json!({"accept_defaults": true}),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{out}");
    let (status, out) = call(
        &hub,
        "carol",
        "human",
        "POST",
        &approve,
        json!({"accept_defaults": true}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{out}");
    assert!(
        !out.to_string().contains(&format!("\"seq\":{narrow_seq}")),
        "{out}"
    );

    // Document sync links only home tickets: a narrow code is as unknown as a missing one.
    let (status, out) = sync_documents(
        &hub,
        "docs-widgets",
        WIDGETS,
        "acme/widgets",
        json!([
            {"path": "docs/superpowers/specs/scoped.md", "body": "# Scoped spec\n"},
            {"path": "docs/superpowers/specs/linked.md", "body": format!("# Linked\n\nTickets: `{human}`\n")},
            {"path": "docs/superpowers/specs/probe.md", "body": "# Probe\n\nTickets: `pvt1`, `zz9`\n"}
        ]),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{out}");
    let mut unknown: Vec<&str> = out["problems"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|p| p["kind"] == json!("unknown_code"))
        .map(|p| p["detail"].as_str().unwrap())
        .collect();
    unknown.sort_unstable();
    assert_eq!(unknown, ["pvt1", "zz9"], "{out}");
    let links: (i64, i64) = sqlx::query_as(
        "select count(*) filter (where ticket_seq = $1), \
                count(*) filter (where ticket_seq = (select seq from public.tickets where code = $2)) \
         from public.ticket_documents where valid_to is null",
    )
    .bind(narrow_seq)
    .bind(&human)
    .fetch_one(&owner)
    .await
    .unwrap();
    assert_eq!(links, (0, 1));

    // A commit closes the ticket of the home circle that it names, once (migration 1063).
    let new = json!({"project": "widgets", "summary": "Closed by a commit"});
    let fixed = ok(&hub, "carol", "human", "POST", "/api/tickets", new).await["code"]
        .as_str()
        .unwrap()
        .to_owned();
    let commits = |sha: &str| {
        json!({"repo": "acme/widgets", "revision": REVISION, "ancestors": [REVISION], "documents": [], "commits": [
            {"sha": sha, "message": format!("fix(api): {human}: a mention only\n\nCloses: {human} and more\n\n```\nCloses: {human}\n```\n\nCloses: {fixed}, pvt1, zz9\n")}]})
    };
    let push = |body: Value| {
        let request = Request::post("/api/documents/sync")
            .header("authorization", format!("Bearer {WIDGETS}"))
            .header(callers::CALLER_HEADER, "docs-widgets")
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        send(&hub, request)
    };
    let (status, _) = push(commits(&"0".repeat(40))).await;
    assert_eq!(
        status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "a commit outside the history"
    );
    for (reopen, closed) in [(false, 1), (true, 0)] {
        if reopen {
            let open = json!({"status": "open"});
            ok(
                &hub,
                "carol",
                "human",
                "PATCH",
                &format!("/api/tickets/{fixed}"),
                open,
            )
            .await;
        }
        let (status, out) = push(commits(REVISION)).await;
        assert_eq!(
            (status, &out["closed"]),
            (StatusCode::OK, &json!(closed)),
            "{out}"
        );
    }
    let named: Vec<(String, bool, String, i64)> = sqlx::query_as(
        "select t.code, c.closes, t.status, (select count(*) from public.ticket_comment m where m.ticket_seq = t.seq) \
         from public.commit_ticket c join public.tickets t on t.seq = c.ticket_seq order by c.closes",
    )
    .fetch_all(&owner)
    .await
    .unwrap();
    assert_eq!(named.len(), 2, "{named:?}");
    assert_eq!((named[0].0.as_str(), named[0].1), (human.as_str(), false));
    assert_eq!(named[1], (fixed, true, "open".to_owned(), 1));

    // Mailbox: home members exchange for themselves; others are refused.
    let exchange =
        |user: &str| json!({"user_id": user, "agent": format!("{user}-scoped"), "msg": "hello"});
    let (status, _) = call(
        &hub,
        "carol",
        "human",
        "POST",
        "/api/mailbox/exchange-user",
        exchange("carol"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = call(
        &hub,
        "alice",
        "agent",
        "POST",
        "/api/mailbox/exchange-user",
        exchange("alice"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let feed = ok(
        &hub,
        "carol",
        "human",
        "GET",
        "/api/mailbox/feed",
        Value::Null,
    )
    .await;
    assert!(!feed.as_array().unwrap().is_empty());
    for (user, body) in [
        ("mallory", exchange("mallory")),
        ("carol", exchange("alice")),
    ] {
        let (status, out) = call(
            &hub,
            user,
            "human",
            "POST",
            "/api/mailbox/exchange-user",
            body,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{user}: {out}");
    }

    // The tracker stays off.
    let (status, _) = call(&hub, "carol", "human", "POST", "/api/jira/tick", json!({})).await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    db.close().await;
    owner.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "drop database {database} with (force)"
    )))
    .execute(&admin)
    .await
    .unwrap();
}
