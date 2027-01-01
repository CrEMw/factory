//! Ticket fields on a real Postgres: the logic of `people::apply` and `/fields` through hub routes and
//! concurrent updates over two connections. End-to-end plan computation of a small scope. The database comes from `tools/test-graph-pg.sh` (the `graph-pg` part of
//! `tools/check.sh`): the `HUB_TEST_DB_URI` variable, an empty database, the test applies migrations and seeds itself. Without a database the tests
//! are marked `ignore`, and `cargo test` skips them.
//!   HUB_TEST_DB_URI=postgres://... cargo test -p hub pg_tests -- --ignored

use std::time::Duration;

use axum::{
    Router,
    body::Body,
    extract::{Request as AxumRequest, State},
    http::{Request, StatusCode},
    middleware::{self, Next},
    response::Response,
};
use serde_json::{Value, json};
use sqlx::{
    PgPool, Postgres, Transaction,
    migrate::Migrator,
    postgres::{PgConnectOptions, PgPoolOptions},
};
use tower::ServiceExt;

use crate::{
    AppError, callers,
    config::{Config, local_date, local_time},
    graph_view, migrations, people, plan, query, tx,
};

const IGNORE: &str = "needs HUB_TEST_DB_URI: sh tools/test-graph-pg.sh";
const HISTORICAL_APPLICATION: &str = "factory-historical-domain-tests";

/// Replay the domain APIs on their last schema before mandatory circle authorization.
pub(crate) fn historical_migrator(mut migrator: Migrator) -> Migrator {
    migrator
        .migrations
        .to_mut()
        .retain(|migration| migration.version < 1030);
    migrator.set_ignore_missing(false);
    migrator
}

pub(crate) async fn replaying_history(
    tx: &mut Transaction<'_, Postgres>,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "select current_setting('application_name') = $1 and not exists (
            select from public._sqlx_migrations where version >= 1030 and success)",
    )
    .bind(HISTORICAL_APPLICATION)
    .fetch_one(&mut **tx)
    .await
}

pub(crate) fn legacy_app(db: PgPool, callers: callers::Callers) -> Router {
    let legacy = crate::legacy_api().route_layer(middleware::from_fn_with_state(
        db.clone(),
        historical_legacy_routes,
    ));
    crate::build_app(db, callers, legacy)
}

async fn historical_legacy_routes(
    State(db): State<PgPool>,
    request: AxumRequest,
    next: Next,
) -> Result<Response, AppError> {
    let mut tx = db.begin().await?;
    let historical = replaying_history(&mut tx).await?;
    let scoped: bool = sqlx::query_scalar("select graph.scoped()")
        .fetch_one(&mut *tx)
        .await?;
    tx.commit().await?;
    if !historical || scoped {
        return Err(AppError::Client(
            StatusCode::FORBIDDEN,
            "use the scoped graph API",
        ));
    }
    Ok(next.run(request).await)
}

async fn runtime_pool(options: PgConnectOptions) -> PgPool {
    PgPoolOptions::new()
        .max_connections(6)
        .after_connect(|conn, _| {
            Box::pin(async move {
                sqlx::query("set role hub").execute(conn).await?;
                Ok(())
            })
        })
        .connect_with(options)
        .await
        .unwrap()
}

pub(crate) async fn historical_runtime(uri: &str) -> PgPool {
    let options = uri
        .parse::<PgConnectOptions>()
        .unwrap()
        .application_name(HISTORICAL_APPLICATION);
    runtime_pool(options).await
}

/// Migrations as the owner (the container superuser, app in the cluster), queries and seeds as role hub:
/// every route test also checks that role hub has enough privileges from 0021_db_roles.sql.
pub(crate) async fn db() -> PgPool {
    let owner = owner().await;
    // Tests call migrations and seeds in parallel: migrations have their own advisory lock, seeds have theirs. The migrator of
    // HUB_MIGRATIONS: the chain, or with `baseline` the baseline (tools/test-graph-pg.sh runs the tests both ways).
    historical_migrator(migrations::migrator().unwrap())
        .run(&owner)
        .await
        .unwrap();
    // Like the hub-db-migrate Job: after the migrations, the instance row (a repeat by parallel tests changes nothing).
    migrations::seed_instance(&owner, &install()).await.unwrap();
    sqlx::raw_sql(HISTORICAL_SHIMS)
        .execute(&owner)
        .await
        .unwrap();
    owner.close().await;
    let uri = std::env::var("HUB_TEST_DB_URI").expect(IGNORE);
    let db = historical_runtime(&uri).await;
    // Like the service start: the repository registry, then people and components. The test registry (REPOSITORIES) and
    // the example seed: the same registry for both builds (rows an install's chain may carry are not used).
    crate::documents::seed(&db, Some(REPOSITORIES))
        .await
        .unwrap();
    people::seed(&db, &example_seeds()).await.unwrap();
    db
}

/// The schema before 1030 has no circles. These stand-ins give the handlers the columns of migrations 1059 to 1061 and the database functions of 1038 with
/// the rules of that time: every actor is a home member, and a docs caller writes the repository it registered.
const HISTORICAL_SHIMS: &str = "begin;
select pg_advisory_xact_lock(hashtext('hub historical shims'));
alter table public.ticket_change add column if not exists body_before text;
alter table public.tickets add column if not exists due_on date, add column if not exists waiting_for text,
    add column if not exists repeat_every text;
create or replace view public.ticket_holder as
    select null::bigint as ticket_seq, null::text as holder, null::text as session, null::timestamptz as since where false;
grant select on public.ticket_holder to hub;
create or replace function graph.home_member() returns boolean language sql as 'select true';
create or replace function mailbox.login_owner(p_handle text, out own text, out taken boolean) language sql as $$
    select (select handle from graph.person_login where account = public.instance_account()
              and 'user:' || user_id = current_setting('hub.actor') and retired_at is null),
           exists (select from graph.person_login where account = public.instance_account() and handle = p_handle
              and 'user:' || user_id <> current_setting('hub.actor') and retired_at is null) $$;
create or replace function mailbox.handle_bound(p_handle text) returns boolean language sql as $$
    select exists (select from graph.person_login where account = public.instance_account()
              and handle = p_handle and retired_at is null) $$;
create or replace function public.sync_caller_documents(p_snapshot jsonb) returns jsonb language plpgsql as $$
begin
    if not exists (select from public.document_repository
                   where caller = current_setting('hub.actor') and repo = p_snapshot->>'repo') then
        raise exception 'caller does not write this repository' using errcode = 'DSCAL';
    end if;
    return public.sync_repository_documents(p_snapshot);
end $$;
grant execute on function graph.home_member(), mailbox.login_owner(text), mailbox.handle_bound(text),
    public.sync_caller_documents(jsonb) to hub;
commit;";

/// The document repository registry of these tests: acme/widgets (as in the example seed) and acme/apps.
const REPOSITORIES: &str = "[[repository]]\nrepo = \"acme/widgets\"\nproject = \"widgets\"\ncaller = \"docs-widgets\"\n\n\
     [[repository]]\nrepo = \"acme/apps\"\nproject = \"apps\"\ncaller = \"docs-apps\"\n";

/// The neutral example seed (examples/seed) through the same directory read as at startup.
fn example_seeds() -> crate::seed::Seeds {
    crate::seed::Seeds::load(Some(&crate::seed::example_dir()), true).unwrap()
}

/// A link seed file for the graph route test: the chain c1 .. c10 of blocks, c1 .. c9 part_of c0, every row from the
/// text of a ticket.
fn chain_links() -> Vec<(String, String)> {
    let mut text = String::from("# test chain\n");
    for i in 1..10 {
        text.push_str(&format!(
            "{{\"src\": \"c{i}\", \"rel\": \"blocks\", \"dst\": \"c{n}\", \"source\": \"c{n}:body\"}}\n",
            n = i + 1
        ));
        text.push_str(&format!(
            "{{\"src\": \"c{i}\", \"rel\": \"part_of\", \"dst\": \"c0\", \"source\": \"c0:body\"}}\n"
        ));
    }
    vec![("0001-chain.jsonl".to_owned(), text)]
}

fn install() -> Config {
    Config::from_lookup(|k| match k {
        "HUB_ACCOUNT" => Some("demo".into()),
        "HUB_TIMEZONE" => Some("Europe/Helsinki".into()),
        _ => None,
    })
    .unwrap()
}

async fn owner() -> PgPool {
    let uri = std::env::var("HUB_TEST_DB_URI").expect(IGNORE);
    PgPoolOptions::new()
        .max_connections(2)
        .connect(&uri)
        .await
        .unwrap()
}

async fn latest_database(prefix: &str) -> (PgPool, PgPool, String) {
    let uri = std::env::var("HUB_TEST_DB_URI").expect(IGNORE);
    let admin = owner().await;
    let name = format!("hub_{prefix}_{}", std::process::id());
    sqlx::query(sqlx::AssertSqlSafe(format!("create database {name}")))
        .execute(&admin)
        .await
        .unwrap();
    let (base, _) = uri.rsplit_once('/').unwrap();
    let schema_owner = PgPool::connect(&format!("{base}/{name}")).await.unwrap();
    migrations::migrator()
        .unwrap()
        .run(&schema_owner)
        .await
        .unwrap();
    (admin, schema_owner, name)
}

async fn call(
    app: &Router,
    method: &str,
    uri: &str,
    kind: &str,
    body: Value,
) -> (StatusCode, Value) {
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .header(tx::ACTOR_KIND_HEADER, kind)
        .header(tx::ACTOR_HEADER, format!("test:{kind}"))
        .body(Body::from(body.to_string()))
        .unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), 1 << 20)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn new_ticket(app: &Router, summary: &str, fields: Value) -> String {
    let mut body = json!({"project": "widgets", "summary": summary});
    body.as_object_mut()
        .unwrap()
        .extend(fields.as_object().unwrap().clone());
    let (status, t) = call(app, "POST", "/api/tickets", "agent", body).await;
    assert_eq!(status, StatusCode::CREATED, "{t}");
    t["code"].as_str().unwrap().to_owned()
}

async fn fields(app: &Router, code: &str, kind: &str, body: Value) -> (StatusCode, Value) {
    call(
        app,
        "POST",
        &format!("/api/tickets/{code}/fields"),
        kind,
        body,
    )
    .await
}

/// Field edges of a ticket: (node key, whether live, close reason) in insertion order.
async fn edges(db: &PgPool, code: &str, rel: &str) -> Vec<(String, bool, Option<String>)> {
    sqlx::query_as(
        "select n.key, e.valid_to is null, e.close_reason from graph.edge e \
         join graph.ticket gt on gt.node_id = e.src join tickets t on t.seq = gt.ticket_seq \
         join graph.node n on n.id = e.dst where t.code = $1 and e.rel = $2 order by e.id",
    )
    .bind(code)
    .bind(rel)
    .fetch_all(db)
    .await
    .unwrap()
}

async fn new_person(app: &Router, handle: &str) {
    let (status, p) = call(
        app,
        "POST",
        "/api/people",
        "human",
        json!({"handle": handle, "name": handle}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{p}");
}

async fn new_component(app: &Router, slug: &str) {
    let (status, c) = call(
        app,
        "POST",
        "/api/components",
        "human",
        json!({"slug": slug, "title": slug}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{c}");
}

#[tokio::test]
#[ignore = "needs HUB_TEST_DB_URI: sh tools/test-graph-pg.sh"]
async fn fields_full_set_noop_errors_rollback_and_retired() {
    let db = db().await;
    let app = legacy_app(db.clone(), callers::Callers::default());
    new_person(&app, "pgf-alice").await;
    new_person(&app, "pgf-bob").await;
    for c in ["pgf-a", "pgf-b", "pgf-old"] {
        new_component(&app, c).await;
    }

    // Creation with fields; components sets the whole set: extra ones are closed with removed, missing ones are added.
    let code = new_ticket(
        &app,
        "pg fields",
        json!({"assignee": "pgf-alice", "components": ["pgf-a"]}),
    )
    .await;
    let before: (chrono::DateTime<chrono::Utc>,) =
        sqlx::query_as("select updated_at from tickets where code = $1")
            .bind(&code)
            .fetch_one(&db)
            .await
            .unwrap();
    let (status, out) = fields(&app, &code, "agent", json!({"components": ["pgf-b"]})).await;
    assert_eq!(status, StatusCode::OK, "{out}");
    assert_eq!(out["components"], json!(["pgf-b"]));
    assert_eq!(
        edges(&db, &code, "in_component").await,
        [
            ("pgf-a".into(), false, Some("removed".into())),
            ("pgf-b".into(), true, None)
        ]
    );
    let after: (chrono::DateTime<chrono::Utc>,) =
        sqlx::query_as("select updated_at from tickets where code = $1")
            .bind(&code)
            .fetch_one(&db)
            .await
            .unwrap();
    assert!(after.0 > before.0, "/fields moves updated_at like PATCH");

    // Same assignee: neither a close nor a new row.
    let (status, _) = fields(&app, &code, "agent", json!({"assignee": "pgf-alice"})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        edges(&db, &code, "assigned_to").await,
        [("pgf-alice".into(), true, None)]
    );

    // Unknown person and component: 404 with the key, the update is not applied.
    let (status, e) = fields(&app, &code, "agent", json!({"assignee": "pg-nobody"})).await;
    assert_eq!(
        (status, &e["error"]),
        (StatusCode::NOT_FOUND, &json!("unknown_person"))
    );
    let (status, e) = fields(&app, &code, "agent", json!({"components": ["pgf-nope"]})).await;
    assert_eq!(
        (status, &e["error"]),
        (StatusCode::NOT_FOUND, &json!("unknown_component"))
    );
    assert_eq!(edges(&db, &code, "in_component").await.len(), 2);

    // An agent does not remove an assignee and a component set by a human: 403 close_requires_human (GRHCL from the database).
    let (status, _) = fields(
        &app,
        &code,
        "human",
        json!({"assignee": "pgf-bob", "components": ["pgf-a"]}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, e) = fields(&app, &code, "agent", json!({"assignee": "pgf-alice"})).await;
    assert_eq!(
        (status, &e["error"]),
        (StatusCode::FORBIDDEN, &json!("close_requires_human"))
    );
    let (status, e) = fields(&app, &code, "agent", json!({"components": []})).await;
    assert_eq!(
        (status, &e["error"]),
        (StatusCode::FORBIDDEN, &json!("close_requires_human"))
    );
    let (_, t) = call(
        &app,
        "GET",
        &format!("/api/tickets/{code}"),
        "agent",
        Value::Null,
    )
    .await;
    assert_eq!(
        (&t["assignee"], &t["components"]),
        (&json!("pgf-bob"), &json!(["pgf-a"]))
    );

    // An unknown assignee on creation rolls back the ticket itself.
    let (status, _) = call(
        &app,
        "POST",
        "/api/tickets",
        "agent",
        json!({"project": "widgets", "summary": "pg rollback probe", "assignee": "pg-nobody"}),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (n,): (i64,) =
        sqlx::query_as("select count(*) from tickets where summary = 'pg rollback probe'")
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(n, 0);

    // A retired person and component: those already set stay when the form is saved and can be removed,
    // they are not set again (409 retired).
    new_person(&app, "pg-old").await;
    let code = new_ticket(&app, "pg retired", json!({})).await;
    let (status, _) = fields(
        &app,
        &code,
        "human",
        json!({"assignee": "pg-old", "components": ["pgf-old", "pgf-a"]}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let mut t = tx::begin(
        &db,
        &tx::Actor {
            id: "test:human".into(),
            kind: "human".into(),
            meta: None,
        },
    )
    .await
    .unwrap();
    sqlx::query(
        "update graph.node set retired_at = now(), retire_reason = 'test' \
         where (kind, key) in (('person', 'pg-old'), ('component', 'pgf-old'))",
    )
    .execute(&mut *t)
    .await
    .unwrap();
    t.commit().await.unwrap();
    let form = json!({"assignee": "pg-old", "components": ["pgf-old", "pgf-a", "pgf-b"]});
    let (status, out) = fields(&app, &code, "human", form).await;
    assert_eq!(status, StatusCode::OK, "{out}");
    assert_eq!(out["components"], json!(["pgf-a", "pgf-b", "pgf-old"]));
    let (status, out) = fields(
        &app,
        &code,
        "human",
        json!({"assignee": null, "components": ["pgf-a"]}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{out}");
    for body in [
        json!({"assignee": "pg-old"}),
        json!({"components": ["pgf-old"]}),
    ] {
        let (status, e) = fields(&app, &code, "human", body).await;
        assert_eq!(
            (status, &e["error"]),
            (StatusCode::CONFLICT, &json!("retired"))
        );
    }

    // Only a human adds people and components; handle none is taken; an address in a different case is taken.
    for (uri, body) in [
        ("/api/people", json!({"handle": "pg-agent", "name": "A"})),
        ("/api/components", json!({"slug": "pg-agent", "title": "A"})),
    ] {
        let (status, e) = call(&app, "POST", uri, "agent", body).await;
        assert_eq!(
            (status, &e["error"]),
            (StatusCode::FORBIDDEN, &json!("requires_human"))
        );
    }
    let (status, _) = call(
        &app,
        "POST",
        "/api/people",
        "human",
        json!({"handle": "none", "name": "N"}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = call(
        &app,
        "POST",
        "/api/people",
        "human",
        json!({"handle": "pg-mail", "name": "M", "email": "Pg@x.test"}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let (status, e) = call(
        &app,
        "POST",
        "/api/people",
        "human",
        json!({"handle": "pg-mail2", "name": "M", "email": "pg@X.test"}),
    )
    .await;
    assert_eq!(
        (status, &e["error"]),
        (StatusCode::CONFLICT, &json!("email_taken"))
    );
    let (status, e) = call(
        &app,
        "POST",
        "/api/people",
        "human",
        json!({"handle": "pg-mail", "name": "M"}),
    )
    .await;
    assert_eq!(
        (status, &e["error"]),
        (StatusCode::CONFLICT, &json!("exists"))
    );
}

/// The first update holds a transaction (`people::apply` on its own connection), the second goes through `/fields` and waits for
/// the ticket row lock; after the first commits, the second computes the difference from its set.
async fn race(
    db: &PgPool,
    app: &Router,
    code: &str,
    first: people::Fields,
    second: Value,
) -> (StatusCode, Value) {
    let (seq,): (i64,) = sqlx::query_as("select seq from tickets where code = $1")
        .bind(code)
        .fetch_one(db)
        .await
        .unwrap();
    let mut t1 = tx::begin(
        db,
        &tx::Actor {
            id: "test:agent".into(),
            kind: "agent".into(),
            meta: None,
        },
    )
    .await
    .unwrap();
    people::apply(&mut t1, seq, &first).await.unwrap();
    let (app2, code2) = (app.clone(), code.to_owned());
    let t2 = tokio::spawn(async move { fields(&app2, &code2, "agent", second).await });
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(
        !t2.is_finished(),
        "the second write waits for the ticket row lock"
    );
    t1.commit().await.unwrap();
    t2.await.unwrap()
}

#[tokio::test]
#[ignore = "needs HUB_TEST_DB_URI: sh tools/test-graph-pg.sh"]
async fn parallel_field_writes_queue_on_the_ticket_row() {
    let db = db().await;
    let app = legacy_app(db.clone(), callers::Callers::default());
    for h in ["pgr-alice", "pgr-bob", "pgr-carol"] {
        new_person(&app, h).await;
    }
    for c in ["pgr-a", "pgr-b", "pgr-c", "pgr-d"] {
        new_component(&app, c).await;
    }

    // Two assignee changes: both pass in turn, one is live (the last), the previous ones are closed as superseded.
    let code = new_ticket(&app, "pg race assignee", json!({"assignee": "pgr-alice"})).await;
    let first = people::Fields {
        assignee: Some(Some("pgr-bob".into())),
        components: None,
    };
    let (status, out) = race(&db, &app, &code, first, json!({"assignee": "pgr-carol"})).await;
    assert_eq!(status, StatusCode::OK, "{out}");
    assert_eq!(
        edges(&db, &code, "assigned_to").await,
        [
            ("pgr-alice".into(), false, Some("superseded".into())),
            ("pgr-bob".into(), false, Some("superseded".into())),
            ("pgr-carol".into(), true, None)
        ]
    );

    // Two full sets from empty: the result is the set of the second update, not the union.
    let code = new_ticket(&app, "pg race components", json!({})).await;
    let first = people::Fields {
        assignee: None,
        components: Some(vec!["pgr-a".into()]),
    };
    let (status, out) = race(&db, &app, &code, first, json!({"components": ["pgr-b"]})).await;
    assert_eq!(
        (status, &out["components"]),
        (StatusCode::OK, &json!(["pgr-b"]))
    );

    // An empty set against {c, d} with c live: the result is {c, d}, not {d}.
    let code = new_ticket(
        &app,
        "pg race components 2",
        json!({"components": ["pgr-c"]}),
    )
    .await;
    let first = people::Fields {
        assignee: None,
        components: Some(vec![]),
    };
    let (status, out) = race(
        &db,
        &app,
        &code,
        first,
        json!({"components": ["pgr-c", "pgr-d"]}),
    )
    .await;
    assert_eq!(
        (status, &out["components"]),
        (StatusCode::OK, &json!(["pgr-c", "pgr-d"]))
    );
    let live: Vec<String> = edges(&db, &code, "in_component")
        .await
        .into_iter()
        .filter(|e| e.1)
        .map(|e| e.0)
        .collect();
    assert_eq!(live, ["pgr-c", "pgr-d"]);
}

/// The link seed on a real Postgres (a repeated import changes nothing) and the /api/graph layout
/// through a hub route: the layers of a test chain from left to right, the response is the same from call to call.
#[tokio::test]
#[ignore = "needs HUB_TEST_DB_URI: sh tools/test-graph-pg.sh"]
async fn seed_links_and_graph_layout() {
    let db = db().await;
    let app = legacy_app(db.clone(), callers::Callers::default());
    let files = chain_links();
    let links = graph_view::parse_link_files(&files).unwrap();
    let mut codes: Vec<&str> = links
        .iter()
        .flat_map(|l| [l.src.as_str(), l.dst.as_str()])
        .collect();
    codes.sort();
    codes.dedup();
    // Tickets are written only with an actor (0018_ticket_actor_strict).
    let mut t = tx::begin(&db, &tx::Actor::seed("seed:test")).await.unwrap();
    for c in &codes {
        sqlx::query("insert into tickets(project, code, summary) values ('gadgets', $1, $1) on conflict do nothing")
            .bind(c)
            .execute(&mut *t)
            .await
            .unwrap();
    }
    t.commit().await.unwrap();

    graph_view::seed(&db, &files).await.unwrap();
    let count = || async {
        let (n,): (i64,) =
            sqlx::query_as("select count(*) from graph.edge where created_by = 'seed:links'")
                .fetch_one(&db)
                .await
                .unwrap();
        n
    };
    assert_eq!(count().await, links.len() as i64);
    graph_view::seed(&db, &files).await.unwrap();
    assert_eq!(
        count().await,
        links.len() as i64,
        "second import writes nothing"
    );

    let (status, g) = call(
        &app,
        "GET",
        "/api/graph?root=c5&depth=10",
        "human",
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{g}");
    let layer = |code: &str| {
        g["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|n| n["code"] == code)
            .unwrap()["layer"]
            .as_u64()
            .unwrap()
    };
    let chain = ["c1", "c2", "c3", "c4", "c5", "c6", "c7", "c8", "c9", "c10"];
    for w in chain.windows(2) {
        assert!(layer(w[0]) < layer(w[1]), "{} before {}", w[0], w[1]);
    }
    let (_, again) = call(
        &app,
        "GET",
        "/api/graph?root=c5&depth=10",
        "human",
        Value::Null,
    )
    .await;
    assert_eq!(g, again, "layout is stable");
    let (status, p) = call(
        &app,
        "GET",
        "/api/graph?project=gadgets",
        "human",
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(p["nodes"].as_array().unwrap().len() >= chain.len());
    let (status, _) = call(&app, "GET", "/api/graph?root=nosuch", "human", Value::Null).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
#[ignore = "needs HUB_TEST_DB_URI: sh tools/test-graph-pg.sh"]
async fn delivery_graph_returns_an_empty_page_for_an_unknown_repository() {
    let app = legacy_app(db().await, callers::Callers::default());
    let (status, graph) = call(
        &app,
        "GET",
        "/api/delivery-graph?project=widgets&repo=example/absent&offset=2&limit=1",
        "human",
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        graph,
        json!({"nodes": [], "edges": [], "total": 0, "offset": 2, "limit": 1})
    );
}

#[tokio::test]
#[ignore = "needs HUB_TEST_DB_URI: sh tools/test-graph-pg.sh"]
async fn trusted_caller_imports_delivery_evidence_without_restarting_hub() {
    if migrations::Source::from_env().unwrap() != migrations::Source::Baseline {
        return;
    }
    let db = db().await;
    let open = legacy_app(db.clone(), callers::Callers::default());
    new_ticket(
        &open,
        "delivery import project",
        json!({"project":"delivery-import"}),
    )
    .await;
    let secret = "delivery-fixture-secret-synthetic-material";
    let signed = legacy_app(
        db,
        callers::Callers::from_set(callers::CallerSet::new([("hub-delivery", secret)]).unwrap()),
    );
    let import = |body: Value| {
        signed.clone().oneshot(
            Request::post("/api/delivery-graph/import")
                .header(callers::CALLER_HEADER, "hub-delivery")
                .header("authorization", format!("Bearer {secret}"))
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
    };
    let unknown = import(json!({"project":"nonexistent-delivery-project","repositories":[]}))
        .await
        .unwrap();
    assert_eq!(unknown.status(), StatusCode::BAD_REQUEST);
    let seed = json!({"project":"delivery-import","repositories":[
        {"name":"example/delivery-import","pull_requests":[{"number":4,
         "issues":["https://example.atlassian.net/browse/TEST-4"],"replit_tasks":["task-4"]}]}
    ]});
    for _ in 0..2 {
        assert_eq!(
            import(seed.clone()).await.unwrap().status(),
            StatusCode::NO_CONTENT
        );
    }
    let (status, graph) = call(
        &open,
        "GET",
        "/api/delivery-graph?project=delivery-import",
        "human",
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(graph["total"], 1);
    assert_eq!(graph["edges"].as_array().unwrap().len(), 4);
}

#[tokio::test]
#[ignore = "needs HUB_TEST_DB_URI: sh tools/test-graph-pg.sh"]
async fn delivery_seed_is_idempotent_and_graph_pages_pull_requests() {
    if migrations::Source::from_env().unwrap() != migrations::Source::Baseline {
        return;
    }
    let db = db().await;
    let app = legacy_app(db.clone(), callers::Callers::default());
    new_ticket(
        &app,
        "delivery project",
        json!({"project": "delivery-test"}),
    )
    .await;
    let example = json!({"project": "delivery-test", "repositories": [
        {"name": "Example/Delivery", "pull_requests": [
            {"number": 1, "issues": ["https://example.atlassian.net/browse/TEST-7", "https://example.atlassian.net/browse/TEST-7/"],
             "replit_tasks": ["DEADBEEF-0000-4000-8000-0123456789AB", "deadbeef-0000-4000-8000-0123456789ab"]},
            {"number": 2, "replit_tasks": ["https://replit.com/@example/widget", "123456", "delivery-test"]}
        ]},
        {"name": "example/delivery-empty"}
    ]});
    let load = async |offset| {
        call(
            &app,
            "GET",
            &format!("/api/delivery-graph?project=delivery-test&offset={offset}&limit=1"),
            "human",
            Value::Null,
        )
        .await
    };
    let text = example.to_string();
    let mut reversed = example;
    reversed["repositories"].as_array_mut().unwrap().reverse();
    let reversed = reversed.to_string();
    let (a, b) = tokio::join!(
        crate::delivery_graph::seed(&db, Some(&text)),
        crate::delivery_graph::seed(&db, Some(&reversed)),
    );
    a.unwrap();
    b.unwrap();
    let (status, page) = load(0).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(page["total"], 2);
    let nodes = page["nodes"].as_array().unwrap();
    let edges = page["edges"].as_array().unwrap();
    assert_eq!(nodes.len(), 6);
    assert_eq!(edges.len(), 5);
    assert!(edges.contains(&json!({"src":"https://github.com/example/delivery/pull/1", "src_kind":"pull_request", "dst":"https://example.atlassian.net/browse/TEST-7", "dst_kind":"jira_issue", "rel":"tracks"})), "{edges:?}");
    assert!(nodes.contains(
        &json!({"kind":"repository", "key":"https://github.com/example/delivery-empty"})
    ));
    assert!(
        nodes
            .contains(&json!({"kind":"replit_task", "key":"deadbeef-0000-4000-8000-0123456789ab"}))
    );
    assert!(
        nodes
            .iter()
            .all(|n| n["key"] != "https://github.com/example/delivery/pull/2")
    );

    let (_, second) = load(1).await;
    assert_eq!(second["total"], 2);
    assert!(second["nodes"].as_array().unwrap().contains(
        &json!({"kind":"pull_request", "key":"https://github.com/example/delivery/pull/2"})
    ));
    assert!(
        second["nodes"]
            .as_array()
            .unwrap()
            .contains(&json!({"kind":"replit_task", "key":"123456"}))
    );
    assert!(
        second["nodes"]
            .as_array()
            .unwrap()
            .contains(&json!({"kind":"replit_task", "key":"delivery-test"}))
    );
    assert!(
        second["edges"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["dst"] == "delivery-test" && e["dst_kind"] == "replit_task")
    );
    assert!(
        second["edges"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["dst"] == "delivery-test" && e["dst_kind"] == "project")
    );
    let (_, last) = load(2).await;
    assert_eq!(last["total"], 2);
    assert_eq!(last["nodes"].as_array().unwrap().len(), 3);
    assert_eq!(last["edges"].as_array().unwrap().len(), 2);

    crate::delivery_graph::seed(&db, Some(&text)).await.unwrap();
    let writes: i64 = sqlx::query_scalar(
        "select count(*) from graph.edge e join graph.node n on e.src = n.id \
        where e.created_by = 'seed:delivery' and n.key in (\
        'https://github.com/example/delivery', 'https://github.com/example/delivery-empty', \
        'https://github.com/example/delivery/pull/1', 'https://github.com/example/delivery/pull/2')",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(writes, 9);
    let (_, repeated) = load(0).await;
    assert_eq!(page, repeated);

    let forged = json!({
        "src": {"kind": "pull_request", "key": "https://github.com/example/delivery/pull/2"},
        "dst": {"kind": "jira_issue", "key": "https://example.atlassian.net/browse/TEST-7"},
        "rel": "tracks"
    });
    let (status, error) = call(&app, "POST", "/api/edges", "human", forged).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{error}");
    assert_eq!(error["error"], "delivery_seed_required");
    let relationship: i64 = sqlx::query_scalar(
        "select e.id from graph.edge e join graph.node n on e.src = n.id \
        where e.created_by = 'seed:delivery' and e.rel = 'tracks' \
        and n.key = 'https://github.com/example/delivery/pull/1'",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    let (status, error) = call(
        &app,
        "POST",
        &format!("/api/edges/{relationship}/close"),
        "agent",
        json!({"reason":"removed"}),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{error}");
    assert_eq!(error["error"], "delivery_seed_required");
    let mut t = tx::begin(&db, &tx::Actor::seed("seed:unrelated"))
        .await
        .unwrap();
    let error = sqlx::query("update graph.edge set valid_to = now(), close_reason = 'removed', closed_by = 'test' where id = $1")
        .bind(relationship).execute(&mut *t).await.unwrap_err();
    assert_eq!(
        error.as_database_error().unwrap().code().as_deref(),
        Some("GRDEL")
    );
    t.rollback().await.unwrap();

    let (_, only_repo) = call(
        &app,
        "GET",
        "/api/delivery-graph?repo=EXAMPLE/DELIVERY-EMPTY",
        "human",
        Value::Null,
    )
    .await;
    assert_eq!(only_repo["total"], 0);
    assert_eq!(only_repo["nodes"].as_array().unwrap().len(), 2);
    let (_, wrong_project) = call(
        &app,
        "GET",
        "/api/delivery-graph?repo=example/delivery&project=widgets",
        "human",
        Value::Null,
    )
    .await;
    assert_eq!(wrong_project["nodes"], json!([]));

    let bad_refs = [
        json!({"number": 0}),
        json!({"number": 3, "issues": ["https://example.com/browse/TEST-7"]}),
        json!({"number": 3, "issues": ["https://example.atlassian.net/browse/TEST-7?query=invalid"]}),
        json!({"number": 3, "replit_tasks": ["https://example.com/@example/widget"]}),
        json!({"number": 3, "replit_tasks": ["https://replit.com/@example/widget?query=invalid"]}),
    ];
    for pr in bad_refs {
        let invalid = json!({"project": "delivery-test", "repositories": [
            {"name":"example/rollback"}, {"name":"example/delivery", "pull_requests":[pr]}
        ]});
        assert!(
            crate::delivery_graph::seed(&db, Some(&invalid.to_string()))
                .await
                .is_err(),
            "{invalid}"
        );
    }
    let (_, after_invalid) = load(0).await;
    assert_eq!(page, after_invalid);
    let (status, _) = call(
        &app,
        "GET",
        "/api/delivery-graph?limit=0",
        "human",
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        call(&app, "POST", "/api/delivery-graph", "human", Value::Null)
            .await
            .0,
        StatusCode::METHOD_NOT_ALLOWED
    );

    let another_repo = json!({"project": "delivery-test", "repositories": [
        {"name": "example/z-delivery", "pull_requests": [{"number": 3}]}
    ]});
    crate::delivery_graph::seed(&db, Some(&another_repo.to_string()))
        .await
        .unwrap();
    let (status, page) = call(
        &app,
        "GET",
        "/api/delivery-graph?project=delivery-test&limit=2",
        "human",
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{page}");
    let prs: Vec<_> = page["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|n| n["kind"] == "pull_request")
        .map(|n| n["key"].as_str().unwrap())
        .collect();
    assert_eq!(
        prs,
        [
            "https://github.com/example/delivery/pull/1",
            "https://github.com/example/z-delivery/pull/3"
        ]
    );
}

/// Step 2.6: repository registry from the seed on a real Postgres as role hub. The registry of db() is there already (nothing
/// is written), another seed adds acme/gadgets once, a repeat changes nothing, nothing is deleted.
#[tokio::test]
#[ignore = "needs HUB_TEST_DB_URI: sh tools/test-graph-pg.sh"]
async fn seed_repositories_add_and_never_delete() {
    let db = db().await;
    let report = |created: i64, updated: i64, unchanged: i64| {
        Some(json!({"created": created, "updated": updated, "unchanged": unchanged}))
    };
    let base = Some(REPOSITORIES);
    let other = Some(
        "[[repository]]\nrepo = \"acme/gadgets\"\nproject = \"gadgets\"\ncaller = \"docs-gadgets\"\n",
    );
    let seed = crate::documents::seed;
    assert_eq!(seed(&db, base).await.unwrap(), report(0, 0, 2));
    assert_eq!(seed(&db, other).await.unwrap(), report(1, 0, 0));
    assert_eq!(seed(&db, other).await.unwrap(), report(0, 0, 1));
    // The other seed does not carry the base repositories: they stay in the registry, a repeated base seed does not touch them.
    assert_eq!(seed(&db, base).await.unwrap(), report(0, 0, 2));
    assert_eq!(seed(&db, None).await.unwrap(), None);
}

/// Ticket code from the create response; assignee fields and tags are set right here.
/// The scope seed (scope w1 of the example) on a real Postgres gives the scope a plan (not 404 `no_scope`) without a baseline; a repeated
/// seed changes nothing.
#[tokio::test]
#[ignore = "needs HUB_TEST_DB_URI: sh tools/test-graph-pg.sh"]
async fn seed_scopes_gives_the_scope_a_plan() {
    let db = db().await;
    let app = legacy_app(db.clone(), callers::Callers::default());
    let mut t = tx::begin(&db, &tx::Actor::seed("seed:test")).await.unwrap();
    for c in ["w2", "w3"] {
        sqlx::query("insert into tickets(project, code, summary) values ('widgets', $1, $1) on conflict do nothing")
            .bind(c)
            .execute(&mut *t)
            .await
            .unwrap();
    }
    t.commit().await.unwrap();
    crate::plan_seed::seed(&db, example_seeds().scopes.as_deref())
        .await
        .unwrap();
    crate::plan_seed::seed(&db, example_seeds().scopes.as_deref())
        .await
        .unwrap();
    let (scopes, edges): (i64, i64) = sqlx::query_as(
        "select (select count(*) from plan.scope s join tickets t on t.seq = s.root_seq where t.code = 'w1'), \
         (select count(*) from graph.edge where created_by = 'seed:scopes' and rel = 'part_of')",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!((scopes, edges), (1, 2), "second run changes nothing");

    let mut conn = db.acquire().await.unwrap();
    let today = plan::local_now(&mut conn).await.unwrap().date();
    drop(conn);
    plan::recompute_dirty(&db, today).await.unwrap();
    let p = ok(&app, "GET", "/api/plan/w1", "agent", json!(null)).await;
    assert_eq!(p["root"], json!("w1"));
    assert_eq!(p["baseline"], Value::Null, "a human approves the baseline");
    let codes = plan_codes(&p, |_| true);
    for c in ["w2", "w3"] {
        assert!(codes.iter().any(|x| x == c), "{c} in {codes:?}");
    }
}

/// Ticket seed by external key (ticket_seed.rs, 1002_import_tickets.sql): the first import creates the tickets and the
/// link seed links them by legacy_id; a repeat reports all unchanged and writes no journal row; an edited summary
/// updates that one ticket; a row the database refuses is reported and skipped.
#[tokio::test]
#[ignore = "needs HUB_TEST_DB_URI: sh tools/test-graph-pg.sh"]
async fn seed_tickets_by_legacy_id() {
    // 1002 is a baseline migration, like 1001: a database of the chain has no graph.import_tickets.
    if !has_meta() {
        return;
    }
    let db = db().await;
    let file = |summary: &str| {
        vec![(
            "0001.jsonl".to_owned(),
            format!(
                "# test\n\
                 {{\"legacy_id\": \"EXT-1\", \"project\": \"seeded\", \"summary\": \"{summary}\", \
                   \"body\": \"https://tracker.example.com/EXT-1\", \"status\": \"doing\"}}\n\
                 {{\"legacy_id\": \"EXT-2\", \"project\": \"seeded\", \"summary\": \"two\", \"tags\": [\"ext\"], \
                   \"url\": \"https://tracker.example.com/EXT-2\"}}\n\
                 {{\"legacy_id\": \"EXT-3\", \"project\": \"seeded\", \"summary\": \"three\", \"priority\": \"p1\"}}\n"
            ),
        )]
    };
    let links = vec![(
        "0001.jsonl".to_owned(),
        "{\"src\": \"EXT-1\", \"rel\": \"blocks\", \"dst\": \"EXT-2\", \"source\": \"EXT-2:body\"}\n\
         {\"src\": \"EXT-2\", \"rel\": \"part_of\", \"dst\": \"EXT-3\", \"source\": \"EXT-3:body\"}\n"
            .to_owned(),
    )];
    let report = |c: i64, u: i64, n: i64| {
        Some(json!({"created": c, "updated": u, "unchanged": n, "errors": []}))
    };
    let journal = || async {
        let (n,): (i64,) = sqlx::query_as(
            "select count(*) from ticket_change c join tickets t on t.seq = c.ticket_seq where t.project = 'seeded'",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        n
    };
    let seed = crate::ticket_seed::seed;

    assert_eq!(seed(&db, &file("one")).await.unwrap(), report(3, 0, 0));
    // Its own seed name: seed_links_and_graph_layout counts the edges of seed:links in parallel.
    let links = serde_json::to_value(graph_view::parse_link_files(&links).unwrap()).unwrap();
    let mut t = db.begin().await.unwrap();
    let (r,): (Value,) = sqlx::query_as("select graph.import_links($1::jsonb, 'legacy')")
        .bind(&links)
        .fetch_one(&mut *t)
        .await
        .unwrap();
    t.commit().await.unwrap();
    assert_eq!(
        (r["created"].clone(), r["unknown"].clone()),
        (json!(2), json!([])),
        "{r}"
    );
    let (live,): (i64,) = sqlx::query_as(
        "select count(*) from graph.edge e join graph.ticket s on s.node_id = e.src \
         join tickets t on t.seq = s.ticket_seq where t.legacy_id like 'EXT-%' and e.valid_to is null \
         and e.rel in ('blocks', 'part_of')",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(live, 2, "links by legacy_id");
    // The hub assigned the code (not the key) and stamped the import time.
    let rows: Vec<(bool, String, Option<String>, Vec<String>)> = sqlx::query_as(
        "select code <> lower(legacy_id) and imported_updated_at is not null, body, priority, tags \
         from tickets where project = 'seeded' order by legacy_id",
    )
    .fetch_all(&db)
    .await
    .unwrap();
    assert!(rows.iter().all(|r| r.0), "{rows:?}");
    assert_eq!(
        rows[1].1, "https://tracker.example.com/EXT-2",
        "url fills an empty body"
    );
    assert_eq!(
        (rows[1].3.clone(), rows[2].2.clone()),
        (vec!["ext".to_owned()], Some("p1".to_owned()))
    );

    let before = journal().await;
    assert_eq!(seed(&db, &file("one")).await.unwrap(), report(0, 0, 3));
    assert_eq!(journal().await, before, "a repeat writes no journal row");

    assert_eq!(
        seed(&db, &file("one, edited")).await.unwrap(),
        report(0, 1, 2)
    );
    let changes: Vec<(String, String, String)> = sqlx::query_as(
        "select t.legacy_id, c.field, c.actor from ticket_change c join tickets t on t.seq = c.ticket_seq \
         where t.project = 'seeded' order by c.id offset $1",
    )
    .bind(before)
    .fetch_all(&db)
    .await
    .unwrap();
    assert_eq!(
        changes,
        [("EXT-1".into(), "summary".into(), "seed:tickets".into())]
    );

    // The database refuses the row (the parser in hub would too): reported, the others still import.
    let (r,): (Value,) = sqlx::query_as("select graph.import_tickets($1::jsonb)")
        .bind(json!([
            {"legacy_id": "EXT-9", "project": "seeded", "summary": "bad", "status": "closed"},
            {"legacy_id": "EXT-10", "project": "seeded", "summary": "ten"}
        ]))
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(
        (r["created"].clone(), r["errors"][0]["legacy_id"].clone()),
        (json!(1), json!("EXT-9")),
        "{r}"
    );

    // A key that is also the hub code of another ticket (an issue number like "12"): the link end is ambiguous and
    // skipped, not linked to the ticket that has that code. Upper case: the code lookup lowers the end.
    let (code,): (String,) = sqlx::query_as("select code from tickets where legacy_id = 'EXT-3'")
        .fetch_one(&db)
        .await
        .unwrap();
    let key = code.to_uppercase();
    let (r,): (Value,) = sqlx::query_as("select graph.import_tickets($1::jsonb)")
        .bind(json!([{"legacy_id": key, "project": "seeded", "summary": "collides"}]))
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(r["created"], json!(1), "{r}");
    let mut t = db.begin().await.unwrap();
    let (r,): (Value,) = sqlx::query_as("select graph.import_links($1::jsonb, 'legacy')")
        .bind(json!([
            {"src": key, "rel": "blocks", "dst": "EXT-10"},
            {"src": "EXT-10", "rel": "blocks", "dst": key}
        ]))
        .fetch_one(&mut *t)
        .await
        .unwrap();
    t.commit().await.unwrap();
    assert_eq!(
        (r["created"].clone(), r["unknown"].clone()),
        (
            json!(0),
            json!([
                {"src": key, "rel": "blocks", "dst": "EXT-10", "reason": "ambiguous_src"},
                {"src": "EXT-10", "rel": "blocks", "dst": key, "reason": "ambiguous_dst"}
            ])
        ),
        "{r}"
    );
}

async fn plan_ticket(app: &Router, summary: &str, fields: Value) -> String {
    new_ticket(app, summary, fields).await
}

async fn ok(app: &Router, method: &str, uri: &str, kind: &str, body: Value) -> Value {
    let (status, out) = call(app, method, uri, kind, body).await;
    assert!(status.is_success(), "{method} {uri}: {status} {out}");
    out
}

#[tokio::test]
#[ignore = "needs HUB_TEST_DB_URI: sh tools/test-graph-pg.sh"]
async fn project_readiness_gates_execution_without_hiding_intake() {
    if migrations::Source::from_env().unwrap() != migrations::Source::Baseline {
        return;
    }

    let db = db().await;
    let app = legacy_app(db.clone(), callers::Callers::default());
    let policy = r#"[{"project":"readiness-fixture"}]"#;
    crate::seed::sync_ticket_readiness(&db, Some(policy))
        .await
        .unwrap();
    let error = crate::seed::sync_ticket_readiness(&db, Some(r#"[{"circle":"review"}]"#))
        .await
        .unwrap_err();
    let failure = error
        .downcast_ref::<sqlx::Error>()
        .unwrap()
        .as_database_error()
        .unwrap();
    assert_eq!(failure.code().as_deref(), Some("22023"));
    assert!(failure.message().contains("expected a project scope"));
    new_person(&app, "readiness-fixture-user").await;
    let code = new_ticket(
        &app,
        "Readiness intake",
        json!({
            "project":"readiness-fixture", "assignee":"readiness-fixture-user"
        }),
    )
    .await;
    let ticket_path = format!("/api/tickets/{code}");
    let intake = || {
        ok(
            &app,
            "GET",
            "/api/ticket-page?project=readiness-fixture",
            "agent",
            Value::Null,
        )
    };
    let ready = || {
        ok(
            &app,
            "GET",
            "/api/ticket-page?project=readiness-fixture&ready=true",
            "agent",
            Value::Null,
        )
    };
    let next = || {
        ok(
            &app,
            "GET",
            "/api/next?person=readiness-fixture-user",
            "agent",
            Value::Null,
        )
    };
    let detail = || ok(&app, "GET", &ticket_path, "agent", Value::Null);
    let patch = |body| call(&app, "PATCH", &ticket_path, "agent", body);
    let transition = |status| patch(json!({"status":status}));
    let contains = |page: Value, ticket: &str| {
        page["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["code"] == ticket)
    };
    let conflict = |(status, error): (StatusCode, Value), missing: &[&str]| {
        assert_eq!(status, StatusCode::CONFLICT, "{error}");
        assert_eq!(error["missing"], json!(missing), "{error}");
    };
    let transitioned = |(status, ticket): (StatusCode, Value), expected| {
        assert!(status.is_success(), "{status} {ticket}");
        assert_eq!(ticket["status"], expected);
    };

    let backlog = ok(
        &app,
        "GET",
        "/api/backlog?project=readiness-fixture",
        "agent",
        Value::Null,
    )
    .await;
    assert!(contains(backlog, &code));
    assert!(contains(intake().await, &code));
    assert!(!contains(ready().await, &code));
    assert_eq!(next().await["code"], Value::Null);
    conflict(
        transition("doing").await,
        &[
            "intent",
            "definition_of_done",
            "dependencies_declared",
            "cost_of_delay",
            "story_points",
        ],
    );

    let signed = legacy_app(
        db.clone(),
        callers::Callers::from_set(
            callers::CallerSet::new([("hub-web", "readiness-fixture-auth-test-material")]).unwrap(),
        ),
    );
    let graph_id: String = sqlx::query_scalar(
        "select g.node_id::text from graph.ticket g join tickets t on t.seq=g.ticket_seq \
         where g.account=public.instance_account() and t.code=$1",
    )
    .bind(&code)
    .fetch_one(&db)
    .await
    .unwrap();
    let projection = || async {
        let response = signed
            .clone()
            .oneshot(
                Request::get(format!(
                    "/api/property-graph?kind=node&label=ticket&id={graph_id}"
                ))
                .header(callers::CALLER_HEADER, "hub-web")
                .header(
                    "authorization",
                    "Bearer readiness-fixture-auth-test-material",
                )
                .header(tx::ACTOR_KIND_HEADER, "human")
                .header(tx::ACTOR_HEADER, "user:readiness-fixture-user")
                .body(Body::empty())
                .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        let page: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(page["total"], 1);
        page["items"][0]["properties"]["readiness"].clone()
    };
    let readiness = projection().await;
    assert_eq!(readiness["enforced"], true);
    assert!(
        readiness["planning_missing"]
            .as_array()
            .unwrap()
            .contains(&json!("intent")),
        "{readiness}"
    );
    assert!(
        readiness["start_missing"]
            .as_array()
            .is_some_and(|missing| !missing.is_empty()),
        "{readiness}"
    );

    transitioned(
        patch(json!({"properties":{
            "intent":"Make the status endpoint publish the verified state.",
            "definition_of_done":["Endpoint returns the proper state","Regression test passes"],
        }}))
        .await,
        "open",
    );
    let wsjf = format!("{ticket_path}/wsjf");
    ok(
        &app,
        "PUT",
        &wsjf,
        "agent",
        json!({"business_value":5,"time_criticality":3,"risk_opportunity":2}),
    )
    .await;
    conflict(
        transition("doing").await,
        &["dependencies_declared", "story_points"],
    );
    let estimate = format!("{ticket_path}/estimate");
    ok(&app, "PUT", &estimate, "agent", json!({"effort_sp":5})).await;
    conflict(transition("doing").await, &["dependencies_declared"]);
    transitioned(
        patch(json!({"properties":{"dependencies_declared":true}})).await,
        "open",
    );
    assert!(contains(ready().await, &code));
    assert_eq!(next().await["code"], code);
    let readiness = projection().await;
    assert_eq!(readiness["planning_missing"], json!([]));
    assert_eq!(readiness["start_missing"], json!([]));
    assert_eq!(
        readiness["ccpm_missing"],
        json!(["aggressive_hd"]),
        "{readiness}"
    );
    let (status, plan_error) =
        call(&app, "POST", "/api/scopes", "agent", json!({"root":code})).await;
    assert_eq!(status, StatusCode::CONFLICT, "{plan_error}");
    assert_eq!(
        plan_error,
        json!({"error":"scope_not_ready","tickets":[{"code":code,"missing":["aggressive_hd"]}]})
    );
    transitioned(transition("doing").await, "doing");
    transitioned(transition("open").await, "open");

    let blocker = new_ticket(
        &app,
        "Unfinished predecessor",
        json!({"project":"readiness-default"}),
    )
    .await;
    let predecessor = ok(
        &app,
        "POST",
        "/api/edges",
        "human",
        json!({
            "src":{"kind":"ticket","key":blocker},"rel":"blocks","dst":{"kind":"ticket","key":code}
        }),
    )
    .await;
    assert_eq!(predecessor["state"], "confirmed");
    conflict(transition("doing").await, &["unfinished_predecessor"]);
    assert!(!contains(ready().await, &code));
    assert_eq!(next().await["code"], Value::Null);
    let blocker_path = format!("/api/tickets/{blocker}");
    ok(
        &app,
        "PATCH",
        &blocker_path,
        "agent",
        json!({"status":"done"}),
    )
    .await;
    transitioned(transition("doing").await, "doing");
    conflict(transition("done").await, &["definition_of_done_evidence"]);
    conflict(
        patch(
            json!({"status":"done","properties":{"definition_of_done_evidence":{
                "Endpoint returns the proper state":"https://example.com/verification/endpoint"
            }}}),
        )
        .await,
        &["definition_of_done_evidence"],
    );
    assert_eq!(detail().await["status"], "doing");
    transitioned(
        patch(
            json!({"status":"done","properties":{"definition_of_done_evidence":{
                "Endpoint returns the proper state":"https://example.com/verification/endpoint",
                "Regression test passes":"https://example.com/verification/regression"
            }}}),
        )
        .await,
        "done",
    );

    let imported: Value = sqlx::query_scalar("select graph.import_tickets($1::jsonb)")
        .bind(
            json!([{"legacy_id":"RDY-1","project":"readiness-fixture","summary":"Imported work"}]),
        )
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(imported["created"], 1);
    let source_code: String =
        sqlx::query_scalar("select code from public.tickets where legacy_id='RDY-1'")
            .fetch_one(&db)
            .await
            .unwrap();
    let (status, fields) = fields(
        &app,
        &source_code,
        "agent",
        json!({"assignee":"readiness-fixture-user"}),
    )
    .await;
    assert!(status.is_success(), "{fields}");
    let actor = tx::Actor {
        id: "jira".into(),
        kind: "service:jira".into(),
        meta: None,
    };
    let mut source = tx::begin(&db, &actor).await.unwrap();
    sqlx::query(
        "update public.tickets set status='doing', imported_updated_at=now() where code=$1",
    )
    .bind(&source_code)
    .execute(&mut *source)
    .await
    .unwrap();
    source.commit().await.unwrap();
    let source_path = format!("/api/tickets/{source_code}");
    assert_eq!(
        ok(&app, "GET", &source_path, "agent", Value::Null).await["status"],
        "doing"
    );
    assert!(contains(intake().await, &source_code));
    assert!(!contains(ready().await, &source_code));
    assert_eq!(next().await["code"], Value::Null);

    let default = new_ticket(
        &app,
        "Default project readiness",
        json!({
            "project":"readiness-default","assignee":"readiness-fixture-user"
        }),
    )
    .await;
    let default_ready = "/api/ticket-page?project=readiness-default&ready=true";
    assert!(contains(
        ok(&app, "GET", default_ready, "agent", Value::Null).await,
        &default
    ));
    assert_eq!(next().await["code"], default);
    let default_path = format!("/api/tickets/{default}");
    ok(
        &app,
        "PATCH",
        &default_path,
        "agent",
        json!({"status":"doing"}),
    )
    .await;
    conflict(
        call(
            &app,
            "PATCH",
            &default_path,
            "agent",
            json!({"project":"readiness-fixture"}),
        )
        .await,
        &[
            "intent",
            "definition_of_done",
            "dependencies_declared",
            "cost_of_delay",
            "story_points",
        ],
    );
    assert_eq!(
        ok(&app, "GET", &default_path, "agent", Value::Null).await["project"],
        "readiness-default"
    );
    assert_eq!(
        ok(
            &app,
            "PATCH",
            &default_path,
            "agent",
            json!({"status":"done"})
        )
        .await["status"],
        "done"
    );
    let reclassified = ok(
        &app,
        "PATCH",
        &source_path,
        "agent",
        json!({"project":"readiness-default"}),
    )
    .await;
    assert_eq!(reclassified["status"], "doing");
    assert_eq!(reclassified["project"], "readiness-default");
    conflict(
        call(
            &app,
            "PATCH",
            &source_path,
            "agent",
            json!({"project":"readiness-fixture"}),
        )
        .await,
        &[
            "intent",
            "definition_of_done",
            "dependencies_declared",
            "cost_of_delay",
            "story_points",
        ],
    );

    ok(
        &app,
        "POST",
        "/api/scopes",
        "agent",
        json!({"root":default}),
    )
    .await;
    let marked = || async {
        sqlx::query_scalar::<_, i64>(
            "select d.marked from plan.dirty d join tickets t on t.seq=d.root_seq \
             where d.account=public.instance_account() and t.code=$1",
        )
        .bind(&default)
        .fetch_one(&db)
        .await
        .unwrap()
    };
    let initial_mark = marked().await;
    crate::seed::sync_ticket_readiness(&db, Some(policy))
        .await
        .unwrap();
    assert_eq!(marked().await, initial_mark);
    crate::seed::sync_ticket_readiness(
        &db,
        Some(r#"[{"project":"readiness-fixture"},{"project":"readiness-other"}]"#),
    )
    .await
    .unwrap();
    assert_eq!(marked().await, initial_mark + 1);
    ok(
        &app,
        "PATCH",
        &default_path,
        "agent",
        json!({"properties":{"intent":"Record the verified outcome"}}),
    )
    .await;
    assert_eq!(marked().await, initial_mark + 2);
    ok(
        &app,
        "PATCH",
        &default_path,
        "agent",
        json!({"project":"readiness-other-archive"}),
    )
    .await;
    assert_eq!(marked().await, initial_mark + 3);
}

/// Plan task codes by flag.
fn plan_codes(plan: &Value, pred: impl Fn(&Value) -> bool) -> Vec<String> {
    plan["plan"]["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|t| pred(t))
        .map(|t| t["code"].as_str().unwrap().to_owned())
        .collect()
}

/// End-to-end plan computation of a small scope through hub routes: scope, estimates and WSJF,
/// an external blocker, queued recomputation with skipping by input_hash, the next task, the baseline approval threshold,
/// fever points and the backlog by WSJF.
#[tokio::test]
#[ignore = "needs HUB_TEST_DB_URI: sh tools/test-graph-pg.sh"]
async fn plan_of_a_small_scope_through_the_router() {
    let db = db().await;
    let app = legacy_app(db.clone(), callers::Callers::default());
    new_person(&app, "pg-plan").await;
    new_person(&app, "pg-plan2").await;
    let r = plan_ticket(&app, "pg plan root", json!({})).await;
    let a = plan_ticket(&app, "pg plan a", json!({"assignee": "pg-plan"})).await;
    let b = plan_ticket(&app, "pg plan b", json!({"assignee": "pg-plan"})).await;
    let c = plan_ticket(
        &app,
        "pg plan c",
        json!({"assignee": "pg-plan2", "tags": ["feature"]}),
    )
    .await;
    let x = plan_ticket(&app, "pg plan outside blocker", json!({})).await;
    let edge = |src: &str, rel: &str, dst: &str| json!({"src": {"kind": "ticket", "key": src}, "rel": rel, "dst": {"kind": "ticket", "key": dst}});
    for (s, rel, d) in [
        (&a, "part_of", &r),
        (&b, "part_of", &r),
        (&c, "part_of", &r),
        (&a, "blocks", &b),
        (&b, "blocks", &c),
        (&x, "blocks", &a),
    ] {
        ok(&app, "POST", "/api/edges", "agent", edge(s, rel, d)).await;
    }

    // Scope and estimates; body checks before the database and the actor kind in the version.
    let scope = ok(&app, "POST", "/api/scopes", "agent", json!({"root": r})).await;
    assert_eq!(scope["root"], json!(r));
    assert_eq!(scope["actor_kind"], json!("agent"));
    let (status, e) = call(&app, "POST", "/api/scopes", "agent", json!({"root": r})).await;
    assert_eq!(
        (status, &e["error"]),
        (StatusCode::CONFLICT, &json!("scope_exists"))
    );
    let (status, _) = call(
        &app,
        "PUT",
        &format!("/api/tickets/{a}/estimate"),
        "agent",
        json!({"effort_sp": 4}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    ok(
        &app,
        "PUT",
        &format!("/api/tickets/{a}/estimate"),
        "agent",
        json!({"effort_sp": 3}),
    )
    .await;
    let est = ok(
        &app,
        "PUT",
        &format!("/api/tickets/{a}/estimate"),
        "agent",
        json!({"effort_sp": 3, "aggressive_hd": 4}),
    )
    .await;
    assert_eq!(
        (&est["aggressive_hd"], &est["actor_kind"]),
        (&json!(4), &json!("agent"))
    );
    ok(
        &app,
        "PUT",
        &format!("/api/tickets/{b}/estimate"),
        "agent",
        json!({"effort_sp": 2}),
    )
    .await;
    let w = ok(
        &app,
        "PUT",
        &format!("/api/tickets/{a}/wsjf"),
        "agent",
        json!({"business_value": 5, "time_criticality": 3, "risk_opportunity": 2}),
    )
    .await;
    assert_eq!((&w["cost_of_delay"], &w["wsjf"]), (&json!(10), &json!(333)));
    // Live versions for the ticket page forms: the last estimate and WSJF, B has no WSJF.
    let pf = ok(
        &app,
        "GET",
        &format!("/api/tickets/{a}/plan"),
        "agent",
        json!(null),
    )
    .await;
    assert_eq!(
        (&pf["estimate"]["aggressive_hd"], &pf["wsjf"]["wsjf"]),
        (&json!(4), &json!(333))
    );
    let pf = ok(
        &app,
        "GET",
        &format!("/api/tickets/{b}/plan"),
        "agent",
        json!(null),
    )
    .await;
    assert_eq!(
        (&pf["estimate"]["effort_sp"], &pf["wsjf"]),
        (&json!(2), &json!(null))
    );
    let versions: (i64,) = sqlx::query_as(
        "select count(*) from plan.ticket_estimate e join tickets t on t.seq = e.ticket_seq where t.code = $1",
    )
    .bind(&a)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(versions.0, 2, "two versions of the estimate");

    // Before the first recomputation the plan is computed on the fly.
    let live = ok(&app, "GET", &format!("/api/plan/{r}"), "agent", json!(null)).await;
    assert_eq!(live["source"], json!("live"));
    assert_eq!(live["pending"], json!(true));

    let mut conn = db.acquire().await.unwrap();
    let today = plan::local_now(&mut conn).await.unwrap().date();
    drop(conn);
    let run = || plan::recompute_dirty(&db, today);
    assert!(run().await.unwrap() >= 1);
    // The blocker outside the scope is open and has no projection: a milestone at today, A in the chain but not ready.
    let p = ok(&app, "GET", &format!("/api/plan/{r}"), "agent", json!(null)).await;
    assert_eq!(
        (&p["source"], &p["pending"]),
        (&json!("stored"), &json!(false))
    );
    let flagged =
        |p: &Value, f: &str| plan_codes(p, |t| t["flags"].as_array().unwrap().contains(&json!(f)));
    assert_eq!(flagged(&p, "external_blocker"), [a.as_str()]);
    let on_chain = plan_codes(&p, |t| t["on_chain"] == json!(true));
    assert_eq!(on_chain, [a.as_str(), b.as_str(), c.as_str()]);
    assert!(plan_codes(&p, |t| t["ready"] == json!(true)).is_empty());

    // The blocker is done: the status of the ticket outside the scope marks the scope, chain A -> B -> C.
    ok(
        &app,
        "PATCH",
        &format!("/api/tickets/{x}"),
        "agent",
        json!({"status": "done"}),
    )
    .await;
    assert!(run().await.unwrap() >= 1);
    let p = ok(&app, "GET", &format!("/api/plan/{r}"), "agent", json!(null)).await;
    let chain: Vec<i64> = p["plan"]["chain"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| l["seq"].as_i64().unwrap())
        .collect();
    let seq_of = |code: &str| {
        p["plan"]["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["code"] == json!(code))
            .unwrap()["seq"]
            .as_i64()
            .unwrap()
    };
    assert_eq!(chain, [seq_of(&a), seq_of(&b), seq_of(&c)]);
    assert_eq!(plan_codes(&p, |t| t["ready"] == json!(true)), [a.as_str()]);
    assert_eq!(flagged(&p, "estimate_defaulted"), [c.as_str()]);
    // C without an estimate: 5 points by the feature tag out of the chain's 11 half-days.
    assert_eq!(p["plan"]["defaulted_pct"], json!(5 * 100 / 11));
    assert_eq!(p["plan"]["wsjf_root"], json!(10 * 100 / 3));

    // A repeat without changes: the same input_hash, plan.current is not touched.
    let at = |db: PgPool, root: String| async move {
        let (t,): (chrono::DateTime<chrono::Utc>,) = sqlx::query_as(
            "select c.computed_at from plan.current c join tickets t on t.seq = c.root_seq where t.code = $1",
        )
        .bind(root)
        .fetch_one(&db)
        .await
        .unwrap();
        t
    };
    let before = at(db.clone(), r.clone()).await;
    sqlx::query("select plan.mark_now('demo', array[(select seq from tickets where code = $1)])")
        .bind(&r)
        .execute(&db)
        .await
        .unwrap();
    run().await.unwrap();
    assert_eq!(at(db.clone(), r.clone()).await, before);
    let p = ok(&app, "GET", &format!("/api/plan/{r}"), "agent", json!(null)).await;
    assert_eq!(p["pending"], json!(false));

    // Next task.
    let n = ok(
        &app,
        "GET",
        "/api/next?person=pg-plan",
        "agent",
        json!(null),
    )
    .await;
    assert_eq!((&n["code"], &n["scope"]), (&json!(a), &json!(r)));
    let (status, e) = call(
        &app,
        "GET",
        "/api/next?person=pg-nobody",
        "agent",
        json!(null),
    )
    .await;
    assert_eq!(
        (status, &e["error"]),
        (StatusCode::NOT_FOUND, &json!("unknown_person"))
    );
    let (status, _) = call(
        &app,
        "GET",
        "/api/next?person=Bad_One",
        "agent",
        json!(null),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // Baseline: an agent may not; a human hits the default estimate threshold until accepting it explicitly.
    let uri = format!("/api/plan/{r}/baseline");
    let (status, e) = call(&app, "POST", &uri, "agent", json!({})).await;
    assert_eq!(
        (status, &e["error"]),
        (StatusCode::FORBIDDEN, &json!("approve_requires_human"))
    );
    let (status, e) = call(&app, "POST", &uri, "human", json!({})).await;
    assert_eq!(
        (status, &e["error"], &e["defaulted_pct"]),
        (
            StatusCode::CONFLICT,
            &json!("defaults_over_threshold"),
            &json!(45)
        )
    );
    let b1 = ok(
        &app,
        "POST",
        &uri,
        "human",
        json!({"accept_defaults": true}),
    )
    .await;
    assert_eq!(b1["baseline"]["accepted_defaults"], json!(true));
    assert_eq!(b1["baseline"]["approved_kind"], json!("human"));
    assert_eq!(b1["result"]["chain"].as_array().unwrap().len(), 3);
    assert!(run().await.unwrap() >= 1);
    let p = ok(&app, "GET", &format!("/api/plan/{r}"), "agent", json!(null)).await;
    assert_eq!(p["baseline"]["id"], b1["baseline"]["id"]);
    assert_eq!(p["plan"]["buffers"][0]["zone"], json!("green"));
    let fever: Vec<(String, String)> = sqlx::query_as(
        "select f.buffer_key, f.zone from plan.fever_point f join tickets t on t.seq = f.root_seq \
         where t.code = $1 and f.day = $2 order by 1",
    )
    .bind(&r)
    .bind(today)
    .fetch_all(&db)
    .await
    .unwrap();
    assert!(fever.contains(&("pb".into(), "green".into())), "{fever:?}");
    let f = ok(
        &app,
        "GET",
        &format!("/api/plan/{r}/fever"),
        "agent",
        json!(null),
    )
    .await;
    assert_eq!(f["baseline"]["id"], b1["baseline"]["id"]);
    assert!(
        f["points"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["buffer_key"] == json!("pb")
                && p["zone"] == json!("green")
                && p["baseline_id"] == b1["baseline"]["id"]),
        "{f}"
    );

    // The second baseline replaces the first; one is live.
    let b2 = ok(
        &app,
        "POST",
        &uri,
        "human",
        json!({"accept_defaults": true}),
    )
    .await;
    let live: Vec<(i64,)> = sqlx::query_as(
        "select b.id from plan.baseline_live b join tickets t on t.seq = b.root_seq where t.code = $1",
    )
    .bind(&r)
    .fetch_all(&db)
    .await
    .unwrap();
    assert_eq!(live, [(b2["baseline"]["id"].as_i64().unwrap(),)]);

    // A new scope version; the scope list.
    let s2 = ok(
        &app,
        "PUT",
        &format!("/api/scopes/{r}"),
        "human",
        json!({"max_defaulted_pct": 50}),
    )
    .await;
    assert_eq!(s2["max_defaulted_pct"], json!(50));
    assert_ne!(s2["id"], scope["id"]);
    // Only a human changes thresholds; an agent's PUT without thresholds keeps them.
    let (status, e) = call(
        &app,
        "PUT",
        &format!("/api/scopes/{r}"),
        "agent",
        json!({"max_defaulted_pct": 100}),
    )
    .await;
    assert_eq!(
        (status, &e["error"]),
        (StatusCode::FORBIDDEN, &json!("thresholds_require_human"))
    );
    let s3 = ok(
        &app,
        "PUT",
        &format!("/api/scopes/{r}"),
        "agent",
        json!({"due_date": "2030-01-15"}),
    )
    .await;
    assert_eq!(
        (&s3["due_date"], &s3["max_defaulted_pct"], &s3["actor_kind"]),
        (&json!("2030-01-15"), &json!(50), &json!("agent"))
    );
    let list = ok(&app, "GET", "/api/scopes", "agent", json!(null)).await;
    assert!(
        list.as_array()
            .unwrap()
            .iter()
            .any(|s| s["root"] == json!(r) && s["baseline_id"] == b2["baseline"]["id"])
    );

    // Backlog: leaves by WSJF, without WSJF last; umbrella R is not a leaf.
    let bl = ok(
        &app,
        "GET",
        "/api/backlog?project=widgets&limit=500",
        "agent",
        json!(null),
    )
    .await;
    let codes: Vec<&str> = bl["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["code"].as_str().unwrap())
        .collect();
    let pos = |c: &str| codes.iter().position(|x| *x == c);
    assert!(pos(&a).unwrap() < pos(&b).unwrap(), "{codes:?}");
    assert_eq!(pos(&r), None);
    assert!(
        bl["scopes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["root"] == json!(r) && s["wsjf_root"] == json!(333))
    );

    if migrations::Source::from_env().unwrap() != migrations::Source::Baseline {
        return;
    }

    let signed = legacy_app(
        db.clone(),
        callers::Callers::from_set(
            callers::CallerSet::new([("hub-web", "wsjf-fixture-secret-synthetic-material")])
                .unwrap(),
        ),
    );
    let graph_ticket = |code: &str| {
        let db = db.clone();
        let signed = signed.clone();
        let code = code.to_owned();
        async move {
            let id: String = sqlx::query_scalar(
                "select g.node_id::text from graph.ticket g join tickets t on t.seq = g.ticket_seq \
                 where g.account = public.instance_account() and t.code = $1",
            )
            .bind(&code)
            .fetch_one(&db)
            .await
            .unwrap();
            let response = signed
                .oneshot(
                    Request::get(format!(
                        "/api/property-graph?kind=node&label=ticket&id={id}"
                    ))
                    .header(callers::CALLER_HEADER, "hub-web")
                    .header(
                        "authorization",
                        "Bearer wsjf-fixture-secret-synthetic-material",
                    )
                    .header(tx::ACTOR_KIND_HEADER, "human")
                    .header(tx::ACTOR_HEADER, "user:wsjf_fixture")
                    .body(Body::empty())
                    .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
                .await
                .unwrap();
            let page: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(page["total"], 1);
            assert_eq!(page["items"][0]["properties"]["code"], code);
            page["items"][0]["properties"].clone()
        }
    };

    assert_eq!(graph_ticket(&a).await["wsjf"], w["wsjf"]);
    assert!(
        graph_ticket(&b).await["wsjf"].is_null(),
        "estimate without WSJF inputs"
    );
    let without_estimate = ok(
        &app,
        "PUT",
        &format!("/api/tickets/{x}/wsjf"),
        "agent",
        json!({"business_value": 5, "time_criticality": 3, "risk_opportunity": 2}),
    )
    .await;
    assert_eq!(without_estimate["cost_of_delay"], 10);
    assert!(
        graph_ticket(&x).await["wsjf"].is_null(),
        "WSJF inputs without an estimate"
    );

    ok(
        &app,
        "PUT",
        &format!("/api/tickets/{a}/estimate"),
        "agent",
        json!({"effort_sp": 5}),
    )
    .await;
    assert_eq!(graph_ticket(&a).await["wsjf"], 200);

    let (status, error) = call(
        &app,
        "PATCH",
        &format!("/api/tickets/{a}"),
        "agent",
        json!({"summary":"pg attempted WSJF overwrite", "properties":{"wsjf":999}}),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{error}");
    assert_eq!(error["error"], "ontology_validation");
    let properties = graph_ticket(&a).await;
    assert_eq!(properties["summary"], "pg plan a");
    assert_eq!(properties["wsjf"], 200);
}

/// Two transactions touch scopes A and B in different orders: marks accumulate until commit and
/// are written in one command in root order, so no update waits for a plan.dirty row, and the commits do not
/// form a ring (before the fix: `deadlock detected` in plan.ticket_dirty).
#[tokio::test]
#[ignore = "needs HUB_TEST_DB_URI: sh tools/test-graph-pg.sh"]
async fn opposite_scope_writes_do_not_deadlock() {
    let db = db().await;
    let app = legacy_app(db.clone(), callers::Callers::default());
    let ra = plan_ticket(&app, "pg dl root a", json!({})).await;
    let rb = plan_ticket(&app, "pg dl root b", json!({})).await;
    let a = plan_ticket(&app, "pg dl a", json!({})).await;
    let a2 = plan_ticket(&app, "pg dl a2", json!({})).await;
    let b = plan_ticket(&app, "pg dl b", json!({})).await;
    let b2 = plan_ticket(&app, "pg dl b2", json!({})).await;
    for (s, d) in [(&a, &ra), (&a2, &ra), (&b, &rb), (&b2, &rb)] {
        ok(
            &app,
            "POST",
            "/api/edges",
            "agent",
            json!({"src": {"kind": "ticket", "key": s}, "rel": "part_of", "dst": {"kind": "ticket", "key": d}}),
        )
        .await;
    }
    ok(&app, "POST", "/api/scopes", "agent", json!({"root": ra})).await;
    ok(&app, "POST", "/api/scopes", "agent", json!({"root": rb})).await;
    let roots = vec![ra.clone(), rb.clone()];
    let marked = |db: PgPool, roots: Vec<String>| async move {
        let rows: Vec<(i64,)> = sqlx::query_as(
            "select d.marked from plan.dirty d join tickets t on t.seq = d.root_seq \
             where t.code = any($1) order by t.code",
        )
        .bind(roots)
        .fetch_all(&db)
        .await
        .unwrap();
        rows.into_iter().map(|r| r.0).collect::<Vec<_>>()
    };
    let before = marked(db.clone(), roots.clone()).await;
    let agent = tx::Actor {
        id: "test:agent".into(),
        kind: "agent".into(),
        meta: None,
    };
    async fn set_done(t: &mut sqlx::Transaction<'static, sqlx::Postgres>, code: &str) {
        sqlx::query("update tickets set status = 'done' where code = $1")
            .bind(code)
            .execute(&mut **t)
            .await
            .unwrap();
    }
    let steps = async {
        let mut t1 = tx::begin(&db, &agent).await.unwrap();
        let mut t2 = tx::begin(&db, &agent).await.unwrap();
        set_done(&mut t1, &a).await;
        set_done(&mut t2, &b2).await;
        set_done(&mut t1, &b).await;
        set_done(&mut t2, &a2).await;
        let (c1, c2) = tokio::join!(t1.commit(), t2.commit());
        c1.unwrap();
        c2.unwrap();
    };
    tokio::time::timeout(Duration::from_secs(20), steps)
        .await
        .expect("writes to scopes A and B in opposite order wait for each other");
    let after = marked(db.clone(), roots).await;
    assert_eq!(after.len(), 2);
    assert_eq!(
        after,
        [before[0] + 2, before[1] + 2],
        "{before:?} -> {after:?}"
    );
}

/// Scopes deferred by the write limit are not picked from the queue and do not hold its head.
#[tokio::test]
#[ignore = "needs HUB_TEST_DB_URI: sh tools/test-graph-pg.sh"]
async fn throttled_scopes_do_not_hold_the_dirty_queue() {
    let db = db().await;
    let app = legacy_app(db.clone(), callers::Callers::default());
    let ra = plan_ticket(&app, "pg throttle root a", json!({})).await;
    let rb = plan_ticket(&app, "pg throttle root b", json!({})).await;
    // Scope A is marked before B: without skipping, the deferred A would stand at the head of the queue.
    ok(&app, "POST", "/api/scopes", "agent", json!({"root": ra})).await;
    ok(&app, "POST", "/api/scopes", "agent", json!({"root": rb})).await;
    let seq = |code: String| {
        let db = db.clone();
        async move {
            let (s,): (i64,) = sqlx::query_as("select seq from tickets where code = $1")
                .bind(code)
                .fetch_one(&db)
                .await
                .unwrap();
            s
        }
    };
    let (a, b) = (seq(ra).await, seq(rb.clone()).await);
    let pending = |root: i64| {
        let db = db.clone();
        async move {
            let (p,): (bool,) = sqlx::query_as(
                "select marked > done from plan.dirty where account = 'demo' and root_seq = $1",
            )
            .bind(root)
            .fetch_one(&db)
            .await
            .unwrap();
            p
        }
    };
    assert!(pending(a).await && pending(b).await);
    // A and all other dirty scopes earlier than B are deferred (other tests of the same database left them): a pass of one
    // scope must take B.
    let ahead: Vec<(i64,)> = sqlx::query_as(
        "select root_seq from plan.dirty where account = 'demo' and marked > done and root_seq <> $1 \
         and since <= (select since from plan.dirty where account = 'demo' and root_seq = $1)",
    )
    .bind(b)
    .fetch_all(&db)
    .await
    .unwrap();
    assert!(ahead.iter().any(|r| r.0 == a), "{ahead:?}");
    let log = std::sync::Mutex::new(plan::WriteLog::default());
    let now = std::time::Instant::now();
    for (root,) in &ahead {
        for _ in 0..plan::WRITE_LIMIT {
            log.lock().unwrap().record(*root, now);
        }
    }
    let mut conn = db.acquire().await.unwrap();
    let today = plan::local_now(&mut conn).await.unwrap().date();
    drop(conn);
    plan::recompute_dirty_with(&db, today, &log, 1)
        .await
        .unwrap();
    assert!(
        !pending(b).await,
        "B is recomputed although A is ahead of it"
    );
    let p = ok(
        &app,
        "GET",
        &format!("/api/plan/{rb}"),
        "agent",
        json!(null),
    )
    .await;
    assert_eq!(p["source"], json!("stored"));
}

/// Document sync through a hub route with the caller check and an actor in the transaction.
#[tokio::test]
#[ignore = "needs HUB_TEST_DB_URI: sh tools/test-graph-pg.sh"]
async fn document_sync_binds_the_caller_to_its_repository_and_maps_errors() {
    let db = db().await;
    let secret = &"d".repeat(40);
    let app = legacy_app(
        db.clone(),
        callers::Callers::from_set(
            callers::CallerSet::new([("docs-widgets", secret), ("hub-web", &"w".repeat(40))])
                .unwrap(),
        ),
    );
    let post = |body: Value| {
        let app = app.clone();
        async move {
            let req = Request::post("/api/documents/sync")
                .header("content-type", "application/json")
                .header(crate::callers::CALLER_HEADER, "docs-widgets")
                .header("authorization", format!("Bearer {secret}"))
                .body(Body::from(body.to_string()))
                .unwrap();
            let res = app.oneshot(req).await.unwrap();
            let status = res.status();
            let bytes = axum::body::to_bytes(res.into_body(), 1 << 20)
                .await
                .unwrap();
            (
                status,
                serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null),
            )
        }
    };
    // This test's revisions are unique: the database is shared with other runs of the same container.
    let pid = std::process::id();
    let rev = |n: u32| format!("{:040x}", (u64::from(pid) << 8) | u64::from(n));
    let path = format!("docs/superpowers/specs/pg-{pid}.md");
    let snap = |n: u32, ancestors: Vec<String>| {
        json!({"repo": "acme/widgets", "revision": rev(n), "ancestors": ancestors,
               "documents": [{"path": path, "body": "# PG\n"}]})
    };
    let first = rev(1);
    let prev: Option<(String,)> = sqlx::query_as(
        "select revision from repository_document_sync_state where repo = 'acme/widgets'",
    )
    .fetch_optional(&db)
    .await
    .unwrap();
    let mut ancestors = vec![first.clone()];
    ancestors.extend(prev.map(|p| p.0));
    let (status, out) = post(snap(1, ancestors)).await;
    assert_eq!(status, StatusCode::OK, "{out}");
    assert_eq!(out["repo"], "acme/widgets");
    // Actor in the transaction: the in_project edge was set by the caller, kind service:docs-widgets.
    let (by, kind): (String, String) = sqlx::query_as(
        "select e.created_by, e.confirmed_kind from graph.edge e join graph.document d on d.node_id = e.src \
         where d.repo = 'acme/widgets' and d.path = $1 and e.rel = 'in_project'",
    )
    .bind(&path)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(
        (by.as_str(), kind.as_str()),
        ("docs-widgets", "service:docs-widgets")
    );
    // Another repository: 403 before the database function; a stale revision 409; an invalid snapshot 422.
    let mut other = snap(2, vec![rev(2), first.clone()]);
    other["repo"] = json!("acme/apps");
    assert_eq!(post(other).await.0, StatusCode::FORBIDDEN);
    let (status, out) = post(snap(3, vec![rev(3)])).await;
    assert_eq!(
        (status, out["error"].as_str()),
        (StatusCode::CONFLICT, Some("stale"))
    );
    let (status, out) =
        post(json!({"repo": "acme/widgets", "revision": "bad", "ancestors": [], "documents": []}))
            .await;
    assert_eq!(
        (status, out["error"].as_str()),
        (StatusCode::UNPROCESSABLE_ENTITY, Some("invalid_snapshot"))
    );
}

/// sqlx applies a skipped lower migration that arrived after a higher one (on main 0013 and 0014; a branch with 0015 or 0016 after 0017 is renumbered to 0018+).
#[tokio::test]
#[ignore = "needs HUB_TEST_DB_URI: sh tools/test-graph-pg.sh"]
async fn sqlx_applies_a_lower_migration_merged_later() {
    let uri = std::env::var("HUB_TEST_DB_URI").expect(IGNORE);
    let admin = PgPoolOptions::new()
        .max_connections(1)
        .connect(&uri)
        .await
        .unwrap();
    let name = format!("hub_order_{}", std::process::id());
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "drop database if exists {name}"
    )))
    .execute(&admin)
    .await
    .unwrap();
    sqlx::query(sqlx::AssertSqlSafe(format!("create database {name}")))
        .execute(&admin)
        .await
        .unwrap();
    let (base, _) = uri.rsplit_once('/').unwrap();
    let db = PgPoolOptions::new()
        .max_connections(1)
        .connect(&format!("{base}/{name}"))
        .await
        .unwrap();
    let dir = std::env::temp_dir().join(format!("hub-migration-order-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("0001_a.sql"), "create table a (x int);").unwrap();
    std::fs::write(dir.join("0017_c.sql"), "create table c (x int);").unwrap();
    sqlx::migrate::Migrator::new(dir.as_path())
        .await
        .unwrap()
        .run(&db)
        .await
        .unwrap();
    std::fs::write(dir.join("0013_b.sql"), "create table b (x int);").unwrap();
    sqlx::migrate::Migrator::new(dir.as_path())
        .await
        .unwrap()
        .run(&db)
        .await
        .unwrap();
    let (n,): (i64,) =
        sqlx::query_as("select count(*) from _sqlx_migrations where version in (1, 13, 17)")
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(n, 3);
    db.close().await;
    std::fs::remove_dir_all(&dir).unwrap();
    sqlx::query(sqlx::AssertSqlSafe(format!("drop database {name}")))
        .execute(&admin)
        .await
        .unwrap();
}

#[tokio::test]
#[ignore = "needs HUB_TEST_DB_URI: sh tools/test-graph-pg.sh"]
async fn ontology_sql_preserves_graph_identity_and_seeds_type_definitions() {
    if migrations::Source::from_env().unwrap() != migrations::Source::Baseline {
        return;
    }
    db().await.close().await;
    // This migration fixture deliberately seeds unattached meeting nodes before their projections.
    let db = owner().await;
    let mut tx = tx::begin(&db, &tx::Actor::seed("seed:ontology_test"))
        .await
        .unwrap();
    sqlx::raw_sql(
        "insert into public.tickets (project, code, summary) values ('widgets', 'ontology-case', 'Task'); \
         insert into graph.node (kind, key) values ('meeting', 'ontology-case'); \
         insert into graph.edge (src, src_kind, rel, dst, dst_kind) \
         select gt.node_id, 'ticket', 'discussed_in', m.id, 'meeting' from graph.ticket gt \
         join public.tickets ticket on ticket.seq = gt.ticket_seq cross join graph.node m \
         where ticket.code = 'ontology-case' \
         and m.kind = 'meeting' and m.key = 'ontology-case'; \
         with s as (insert into graph.node (kind, key) values ('meeting_series', 'ontology-case') returning id) \
         insert into graph.meeting_series (series, node_id, title, readers, properties) \
         select 'ontology-case', id, 'Series', '{}', '[]' from s; \
         insert into graph.meeting_occurrence (series, occurrence, node_id, title, starts_at, properties) \
         select 'ontology-case', 'first', id, 'Meeting', now(), '[]' from graph.node \
         where kind = 'meeting' and key = 'ontology-case'; \
         insert into graph.meeting_capture (series, occurrence, external_id, source, segments) \
         values ('ontology-case', 'first', 'sample', 'test', '[]'); \
         insert into graph.meeting_ticket (series, occurrence, ticket_seq, relation, capture_id, segment_index) \
         select 'ontology-case', 'first', seq, 'discussed_in', 'sample', 0 from public.tickets \
         where code = 'ontology-case';",
    )
    .execute(&mut *tx)
    .await
    .unwrap();
    let (id, name, properties): (i64, Option<String>, Value) = sqlx::query_as(
        "select id, name, properties from graph.edge where rel = 'discussed_in' and created_by = 'seed:ontology_test'",
    )
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    assert_eq!((name, properties), (None, json!({})));
    let discussion: (Option<String>, Value) = sqlx::query_as(
        "select name, properties from graph.meeting_ticket where series = 'ontology-case'",
    )
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    assert_eq!(discussion, (None, json!({})));
    let transcript: (i64, String) = sqlx::query_as(
        "select n.id, n.key from graph.meeting_capture c join graph.node n on n.id = c.node_id \
         where c.series = 'ontology-case' and n.kind = 'transcript'",
    )
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    assert_eq!(transcript.1.len(), 64);
    let replay: i64 = sqlx::query_scalar(
        "insert into graph.meeting_capture (series, occurrence, external_id, source, segments) \
         values ('ontology-case', 'first', 'sample', 'test', '[]') \
         on conflict (account, series, occurrence, external_id) do update set segments = excluded.segments \
         returning node_id",
    )
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    assert_eq!(replay, transcript.0);

    let graph: (String, Value, String, Value) = sqlx::query_as(
        "with updated_edge as (update graph.edge set name = 'Discussion', properties = '{\"source\":\"import\"}' \
         where id = $1 returning src, name, properties), \
         updated_node as (update graph.node set name = 'Task', properties = '{\"done\":false}' \
         where id = (select src from updated_edge) returning name, properties) \
         select n.name, n.properties, e.name, e.properties from updated_node n, updated_edge e",
    )
    .bind(id)
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    assert_eq!(
        graph,
        (
            "Task".into(),
            json!({"done": false}),
            "Discussion".into(),
            json!({"source": "import"})
        ),
    );
    let definitions: Vec<(String, String, Value)> = sqlx::query_as(
        "select node_kind, key, descriptor from graph.property_definition \
         where account = public.instance_account() and key in ('status', 'starts_at') order by node_kind",
    )
    .fetch_all(&mut *tx)
    .await
    .unwrap();
    assert_eq!(
        definitions,
        [
            (
                "meeting".into(),
                "starts_at".into(),
                json!({"type": "datetime", "required": true, "storage": "native"})
            ),
            (
                "ticket".into(),
                "status".into(),
                json!({"type": "string", "required": true, "storage": "native"})
            ),
        ],
    );
    let contained: (bool, bool, bool) = sqlx::query_as(
        "select single, acyclic, needs_confirm from graph.rel_shape where account = public.instance_account() \
         and (rel, src_kind, dst_kind) = ('contains', 'meeting_series', 'meeting')",
    )
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    assert_eq!(contained, (false, false, false));
    let references: Vec<(String, Value)> = sqlx::query_as(
        "select key, descriptor from graph.property_definition where account = public.instance_account() \
         and (rel, src_kind, dst_kind) = ('discussed_in', 'ticket', 'meeting') order by key",
    )
    .fetch_all(&mut *tx)
    .await
    .unwrap();
    assert_eq!(
        references,
        [
            (
                "capture_id".into(),
                json!({"type": "string", "required": true, "storage": "native"})
            ),
            (
                "segment_index".into(),
                json!({"type": "integer", "required": true, "storage": "native"})
            ),
        ],
    );
    let error = sqlx::query("update graph.edge set properties = '[]' where id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await
        .unwrap_err();
    assert_eq!(
        error.as_database_error().unwrap().code().as_deref(),
        Some("GPRVL")
    );
    tx.rollback().await.unwrap();
}

#[tokio::test]
#[ignore = "needs HUB_TEST_DB_URI: sh tools/test-graph-pg.sh"]
async fn ontology_validation_checks_final_rows_and_late_required_fields() {
    if migrations::Source::from_env().unwrap() != migrations::Source::Baseline {
        return;
    }
    let db = db().await;
    let admin = owner().await;
    let validation_error = |error: sqlx::Error, reason: &str| {
        let error = error.as_database_error().unwrap();
        assert_eq!(error.code().as_deref(), Some("GPRVL"));
        assert_eq!(error.message(), reason);
    };
    sqlx::raw_sql(
        "insert into graph.node_kind (kind) values ('ontology_validation_fixture'); \
         insert into graph.node_write_policy (kind) values ('ontology_validation_fixture'); \
         insert into graph.node (kind, key) values ('ontology_validation_fixture', 'existing');",
    )
    .execute(&admin)
    .await
    .unwrap();
    let error = sqlx::query("insert into graph.node_write_policy (kind) values ('ticket')")
        .execute(&admin)
        .await
        .unwrap_err();
    validation_error(
        error,
        "kind: built-in node types cannot be enabled for generic writes",
    );

    let required = "insert into graph.property_definition (node_kind, key, descriptor) values \
        ('ontology_validation_fixture', 'rank', '{\"type\":\"integer\",\"required\":true}')";
    validation_error(
        sqlx::query(required).execute(&admin).await.unwrap_err(),
        "rank: required property is missing or null",
    );
    let mut definition = admin.begin().await.unwrap();
    sqlx::query(required)
        .execute(&mut *definition)
        .await
        .unwrap();
    sqlx::query(
        "update graph.node set properties = '{\"rank\":2147483647}' \
         where kind = 'ontology_validation_fixture' and key = 'existing'",
    )
    .execute(&mut *definition)
    .await
    .unwrap();
    definition.commit().await.unwrap();

    let write = "insert into graph.node (kind, key, properties) values \
        ('ontology_validation_fixture', $1, $2::jsonb)";
    for (properties, reason) in [
        ("{}", "rank: required property is missing or null"),
        (
            "{\"rank\":null}",
            "rank: required property is missing or null",
        ),
        ("{\"rank\":2147483648}", "rank: expected integer"),
        ("{\"rank\":1.5}", "rank: expected integer"),
        ("{\"rank\":\"invalid-fixture\"}", "rank: expected integer"),
    ] {
        let mut tx = db.begin().await.unwrap();
        sqlx::query(write)
            .bind("invalid")
            .bind(properties)
            .execute(&mut *tx)
            .await
            .unwrap();
        validation_error(tx.commit().await.unwrap_err(), reason);
    }

    let mut tx = db.begin().await.unwrap();
    sqlx::query(write)
        .bind("deferred")
        .bind("{}")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query(
        "update graph.node set properties = '{\"rank\":4}' \
         where kind = 'ontology_validation_fixture' and key = 'deferred'",
    )
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();
}

/// The instance row (step 2.3) on a separate database: the service does not start without the row, seeding twice gives the same row,
/// a different account is rejected and writes nothing, a time zone change goes through; the startup check runs as role hub.
#[tokio::test]
#[ignore = "needs HUB_TEST_DB_URI: sh tools/test-graph-pg.sh"]
async fn instance_seed_twice_and_the_service_check() {
    let uri = std::env::var("HUB_TEST_DB_URI").expect(IGNORE);
    let admin = PgPoolOptions::new()
        .max_connections(1)
        .connect(&uri)
        .await
        .unwrap();
    let name = format!("hub_instance_{}", std::process::id());
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "drop database if exists {name}"
    )))
    .execute(&admin)
    .await
    .unwrap();
    sqlx::query(sqlx::AssertSqlSafe(format!("create database {name}")))
        .execute(&admin)
        .await
        .unwrap();
    let (base, _) = uri.rsplit_once('/').unwrap();
    let owner = PgPoolOptions::new()
        .max_connections(1)
        .connect(&format!("{base}/{name}"))
        .await
        .unwrap();
    migrations::migrator().unwrap().run(&owner).await.unwrap();
    let hub = PgPoolOptions::new()
        .max_connections(1)
        .after_connect(|conn, _| {
            Box::pin(async move {
                sqlx::query("set role hub").execute(conn).await?;
                Ok(())
            })
        })
        .connect(&format!("{base}/{name}"))
        .await
        .unwrap();
    let with = |account: &str, tz: &str| {
        let (account, tz) = (account.to_owned(), tz.to_owned());
        Config::from_lookup(move |k| match k {
            "HUB_ACCOUNT" => Some(account.clone()),
            "HUB_TIMEZONE" => Some(tz.clone()),
            _ => None,
        })
        .unwrap()
    };
    let row = || async {
        sqlx::query_as::<_, (String, String, Option<i32>, Option<String>, Option<Vec<String>>)>(
            "select account, timezone, mailbox_pending_limit, mailbox_pending_ttl::text, document_roots \
             from public.instance",
        )
        .fetch_all(&owner)
        .await
        .unwrap()
    };

    let err = format!("{:#}", install().check_instance(&hub).await.unwrap_err());
    assert!(err.contains("no row"), "{err}");

    migrations::seed_instance(&owner, &install()).await.unwrap();
    let first = row().await;
    assert_eq!(
        first,
        [(
            "demo".to_owned(),
            "Europe/Helsinki".to_owned(),
            Some(20),
            None,
            Some(vec!["docs/superpowers".to_owned()])
        )]
    );
    migrations::seed_instance(&owner, &install()).await.unwrap();
    assert_eq!(row().await, first, "second seed changes nothing");
    install().check_instance(&hub).await.unwrap();

    let err = format!(
        "{:#}",
        migrations::seed_instance(&owner, &with("acme", "UTC"))
            .await
            .unwrap_err()
    );
    assert!(err.contains("HUB_ACCOUNT differs"), "{err}");
    assert_eq!(row().await, first, "refused seed writes nothing");
    let err = format!(
        "{:#}",
        with("acme", "Europe/Helsinki")
            .check_instance(&hub)
            .await
            .unwrap_err()
    );
    assert!(err.contains("belongs to account \"demo\""), "{err}");
    let err = format!(
        "{:#}",
        with("demo", "Mars/Olympus")
            .check_instance(&hub)
            .await
            .unwrap_err()
    );
    assert!(err.contains("not a time zone Postgres knows"), "{err}");
    let err = format!(
        "{:#}",
        migrations::seed_instance(&owner, &with("demo", "Mars/Olympus"))
            .await
            .unwrap_err()
    );
    assert!(err.contains("not a time zone Postgres knows"), "{err}");
    // Postgres accepts an abbreviation and a POSIX offset in `at time zone`, but they are not in pg_timezone_names.
    for bad in ["MSK", "UTC+3"] {
        let err = format!(
            "{:#}",
            with("demo", bad).check_instance(&hub).await.unwrap_err()
        );
        assert!(
            err.contains("not a time zone Postgres knows"),
            "{bad}: {err}"
        );
        let err = format!(
            "{:#}",
            migrations::seed_instance(&owner, &with("demo", bad))
                .await
                .unwrap_err()
        );
        assert!(
            err.contains("not a time zone Postgres knows"),
            "{bad}: {err}"
        );
    }

    migrations::seed_instance(&owner, &with("demo", "UTC"))
        .await
        .unwrap();
    assert_eq!(row().await[0].1, "UTC");
    // The service with the previous env starts: the Job changes the time zone, the service only warns.
    install().check_instance(&hub).await.unwrap();

    hub.close().await;
    owner.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!("drop database {name}")))
        .execute(&admin)
        .await
        .unwrap();
}

/// Installation time zone in the plan and the queue (step 2.5) on a separate database: at a day boundary UTC and Europe/Helsinki give
/// different todays, and with Europe/Helsinki local time and day match an explicit zone literal, including at daylight
/// saving transitions. Queries run as role hub.
#[tokio::test]
#[ignore = "needs HUB_TEST_DB_URI: sh tools/test-graph-pg.sh"]
async fn today_follows_the_instance_timezone() {
    let uri = std::env::var("HUB_TEST_DB_URI").expect(IGNORE);
    let admin = PgPoolOptions::new()
        .max_connections(1)
        .connect(&uri)
        .await
        .unwrap();
    let name = format!("hub_timezone_{}", std::process::id());
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "drop database if exists {name}"
    )))
    .execute(&admin)
    .await
    .unwrap();
    sqlx::query(sqlx::AssertSqlSafe(format!("create database {name}")))
        .execute(&admin)
        .await
        .unwrap();
    let (base, _) = uri.rsplit_once('/').unwrap();
    let owner = PgPoolOptions::new()
        .max_connections(1)
        .connect(&format!("{base}/{name}"))
        .await
        .unwrap();
    historical_migrator(migrations::migrator().unwrap())
        .run(&owner)
        .await
        .unwrap();
    let hub = PgPoolOptions::new()
        .max_connections(1)
        .after_connect(|conn, _| {
            Box::pin(async move {
                sqlx::query("set role hub").execute(conn).await?;
                Ok(())
            })
        })
        .connect(&format!("{base}/{name}"))
        .await
        .unwrap();
    let tz = |tz: &str| {
        let tz = tz.to_owned();
        Config::from_lookup(move |k| match k {
            "HUB_ACCOUNT" => Some("demo".into()),
            "HUB_TIMEZONE" => Some(tz.clone()),
            _ => None,
        })
        .unwrap()
    };
    // 22:30 UTC on 8 January: in Helsinki (UTC+2) it is already 00:30 on 9 January, the nightly mark at 00:05 has passed.
    let edge: chrono::DateTime<chrono::Utc> = "2030-01-08T22:30:00Z".parse().unwrap();
    let day = |hub: PgPool, at: chrono::DateTime<chrono::Utc>| async move {
        let (d, t): (chrono::NaiveDate, chrono::NaiveDateTime) = sqlx::query_as(concat!(
            "select ",
            local_date!("$1::timestamptz"),
            ", ",
            local_time!("$1::timestamptz"),
            "::timestamp"
        ))
        .bind(at)
        .fetch_one(&hub)
        .await
        .unwrap();
        (d, t)
    };

    // Without the instance row the query fails (HUBIN) instead of using the server time zone.
    let err = sqlx::query(plan::LOCAL_NOW)
        .execute(&hub)
        .await
        .unwrap_err();
    assert_eq!(
        err.as_database_error().and_then(|d| d.code()).as_deref(),
        Some("HUBIN"),
        "{err}"
    );

    migrations::seed_instance(&owner, &tz("UTC")).await.unwrap();
    let (utc_day, utc_now) = day(hub.clone(), edge).await;
    assert_eq!(
        utc_day,
        chrono::NaiveDate::from_ymd_opt(2030, 1, 8).unwrap()
    );
    assert!(!plan::nightly_due(utc_now, Some(utc_day)));

    migrations::seed_instance(&owner, &tz("Europe/Helsinki"))
        .await
        .unwrap();
    let (local_day, local_now) = day(hub.clone(), edge).await;
    assert_eq!(
        local_day,
        chrono::NaiveDate::from_ymd_opt(2030, 1, 9).unwrap()
    );
    assert_ne!(utc_day, local_day, "the day boundary differs by time zone");
    assert!(plan::nightly_due(local_now, Some(utc_day)));

    // With Europe/Helsinki everything matches an explicit literal: now() is one per transaction, moments around midnight and the
    // daylight saving transitions (31.03.2030 and 27.10.2030) give the same day and time.
    let mut t = hub.begin().await.unwrap();
    let (now,): (chrono::NaiveDateTime,) = sqlx::query_as(plan::LOCAL_NOW)
        .fetch_one(&mut *t)
        .await
        .unwrap();
    let (was,): (chrono::NaiveDateTime,) =
        sqlx::query_as("select (now() at time zone 'Europe/Helsinki')::timestamp")
            .fetch_one(&mut *t)
            .await
            .unwrap();
    t.rollback().await.unwrap();
    assert_eq!(now, was);
    for at in [
        "2030-01-08T21:59:59Z",
        "2030-01-08T22:00:00Z",
        "2030-03-31T00:59:59Z",
        "2030-03-31T01:00:00Z",
        "2030-03-31T21:00:00Z",
        "2030-10-26T21:00:00Z",
        "2030-10-27T00:59:59Z",
        "2030-10-27T01:00:00Z",
    ] {
        let at: chrono::DateTime<chrono::Utc> = at.parse().unwrap();
        let (d, t) = day(hub.clone(), at).await;
        let (was_d, was_t): (chrono::NaiveDate, chrono::NaiveDateTime) = sqlx::query_as(
            "select ($1::timestamptz at time zone 'Europe/Helsinki')::date, \
             ($1::timestamptz at time zone 'Europe/Helsinki')::timestamp",
        )
        .bind(at)
        .fetch_one(&hub)
        .await
        .unwrap();
        assert_eq!((d, t), (was_d, was_t), "{at}");
    }

    // Real plan and queue queries. done_on: tz-log is closed by the journal at the day boundary (updated_at today,
    // so that a rollback of the journal branch would be visible), tz-upd without a journal row is closed by updated_at at the same boundary.
    // READY: start_not_before of tz-ready equals today in UTC+14; in UTC-12 today is always earlier, the ticket is not ready.
    let mut t = tx::begin(&owner, &tx::Actor::seed("seed:test"))
        .await
        .unwrap();
    sqlx::query(
        "insert into tickets(project, code, summary, status, updated_at) values \
         ('apps', 'tz-log', 'tz-log', 'done', now()), ('apps', 'tz-upd', 'tz-upd', 'done', $1), \
         ('apps', 'tz-ready', 'tz-ready', 'open', now())",
    )
    .bind(edge)
    .execute(&mut *t)
    .await
    .unwrap();
    sqlx::query(
        "insert into ticket_change(ticket_seq, field, old, new, actor, actor_kind, at) \
         select seq, 'status', '\"open\"', '\"done\"', 'seed:test', 'seed', $1 from tickets where code = 'tz-log'",
    )
    .bind(edge)
    .execute(&mut *t)
    .await
    .unwrap();
    sqlx::query(
        "insert into plan.ticket_estimate(ticket_seq, effort_sp, start_not_before) \
         select seq, 1, (now() at time zone 'Etc/GMT-14')::date from tickets where code = 'tz-ready'",
    )
    .execute(&mut *t)
    .await
    .unwrap();
    t.commit().await.unwrap();
    let done_on = |hub: PgPool| async move {
        let mut out = Vec::new();
        for code in ["tz-log", "tz-upd"] {
            let rows: Vec<plan::TaskRow> = sqlx::query_as(plan::TASKS_SQL)
                .bind(
                    sqlx::query_scalar::<_, i64>("select seq from tickets where code = $1")
                        .bind(code)
                        .fetch_one(&hub)
                        .await
                        .unwrap(),
                )
                .fetch_all(&hub)
                .await
                .unwrap();
            assert_eq!(rows.len(), 1, "{code}");
            out.push(rows[0].done_on);
        }
        out
    };
    let ready = |hub: PgPool| async move {
        sqlx::query_scalar::<_, i64>(sqlx::AssertSqlSafe(format!(
            "select count(*) from tickets where code = 'tz-ready'{}",
            query::READY
        )))
        .fetch_one(&hub)
        .await
        .unwrap()
    };
    let d24 = chrono::NaiveDate::from_ymd_opt(2030, 1, 8);
    let d25 = chrono::NaiveDate::from_ymd_opt(2030, 1, 9);
    assert_eq!(
        done_on(hub.clone()).await,
        vec![d25, d25],
        "Europe/Helsinki"
    );
    migrations::seed_instance(&owner, &tz("UTC")).await.unwrap();
    assert_eq!(done_on(hub.clone()).await, vec![d24, d24], "UTC");
    migrations::seed_instance(&owner, &tz("Etc/GMT-14"))
        .await
        .unwrap();
    assert_eq!(
        ready(hub.clone()).await,
        1,
        "UTC+14: start_not_before is today"
    );
    migrations::seed_instance(&owner, &tz("Etc/GMT+12"))
        .await
        .unwrap();
    assert_eq!(
        ready(hub.clone()).await,
        0,
        "UTC-12: start_not_before is later"
    );

    hub.close().await;
    owner.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!("drop database {name}")))
        .execute(&admin)
        .await
        .unwrap();
}

/// Schema check at service startup: as role hub it passes on a database with the migrations applied and
/// refuses if the image has a migration missing from the database, or an applied one changed its checksum.
#[tokio::test]
#[ignore = "needs HUB_TEST_DB_URI: sh tools/test-graph-pg.sh"]
async fn service_verifies_the_schema_and_refuses_a_lagging_one() {
    let (admin, schema_owner, name) = latest_database("schema_verify").await;
    let options = (*schema_owner.connect_options()).clone();
    schema_owner.close().await;
    if migrations::uses_baseline() {
        // Even a test connection marked as historical cannot enable the old router on the current schema.
        let tagged = runtime_pool(options.clone().application_name(HISTORICAL_APPLICATION)).await;
        let historical = legacy_app(tagged.clone(), callers::Callers::default());
        let (status, _) = call(&historical, "GET", "/api/tickets", "human", Value::Null).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        tagged.close().await;
    }
    let db = runtime_pool(options).await;
    migrations::verify(&db, &migrations::migrator().unwrap())
        .await
        .unwrap();

    let dir = std::env::temp_dir().join(format!("hub-migration-verify-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    for x in migrations::migrator().unwrap().iter() {
        let name = format!("{:04}_{}.sql", x.version, x.description.replace(' ', "_"));
        std::fs::write(dir.join(name), x.sql.as_str()).unwrap();
    }
    std::fs::write(dir.join("99990001_next.sql"), "create table next (x int);").unwrap();
    let ahead = sqlx::migrate::Migrator::new(dir.as_path()).await.unwrap();
    let err = format!("{:#}", migrations::verify(&db, &ahead).await.unwrap_err());
    assert!(err.contains("missing [99990001]"), "{err}");

    std::fs::remove_file(dir.join("99990001_next.sql")).unwrap();
    // The lowest version: 0001 of the chain, 1000 of the baseline build.
    let low = migrations::migrator()
        .unwrap()
        .iter()
        .map(|x| x.version)
        .min()
        .unwrap();
    let first = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| {
            p.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with(&format!("{low:04}_"))
        })
        .unwrap();
    let mut sql = std::fs::read_to_string(&first).unwrap();
    sql.push_str("\n-- edited\n");
    std::fs::write(&first, sql).unwrap();
    let edited = sqlx::migrate::Migrator::new(dir.as_path()).await.unwrap();
    let err = format!("{:#}", migrations::verify(&db, &edited).await.unwrap_err());
    assert!(err.contains(&format!("checksum changed [{low}]")), "{err}");
    std::fs::remove_dir_all(&dir).unwrap();
    db.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!("drop database {name}")))
        .execute(&admin)
        .await
        .unwrap();
}

/// `sql` as role `role` on one owner connection: `Ok(rows)` or `Err(SQLSTATE)`.
async fn as_role(c: &mut sqlx::PgConnection, role: &str, sql: &str) -> Result<u64, String> {
    sqlx::query(sqlx::AssertSqlSafe(format!("set role {role}")))
        .execute(&mut *c)
        .await
        .unwrap();
    let r = sqlx::query(sqlx::AssertSqlSafe(sql)).execute(&mut *c).await;
    sqlx::query("reset role").execute(&mut *c).await.unwrap();
    r.map(|r| r.rows_affected()).map_err(|e| {
        e.as_database_error()
            .and_then(|d| d.code())
            .map_or_else(|| e.to_string(), |c| c.into_owned())
    })
}

/// Role boundaries: hub_web neither writes nor reads hub tables, hub does not see the auth schema and does not change the schema;
/// privileges on objects of future migrations arrive by themselves (ALTER DEFAULT PRIVILEGES of the migration role).
#[tokio::test]
#[ignore = "needs HUB_TEST_DB_URI: sh tools/test-graph-pg.sh"]
async fn roles_keep_hub_and_hub_web_apart() {
    let (admin, owner, name) = latest_database("role_privileges").await;
    let mut c = owner.acquire().await.unwrap();
    let denied = Err("42501".to_owned());
    let id = format!("t15k{}", std::process::id());

    for sql in [
        "insert into public.tickets(project, code, summary) values ('widgets', 'x15k', 'x')"
            .to_owned(),
        "select count(*) from public.tickets".to_owned(),
        "update public.tickets set summary = summary".to_owned(),
        "delete from public.tickets".to_owned(),
        "select count(*) from graph.node".to_owned(),
        "select count(*) from plan.dirty".to_owned(),
        "select count(*) from mailbox.keys".to_owned(),
        "select mailbox.exchange('k', 'alice', 'a', null, now(), false)".to_owned(),
    ] {
        assert_eq!(
            as_role(&mut c, "hub_web", &sql).await,
            denied,
            "hub_web: {sql}"
        );
    }
    // hub_web may do everything Better Auth does with its own tables: insert, read, update, delete.
    for sql in [
        format!(
            r#"insert into auth."user"(id, name, email, "emailVerified") values ('{id}', 'n', '{id}@test', true)"#
        ),
        format!(
            r#"insert into auth.session(id, "expiresAt", token, "updatedAt", "userId")
               values ('{id}', now() + interval '1 day', '{id}', now(), '{id}')"#
        ),
        format!(r#"update auth.session set "updatedAt" = now() where id = '{id}'"#),
        format!(
            r#"insert into auth.jwks(id, "publicKey", "privateKey", "createdAt") values ('{id}', 'p', 'k', now())"#
        ),
    ] {
        assert_eq!(
            as_role(&mut c, "hub_web", &sql).await,
            Ok(1),
            "hub_web: {sql}"
        );
    }

    for sql in [
        "select count(*) from auth.session",
        "select count(*) from auth.jwks",
        r#"select count(*) from auth."user""#,
        r#"insert into auth.verification(id, identifier, value, "expiresAt") values ('v', 'i', 'v', now())"#,
        "create table public.hub_ddl (x int)",
        "drop table public.tickets",
        "alter table public.tickets add column x int",
        "truncate public.ticket_change",
        "delete from public._sqlx_migrations",
    ] {
        assert_eq!(as_role(&mut c, "hub", sql).await, denied, "hub: {sql}");
    }
    assert_eq!(
        as_role(
            &mut c,
            "hub",
            "select 1 from public._sqlx_migrations limit 1"
        )
        .await,
        Ok(1)
    );

    // Objects of the next migration (created by the owner): privileges arrive without new GRANTs.
    for sql in [
        format!("create table auth.{id} (x int)"),
        format!("create table public.{id} (x serial)"),
    ] {
        sqlx::query(sqlx::AssertSqlSafe(sql.as_str()))
            .execute(&mut *c)
            .await
            .unwrap();
    }
    assert_eq!(
        as_role(
            &mut c,
            "hub_web",
            &format!("insert into auth.{id} values (1)")
        )
        .await,
        Ok(1)
    );
    assert_eq!(
        as_role(&mut c, "hub", &format!("insert into auth.{id} values (1)")).await,
        denied
    );
    assert_eq!(
        as_role(
            &mut c,
            "hub",
            &format!("insert into public.{id} default values")
        )
        .await,
        Ok(1)
    );
    assert_eq!(
        as_role(
            &mut c,
            "hub_web",
            &format!("select count(*) from public.{id}")
        )
        .await,
        denied
    );

    for sql in [
        format!("drop table auth.{id}"),
        format!("drop table public.{id}"),
        format!(r#"delete from auth.jwks where id = '{id}'"#),
        format!(r#"delete from auth."user" where id = '{id}'"#),
    ] {
        sqlx::query(sqlx::AssertSqlSafe(sql.as_str()))
            .execute(&mut *c)
            .await
            .unwrap();
    }
    let (n,): (i64,) = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "select count(*) from auth.session where id = '{id}'"
    )))
    .fetch_one(&mut *c)
    .await
    .unwrap();
    assert_eq!(n, 0, "session goes with its user (on delete cascade)");
    drop(c);
    owner.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!("drop database {name}")))
        .execute(&admin)
        .await
        .unwrap();
}

const DIRECTORY_FIXTURE_WEB: &str = "synthetic-directory-fixture-web-secret";
const DIRECTORY_TENANT: &str = "aa000000-0000-4000-8000-000000000001";

fn directory_app(db: &PgPool) -> Router {
    let callers = callers::CallerSet::new([("hub-web", DIRECTORY_FIXTURE_WEB)]).unwrap();
    legacy_app(db.clone(), callers::Callers::from_set(callers))
}

async fn attest_directory_handle(handle: &str, object_id: &str) {
    let owner = owner().await;
    sqlx::query(
        "insert into graph.person_directory_identity (handle,tenant_id,object_id,registered_by,registered_kind)
         values ($1,$2::text::uuid,$3::text::uuid,'user:synthetic-directory-admin','human')",
    )
    .bind(handle)
    .bind(DIRECTORY_TENANT)
    .bind(object_id)
    .execute(&owner)
    .await
    .unwrap();
    owner.close().await;
}

/// A request from a human or an agent with the account `user:<user>` and, optionally, a fresh sign-in.
async fn as_user(
    app: &Router,
    method: &str,
    uri: &str,
    kind: &str,
    user: &str,
    fresh: bool,
    body: Value,
) -> (StatusCode, Value) {
    as_user_with_directory(app, method, uri, kind, user, fresh, body, None).await
}

#[expect(
    clippy::too_many_arguments,
    reason = "HTTP fixtures vary authentication independently"
)]
async fn as_user_with_directory(
    app: &Router,
    method: &str,
    uri: &str,
    kind: &str,
    user: &str,
    fresh: bool,
    body: Value,
    object_id: Option<&str>,
) -> (StatusCode, Value) {
    let mut req = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .header(callers::CALLER_HEADER, "hub-web")
        .header("authorization", format!("Bearer {DIRECTORY_FIXTURE_WEB}"))
        .header(tx::ACTOR_KIND_HEADER, kind)
        .header(tx::ACTOR_HEADER, format!("user:{user}"));
    if fresh {
        req = req.header(tx::FRESH_HEADER, "1");
    }
    if let Some(object_id) = object_id {
        req = req
            .header("x-hub-entra-tenant-id", DIRECTORY_TENANT)
            .header("x-hub-entra-object-id", object_id);
    }
    let res = app
        .clone()
        .oneshot(req.body(Body::from(body.to_string())).unwrap())
        .await
        .unwrap();
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), 1 << 20)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

/// Mailbox MCP exchange from an account (like hub-web for the mailbox tool).
async fn mcp_exchange(app: &Router, user: &str, agent: &str) -> (StatusCode, Value) {
    as_user(
        app,
        "POST",
        "/api/mailbox/exchange-user",
        "agent",
        user,
        false,
        json!({"user_id": user, "agent": agent, "msg": "hi"}),
    )
    .await
}

async fn bind(
    app: &Router,
    user: &str,
    kind: &str,
    fresh: bool,
    handle: &str,
    object_id: Option<&str>,
) -> (StatusCode, Value) {
    as_user_with_directory(
        app,
        "POST",
        "/api/people/logins",
        kind,
        user,
        fresh,
        json!({ "handle": handle }),
        object_id,
    )
    .await
}

fn error_of(r: &(StatusCode, Value)) -> (StatusCode, String) {
    (r.0, r.1["error"].as_str().unwrap_or("").to_owned())
}

/// Binding a sign-in to a person (only a human with a fresh sign-in, one live per account and per person),
/// the MCP key owner per binding in transitional mode (three cases) and mailbox key approval only by the owner.
#[tokio::test]
#[ignore = "needs HUB_TEST_DB_URI: sh tools/test-graph-pg.sh"]
async fn logins_own_mailbox_keys() {
    let db = db().await;
    let directory = directory_app(&db);
    let app = legacy_app(db.clone(), callers::Callers::default());
    // A new installation expects no legacy mailbox import, so the mailbox is open without one.
    let expected: Option<String> =
        sqlx::query_scalar("select mailbox_legacy_import from public.instance where id")
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(expected, None);
    let pid = std::process::id();
    let (a, b) = (format!("la{pid}"), format!("lb{pid}"));
    let (ua, ub, uc) = (format!("ua{pid}"), format!("ub{pid}"), format!("uc{pid}"));
    new_person(&app, &a).await;
    new_person(&app, &b).await;
    let object_a = "ab000000-0000-4000-8000-000000000001";
    let object_b = "ab000000-0000-4000-8000-000000000002";
    attest_directory_handle(&a, object_a).await;
    attest_directory_handle(&b, object_b).await;
    let forbidden = |e: &str| (StatusCode::FORBIDDEN, e.to_owned());

    let owner = owner().await;
    sqlx::query("insert into graph.ontology_admin(principal) values ($1)")
        .bind(format!("user:{uc}"))
        .execute(&owner)
        .await
        .unwrap();
    let object_c = "ab000000-0000-4000-8000-000000000007";
    let record_path = crate::graph_records::NODES_PATH;
    let person_registration = json!({
        "label":"person", "name":"Synthetic directory person",
        "directory_identity":{"tenant_id":DIRECTORY_TENANT,"object_id":object_c}
    });
    let unprivileged = as_user(
        &directory,
        "POST",
        record_path,
        "human",
        &ua,
        true,
        person_registration.clone(),
    )
    .await;
    assert_eq!(unprivileged.0, StatusCode::FORBIDDEN);
    let registered = with_meta(
        &directory,
        "POST",
        record_path,
        Some("agent"),
        &uc,
        r#"{"client":"directory-fixture","claim":{"why":"verify directory registration audit"}}"#,
        person_registration.clone(),
    )
    .await;
    assert_eq!(registered.0, StatusCode::CREATED, "{:?}", registered.1);
    let mut same_identity = person_registration.clone();
    same_identity["directory_identity"]["object_id"] = json!(object_c.to_ascii_uppercase());
    let replay = as_user(
        &directory,
        "POST",
        record_path,
        "agent",
        &uc,
        false,
        same_identity,
    )
    .await;
    assert_eq!(replay, (StatusCode::OK, registered.1.clone()));
    let mut conflict = person_registration;
    conflict["name"] = json!("Different profile");
    let reply = as_user(
        &directory,
        "POST",
        record_path,
        "agent",
        &uc,
        false,
        conflict,
    )
    .await;
    assert_eq!(reply.0, StatusCode::CONFLICT);
    let audit: (String, String, String, String, Option<i64>, Option<String>) = sqlx::query_as(
        "select i.handle,i.registered_by,i.registered_kind,i.meta#>>'{claim,why}',l.id,g.person
         from graph.person_directory_identity i
         left join graph.person_login l using (account,handle)
         left join graph.meeting_knowledge_grant g on (g.account,g.person) = (i.account,i.handle)
         where i.object_id = $1::text::uuid",
    )
    .bind(object_c)
    .fetch_one(&owner)
    .await
    .unwrap();
    let (directory_handle, registrar, kind, why, login, grant) = audit;
    assert_eq!(registrar, format!("user:{uc}"));
    assert_eq!(kind, "agent");
    assert_eq!(why, "verify directory registration audit");
    assert!(login.is_none() && grant.is_none());
    assert!(directory_handle.starts_with("entra") && directory_handle.len() == 37);
    owner.close().await;
    let r = bind(
        &directory,
        &uc,
        "human",
        true,
        &directory_handle,
        Some(object_a),
    )
    .await;
    assert_eq!(error_of(&r), forbidden("not_your_login"));

    // Before bindings the account works as before: owner from the prefix.
    assert_eq!(
        mcp_exchange(&app, &ua, &format!("{b}-x")).await.0,
        StatusCode::OK
    );

    // Binding: only a human, only with a fresh sign-in.
    let r = bind(&directory, &ua, "human", false, &a, Some(object_a)).await;
    assert_eq!(error_of(&r), forbidden("fresh_session_required"));
    let r = bind(&directory, &ua, "agent", true, &a, Some(object_a)).await;
    assert_eq!(error_of(&r), forbidden("requires_human"));
    let r = bind(&directory, &ua, "human", true, &a, None).await;
    assert_eq!(error_of(&r), forbidden("directory_identity_required"));
    let r = bind(&directory, &ua, "human", true, &a, Some(object_b)).await;
    assert_eq!(error_of(&r), forbidden("not_your_login"));
    let r = bind(&directory, &ua, "human", true, "nobody", Some(object_a)).await;
    assert_eq!(
        error_of(&r),
        (StatusCode::NOT_FOUND, "unknown_person".into())
    );
    let r = bind(&directory, &ua, "human", true, &a, Some(object_a)).await;
    assert_eq!(r.0, StatusCode::CREATED, "{}", r.1);
    assert_eq!(r.1["user_id"], json!(ua));
    assert_eq!(r.1["handle"], json!(a));
    let r = bind(&directory, &ua, "human", true, &b, Some(object_b)).await;
    assert_eq!(error_of(&r), (StatusCode::CONFLICT, "already_bound".into()));
    let r = bind(&directory, &ub, "human", true, &a, Some(object_a)).await;
    assert_eq!(error_of(&r), (StatusCode::CONFLICT, "handle_taken".into()));
    // The binding took over the account's MCP key created with another prefix.
    let (owner,): (String,) = sqlx::query_as("select owner from mailbox.keys where id = $1")
        .bind(format!("user:{ua}"))
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(owner, a);

    // An account with a binding: the prefix must be its handle.
    let r = mcp_exchange(&app, &ua, &format!("{b}-x")).await;
    assert_eq!(error_of(&r), forbidden("agent_owner_mismatch"));
    assert_eq!(r.1["login"], json!(a));
    assert_eq!(
        mcp_exchange(&app, &ua, &format!("{a}-x")).await.0,
        StatusCode::OK
    );
    // An account without a binding, the prefix is bound to another account.
    let r = mcp_exchange(&app, &uc, &format!("{a}-y")).await;
    assert_eq!(error_of(&r), forbidden("agent_owner_mismatch"));
    // An account without a binding, the prefix is free: as before.
    assert_eq!(
        mcp_exchange(&app, &uc, &format!("{b}-y")).await.0,
        StatusCode::OK
    );

    let logins_of = |u: &str| format!("/api/people/logins?user_id={u}");
    let (s, logins) = as_user(
        &app,
        "GET",
        &logins_of(&ua),
        "human",
        &ua,
        false,
        Value::Null,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(logins.as_array().unwrap().len(), 1);
    assert_eq!(logins[0]["handle"], json!(a));

    // Owner b's curl key: only b approves it, by binding with a fresh sign-in.
    let curl_key = |agent: String, key: String| {
        let app = app.clone();
        async move {
            let res = app
                .oneshot(
                    Request::post("/api/mailbox/exchange")
                        .header("content-type", "application/json")
                        .body(Body::from(
                            json!({"agent": agent, "key": key, "msg": "hi"}).to_string(),
                        ))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::OK);
            crate::mailbox::key_id(&key).unwrap()
        }
    };
    let key = format!("k{pid}{}", "x".repeat(32));
    let id = curl_key(format!("{b}-c"), key).await;
    let path = format!("/api/mailbox/keys/{id}");
    let approve = json!({"status": "approved"});
    let r = as_user(&app, "PATCH", &path, "human", &ua, true, approve.clone()).await;
    assert_eq!(error_of(&r), forbidden("not_key_owner"));
    let r = as_user(&app, "PATCH", &path, "human", &ub, true, approve.clone()).await;
    assert_eq!(error_of(&r), forbidden("no_login"));
    assert_eq!(
        bind(&directory, &ub, "human", true, &b, Some(object_b))
            .await
            .0,
        StatusCode::CREATED
    );
    let r = as_user(&app, "PATCH", &path, "human", &ub, false, approve.clone()).await;
    assert_eq!(error_of(&r), forbidden("fresh_session_required"));
    let r = as_user(&app, "PATCH", &path, "agent", &ub, true, approve.clone()).await;
    assert_eq!(error_of(&r), forbidden("requires_human"));
    let r = as_user(&app, "PATCH", &path, "human", &ub, true, approve.clone()).await;
    assert_eq!(r.0, StatusCode::OK, "{}", r.1);
    assert_eq!(r.1["status"], json!("approved"));
    let r = as_user(
        &app,
        "PATCH",
        "/api/mailbox/keys/sha256:00",
        "human",
        &ub,
        true,
        approve,
    )
    .await;
    assert_eq!(error_of(&r), (StatusCode::NOT_FOUND, "no_such_key".into()));
    let (actor,): (String,) = sqlx::query_as(
        "select actor from mailbox.key_review where key_id = $1 order by id desc limit 1",
    )
    .bind(&id)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(actor, format!("user:{ub}"));

    // A pending key of an owner without a binding (outside the graph): it cannot be approved, any bound human with a fresh
    // sign-in may revoke it, with a journal record. Otherwise junk would occupy the shared pending limit forever.
    let stray = curl_key(format!("z{pid}-c"), format!("s{pid}{}", "y".repeat(32))).await;
    let stray_path = format!("/api/mailbox/keys/{stray}");
    let revoke = json!({"status": "revoked"});
    let r = as_user(
        &app,
        "PATCH",
        &stray_path,
        "human",
        &ua,
        true,
        json!({"status": "approved"}),
    )
    .await;
    assert_eq!(error_of(&r), forbidden("not_key_owner"));
    let r = as_user(
        &app,
        "PATCH",
        &stray_path,
        "human",
        &ua,
        false,
        revoke.clone(),
    )
    .await;
    assert_eq!(error_of(&r), forbidden("fresh_session_required"));
    let r = as_user(
        &app,
        "PATCH",
        &stray_path,
        "human",
        &uc,
        true,
        revoke.clone(),
    )
    .await;
    assert_eq!(error_of(&r), forbidden("no_login"));
    let r = as_user(
        &app,
        "PATCH",
        &stray_path,
        "human",
        &ua,
        true,
        revoke.clone(),
    )
    .await;
    assert_eq!(r.0, StatusCode::OK, "{}", r.1);
    assert_eq!(r.1["status"], json!("revoked"));
    assert_eq!(r.1["owner_bound"], json!(false));
    let (actor,): (String,) = sqlx::query_as(
        "select actor from mailbox.key_review where key_id = $1 order by id desc limit 1",
    )
    .bind(&stray)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(actor, format!("user:{ua}"));
    // A revoked key is no longer pending: a non-owner cannot restore it.
    let r = as_user(
        &app,
        "PATCH",
        &stray_path,
        "human",
        &ua,
        true,
        revoke.clone(),
    )
    .await;
    assert_eq!(error_of(&r), forbidden("not_key_owner"));
    // Another person does not revoke a pending key of the bound owner b.
    let own = curl_key(format!("{b}-d"), format!("o{pid}{}", "z".repeat(32))).await;
    let own_path = format!("/api/mailbox/keys/{own}");
    let r = as_user(&app, "PATCH", &own_path, "human", &ua, true, revoke).await;
    assert_eq!(error_of(&r), forbidden("not_key_owner"));
    let (_, keys) = as_user(
        &app,
        "GET",
        "/api/mailbox/keys",
        "human",
        &ua,
        false,
        Value::Null,
    )
    .await;
    let bound_of = |id: &str| {
        keys.as_array()
            .unwrap()
            .iter()
            .find(|k| k["id"] == json!(id))
            .map(|k| k["owner_bound"].clone())
    };
    assert_eq!(bound_of(&own), Some(json!(true)));
    assert_eq!(bound_of(&stray), Some(json!(false)));

    // Only the owner of the binding can retire it, after a fresh sign-in.
    let retire = format!("/api/people/logins/{a}/retire");
    let r = as_user(
        &directory,
        "POST",
        &retire,
        "human",
        &ua,
        false,
        Value::Null,
    )
    .await;
    assert_eq!(error_of(&r), forbidden("fresh_session_required"));
    let r = as_user(&directory, "POST", &retire, "human", &ub, true, Value::Null).await;
    assert_eq!(error_of(&r), forbidden("not_your_login"));
    let r = as_user(&directory, "POST", &retire, "human", &uc, true, Value::Null).await;
    assert_eq!(error_of(&r), forbidden("not_your_login"));
    let r = as_user(&directory, "POST", &retire, "human", &ua, true, Value::Null).await;
    assert_eq!(r.0, StatusCode::OK, "{}", r.1);
    assert_eq!(r.1["retired_by"], json!(format!("user:{ua}")));
    let r = as_user(&directory, "POST", &retire, "human", &ua, true, Value::Null).await;
    assert_eq!(error_of(&r), (StatusCode::NOT_FOUND, "no_login".into()));
    let (_, logins) = as_user(
        &app,
        "GET",
        &logins_of(&ua),
        "human",
        &ua,
        false,
        Value::Null,
    )
    .await;
    assert_eq!(logins, json!([]));
}

/// A write with an `x-hub-actor-meta` header, as the account `user:<user>` of `kind` when given.
async fn with_meta(
    app: &Router,
    method: &str,
    uri: &str,
    kind: Option<&str>,
    user: &str,
    meta: &str,
    body: Value,
) -> (StatusCode, Value) {
    let mut req = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .header(callers::CALLER_HEADER, "hub-web")
        .header("authorization", format!("Bearer {DIRECTORY_FIXTURE_WEB}"))
        .header(tx::ACTOR_META_HEADER, meta);
    if let Some(kind) = kind {
        req = req
            .header(tx::ACTOR_KIND_HEADER, kind)
            .header(tx::ACTOR_HEADER, format!("user:{user}"));
    }
    let res = app
        .clone()
        .oneshot(req.body(Body::from(body.to_string())).unwrap())
        .await
        .unwrap();
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), 1 << 20)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

/// The meta column comes with 1001_actor_meta.sql, a baseline migration: a database of the chain has none.
fn has_meta() -> bool {
    migrations::Source::from_env().unwrap() == migrations::Source::Baseline
}

/// The meta of the journal rows of a ticket, oldest first.
async fn journal_meta(db: &PgPool, code: &str) -> Vec<(String, Option<String>)> {
    sqlx::query_as(
        "select c.field, c.meta::text from ticket_change c join tickets t on t.seq = c.ticket_seq \
         where t.code = $1 order by c.id",
    )
    .bind(code)
    .fetch_all(db)
    .await
    .unwrap()
}

/// Write provenance (tx.rs, 1001_actor_meta.sql): the meta of hub-web lands in the journal and the estimate version
/// with the owner the hub looks up; a claimed owner is dropped; the history route returns the rows newest first.
#[tokio::test]
#[ignore = "needs HUB_TEST_DB_URI: sh tools/test-graph-pg.sh"]
async fn actor_meta_lands_in_the_journal_with_the_owner() {
    if !has_meta() {
        return;
    }
    let db = db().await;
    let directory = directory_app(&db);
    let app = legacy_app(db.clone(), callers::Callers::default());
    let pid = std::process::id();
    let (h, u) = (format!("pm{pid}"), format!("um{pid}"));
    new_person(&app, &h).await;
    let object = "ab000000-0000-4000-8000-000000000003";
    attest_directory_handle(&h, object).await;
    let r = bind(&directory, &u, "human", true, &h, Some(object)).await;
    assert_eq!(r.0, StatusCode::CREATED, "{}", r.1);

    let meta =
        r#"{"client":"c1","claim":{"why":"split the work","model":"m"},"owner":"someone-else"}"#;
    let (status, t) = with_meta(
        &app,
        "POST",
        "/api/tickets",
        Some("agent"),
        &u,
        meta,
        json!({"project": "widgets", "summary": "pg meta"}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{t}");
    let code = t["code"].as_str().unwrap().to_owned();
    let want =
        json!({"client": "c1", "claim": {"why": "split the work", "model": "m"}, "owner": h});
    let rows = journal_meta(&db, &code).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].0, "created");
    let got: Value = serde_json::from_str(rows[0].1.as_deref().unwrap()).unwrap();
    assert_eq!(got, want);

    let (status, e) = with_meta(
        &app,
        "PUT",
        &format!("/api/tickets/{code}/estimate"),
        Some("agent"),
        &u,
        r#"{"client":"c1","claim":{"why":"sized"}}"#,
        json!({"effort_sp": 3}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{e}");
    // A human form without meta still gets the owner; a write without an actor header gets no meta.
    let (status, _) = as_user(
        &app,
        "PATCH",
        &format!("/api/tickets/{code}"),
        "human",
        &u,
        false,
        json!({"status": "doing"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, history) = call(
        &app,
        "GET",
        &format!("/api/tickets/{code}/history"),
        "human",
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{history}");
    let fields: Vec<&str> = history
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["field"].as_str().unwrap())
        .collect();
    assert_eq!(fields, vec!["status", "estimate", "created"]);
    let h0 = &history[0];
    assert_eq!(
        (
            &h0["old"],
            &h0["new"],
            &h0["actor"],
            &h0["actor_kind"],
            &h0["meta"]
        ),
        (
            &json!("open"),
            &json!("doing"),
            &json!(format!("user:{u}")),
            &json!("human"),
            &json!({"owner": h})
        )
    );
    assert_eq!(history[1]["new"]["effort_sp"], json!(3));
    assert_eq!(
        history[1]["meta"],
        json!({"client": "c1", "claim": {"why": "sized"}, "owner": h})
    );
    assert_eq!(history[2]["meta"], want);
    assert!(history[2]["at"].is_string());

    let (status, _) = call(
        &app,
        "GET",
        "/api/tickets/zzzzzzzz/history",
        "human",
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

/// An agent whose sign-in is bound to no person still writes, flagged `owner_unbound` (observation before enforcement);
/// a bad meta header is 400 before the database.
#[tokio::test]
#[ignore = "needs HUB_TEST_DB_URI: sh tools/test-graph-pg.sh"]
async fn unbound_agent_is_flagged_owner_unbound() {
    if !has_meta() {
        return;
    }
    let db = db().await;
    let app = legacy_app(db.clone(), callers::Callers::default());
    let u = format!("un{}", std::process::id());
    let (status, t) = with_meta(
        &app,
        "POST",
        "/api/tickets",
        Some("agent"),
        &u,
        r#"{"client":"c2","owner_unbound":false}"#,
        json!({"project": "widgets", "summary": "pg unbound"}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{t}");
    let rows = journal_meta(&db, t["code"].as_str().unwrap()).await;
    let got: Value = serde_json::from_str(rows[0].1.as_deref().unwrap()).unwrap();
    assert_eq!(
        got,
        json!({"client": "c2", "owner": null, "owner_unbound": true})
    );
    for bad in [
        "[1]",
        "not json",
        &format!(r#"{{"why":"{}"}}"#, "x".repeat(4100)),
    ] {
        let (status, _) = with_meta(
            &app,
            "POST",
            "/api/tickets",
            Some("agent"),
            &u,
            bad,
            json!({"project": "widgets", "summary": "pg bad meta"}),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}");
    }
}

/// Only the caller that may claim a human or an agent may send meta: from any other caller it is 403.
#[tokio::test]
#[ignore = "needs HUB_TEST_DB_URI: sh tools/test-graph-pg.sh"]
async fn actor_meta_from_an_untrusted_caller_is_403() {
    let db = db().await;
    let secret = "i".repeat(40);
    let app = legacy_app(
        db.clone(),
        callers::Callers::from_set(
            callers::CallerSet::new([("hub-ingest", &secret), ("hub-web", &"w".repeat(40))])
                .unwrap(),
        ),
    );
    for kind in [None, Some("agent")] {
        let mut req = Request::post("/api/tickets")
            .header("content-type", "application/json")
            .header(crate::callers::CALLER_HEADER, "hub-ingest")
            .header("authorization", format!("Bearer {secret}"))
            .header(tx::ACTOR_META_HEADER, r#"{"client":"c3"}"#);
        if let Some(kind) = kind {
            req = req
                .header(tx::ACTOR_KIND_HEADER, kind)
                .header(tx::ACTOR_HEADER, "user:x");
        }
        let body = json!({"project": "widgets", "summary": "pg untrusted meta"});
        let res = app
            .clone()
            .oneshot(req.body(Body::from(body.to_string())).unwrap())
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::FORBIDDEN, "{kind:?}");
    }
}

/// Tests that replay the migration chain itself (pg_tests_chain.rs, cfg `chain_tests` from build.rs): they exist only where the
/// chain and its history do.
#[cfg(chain_tests)]
// rustfmt resolves a module file whatever the cfg; without the skip `cargo fmt` fails in a tree without the file.
// tools/check.sh (part rust-lint) checks the file with rustfmt directly where it exists.
#[rustfmt::skip]
#[path = "pg_tests_chain.rs"]
mod chain;

/// `hub migrate --adopt` (steps 2.12c and 2.15, src/adopt.rs, docs/migrations.md): the baseline migrator explicitly, whatever
/// HUB_MIGRATIONS says. Each test has its own database built by the chain (or empty), so they exist where the chain does
/// (cfg `chain` from build.rs).
#[cfg(chain)]
mod adopt_tests {
    use sqlx::{PgPool, postgres::PgPoolOptions};

    use super::IGNORE;
    use crate::{
        adopt::{self, Outcome},
        migrations,
    };

    struct Scratch {
        admin: PgPool,
        name: String,
        db: PgPool,
    }

    impl Scratch {
        async fn new(tag: &str) -> Self {
            let uri = std::env::var("HUB_TEST_DB_URI").expect(IGNORE);
            let admin = PgPoolOptions::new()
                .max_connections(1)
                .connect(&uri)
                .await
                .unwrap();
            let name = format!("hub_adopt_{tag}_{}", std::process::id());
            sqlx::query(&format!("drop database if exists {name}"))
                .execute(&admin)
                .await
                .unwrap();
            sqlx::query(&format!("create database {name}"))
                .execute(&admin)
                .await
                .unwrap();
            let (base, _) = uri.rsplit_once('/').unwrap();
            let db = PgPoolOptions::new()
                .max_connections(2)
                .connect(&format!("{base}/{name}"))
                .await
                .unwrap();
            Self { admin, name, db }
        }

        /// A database built by the migration chain, like production before the baseline.
        async fn chain(tag: &str) -> Self {
            let s = Self::new(tag).await;
            migrations::chain().run(&s.db).await.unwrap();
            s
        }

        async fn adopt(&self, journal: &adopt::Journal) -> anyhow::Result<Outcome> {
            let mut c = self.db.acquire().await.unwrap();
            adopt::adopt(&mut c, journal).await
        }

        async fn catalog_diff(&self) -> Vec<String> {
            let mut c = self.db.acquire().await.unwrap();
            adopt::catalog_diff(&mut c).await.unwrap()
        }

        async fn exec(&self, sql: &str) {
            sqlx::query(sql).execute(&self.db).await.unwrap();
        }

        /// The journal as (version, description, success, checksum, installed_on).
        async fn journal(&self) -> Vec<(i64, String, bool, Vec<u8>, String)> {
            sqlx::query_as(
                "select version, description, success, checksum, installed_on::text \
                 from public._sqlx_migrations order by version",
            )
            .fetch_all(&self.db)
            .await
            .unwrap()
        }

        /// Adopt refuses with `want` in the error, and the journal stays without version 1000.
        async fn refused(&self, journal: &adopt::Journal, want: &str) {
            let err = format!("{:#}", self.adopt(journal).await.unwrap_err());
            assert!(err.contains(want), "{err}");
            assert!(
                self.journal().await.iter().all(|r| r.0 != 1000),
                "refused adopt wrote version 1000"
            );
        }

        async fn drop(self) {
            self.db.close().await;
            sqlx::query(&format!("drop database {}", self.name))
                .execute(&self.admin)
                .await
                .unwrap();
        }
    }

    /// HUB_ADOPT_CHECKSUMS of the chain this repository has (versions 1-14 and 17-29, like the production journal).
    fn expected() -> adopt::Journal {
        adopt::parse_checksums(&adopt::checksums_of(&migrations::chain())).unwrap()
    }

    #[tokio::test]
    #[ignore = "needs HUB_TEST_DB_URI: sh tools/test-graph-pg.sh"]
    async fn adopt_a_chain_database_and_a_repeat_changes_nothing() {
        let s = Scratch::chain("ok").await;
        let j = expected();
        assert!(j.contains_key(&14) && j.contains_key(&17) && !j.contains_key(&15));
        // Plain `hub migrate` of the baseline build does not run the baseline over the chain.
        let err = format!("{:#}", adopt::refuse_unadopted(&s.db).await.unwrap_err());
        assert!(err.contains("hub migrate --adopt"), "{err}");

        assert_eq!(s.adopt(&j).await.unwrap(), Outcome::Adopted);
        let rows = s.journal().await;
        let base = migrations::baseline();
        let base = base.iter().next().unwrap();
        let last = rows.last().unwrap();
        assert_eq!(
            (last.0, last.1.as_str(), last.2, last.3.as_slice()),
            (1000, "baseline", true, &*base.checksum)
        );
        assert_eq!(rows.len(), j.len() + 1);
        // After adopt the baseline migrator runs only the versions after 1000, and the service check passes.
        adopt::refuse_unadopted(&s.db).await.unwrap();
        migrations::baseline().run(&s.db).await.unwrap();
        migrations::verify(&s.db, &migrations::baseline())
            .await
            .unwrap();
        let rows = s.journal().await;
        assert_eq!(rows.len(), j.len() + migrations::baseline().iter().count());
        assert!(rows.iter().all(|r| r.2), "{rows:?}");

        assert_eq!(s.adopt(&j).await.unwrap(), Outcome::AlreadyAdopted);
        assert_eq!(s.journal().await, rows);
        s.drop().await;
    }

    #[tokio::test]
    #[ignore = "needs HUB_TEST_DB_URI: sh tools/test-graph-pg.sh"]
    async fn adopt_refuses_a_foreign_checksum() {
        let s = Scratch::chain("sum").await;
        let mut j = expected();
        j.get_mut(&7).unwrap()[0] ^= 1;
        s.refused(&j, "versions with a different checksum [7]")
            .await;
        s.drop().await;
    }

    #[tokio::test]
    #[ignore = "needs HUB_TEST_DB_URI: sh tools/test-graph-pg.sh"]
    async fn adopt_refuses_an_extra_version() {
        let s = Scratch::chain("extra").await;
        s.exec(
            "insert into public._sqlx_migrations (version, description, success, checksum, execution_time) \
             values (999, 'extra', true, '\\x00', 0)",
        )
        .await;
        s.refused(&expected(), "versions not in HUB_ADOPT_CHECKSUMS [999]")
            .await;
        s.drop().await;
    }

    #[tokio::test]
    #[ignore = "needs HUB_TEST_DB_URI: sh tools/test-graph-pg.sh"]
    async fn adopt_refuses_a_missing_version() {
        let s = Scratch::chain("missing").await;
        s.exec("delete from public._sqlx_migrations where version = 5")
            .await;
        s.refused(&expected(), "versions missing from the journal [5]")
            .await;
        s.drop().await;
    }

    #[tokio::test]
    #[ignore = "needs HUB_TEST_DB_URI: sh tools/test-graph-pg.sh"]
    async fn adopt_refuses_a_failed_version() {
        let s = Scratch::chain("failed").await;
        s.exec("update public._sqlx_migrations set success = false where version = 3")
            .await;
        s.refused(&expected(), "versions with success = false [3]")
            .await;
        s.drop().await;
    }

    #[tokio::test]
    #[ignore = "needs HUB_TEST_DB_URI: sh tools/test-graph-pg.sh"]
    async fn adopt_refuses_an_extra_column() {
        let s = Scratch::chain("column").await;
        s.exec("alter table public.tickets add column adopt_probe int")
            .await;
        let diff = s.catalog_diff().await;
        assert!(
            diff.iter()
                .any(|l| l.starts_with("+ column public.tickets ") && l.contains(" adopt_probe ")),
            "{diff:#?}"
        );
        s.refused(&expected(), "catalog: ").await;
        s.drop().await;
    }

    #[tokio::test]
    #[ignore = "needs HUB_TEST_DB_URI: sh tools/test-graph-pg.sh"]
    async fn adopt_refuses_a_different_function_comment() {
        // The baseline comments no function, so any comment on one differs from it.
        let s = Scratch::chain("comment").await;
        let (sig,): (String,) = sqlx::query_as(
            "select p.oid::regprocedure::text from pg_proc p join pg_namespace n on n.oid = p.pronamespace \
             where n.nspname = 'graph' order by 1 limit 1",
        )
        .fetch_one(&s.db)
        .await
        .unwrap();
        s.exec(&format!(
            "comment on function {sig} is 'a different comment'"
        ))
        .await;
        let diff = s.catalog_diff().await;
        assert_eq!(diff.len(), 1, "{diff:#?}");
        assert!(
            diff[0].starts_with("+ comment function graph.")
                && diff[0].ends_with(" = a different comment"),
            "{diff:#?}"
        );
        s.refused(&expected(), "catalog: 1 lines differ").await;
        s.drop().await;
    }

    /// A new installation of the baseline build: plain `hub migrate` applies the baseline as version 1000, whose catalog is the
    /// embedded one, and adopt has nothing to do.
    #[tokio::test]
    #[ignore = "needs HUB_TEST_DB_URI: sh tools/test-graph-pg.sh"]
    async fn a_new_database_gets_the_baseline_the_normal_way() {
        let s = Scratch::new("fresh").await;
        adopt::refuse_unadopted(&s.db).await.unwrap();
        migrations::baseline().run(&s.db).await.unwrap();
        let rows = s.journal().await;
        assert_eq!(
            rows.iter().map(|r| (r.0, r.2)).collect::<Vec<_>>(),
            migrations::baseline()
                .iter()
                .map(|m| (m.version, true))
                .collect::<Vec<_>>()
        );
        // The embedded catalog is that of 1000 alone (tools/test-pg-schema.sh); 1001_actor_meta.sql only adds,
        // 1002_import_tickets.sql adds graph.import_tickets and replaces graph.import_links, 1003_tracker_sync.sql adds
        // the schema sync and a trigger on public.ticket_change, and 1004_delivery_graph.sql adds the delivery edge guard.
        let diff = s.catalog_diff().await;
        assert!(
            diff.iter()
                .all(|l| (l.starts_with("+ ") && l.contains("meta"))
                    || l.contains("graph.import_tickets(")
                    || l.contains("graph.import_links(")
                    || (l.starts_with("+ ")
                        && (l.contains("sync") || l.contains("delivery_edge_guard")))),
            "{diff:?}"
        );
        assert_eq!(s.adopt(&expected()).await.unwrap(), Outcome::AlreadyAdopted);
        assert_eq!(s.journal().await, rows);
        s.drop().await;
    }
}

#[tokio::test]
#[ignore = "needs HUB_TEST_DB_URI: sh tools/test-graph-pg.sh"]
async fn meeting_import_retries_reconcile_and_respect_readers() {
    let db = db().await;
    let open = legacy_app(db.clone(), callers::Callers::default());
    let directory = directory_app(&db);
    let person = format!("meeting-{}", std::process::id());
    let reader_id = format!("5d93cc37-ead6-4d80-aacc-{:012}", std::process::id());
    let other_id = format!("Fixture_Opaque{}", std::process::id());
    new_person(&open, &person).await;
    let object = "ab000000-0000-4000-8000-000000000004";
    attest_directory_handle(&person, object).await;
    assert_eq!(
        bind(&directory, &reader_id, "human", true, &person, Some(object))
            .await
            .0,
        StatusCode::CREATED
    );
    crate::ticket_seed::seed(
        &db,
        &[(
            "meetings.jsonl".into(),
            r#"{"legacy_id":"MEET-1","project":"meeting-test","summary":"Synthetic example"}"#
                .into(),
        )],
    )
    .await
    .unwrap();
    let ticket: String =
        sqlx::query_scalar("select code from public.tickets where legacy_id = 'MEET-1'")
            .fetch_one(&db)
            .await
            .unwrap();
    let callers = callers::CallerSet::new([
        ("hub-web", "web-fixture-secret-synthetic-material"),
        ("hub-meetings", "meetings-fixture-secret-synthetic-material"),
    ])
    .unwrap();
    let signed = legacy_app(db.clone(), callers::Callers::from_set(callers));
    let request =
        |method: &'static str, path: String, caller: &'static str, user: String, body: Value| {
            let app = signed.clone();
            async move {
                let mut request = Request::builder()
                    .method(method)
                    .uri(path)
                    .header("content-type", "application/json")
                    .header(callers::CALLER_HEADER, caller)
                    .header(
                        "authorization",
                        if caller == "hub-web" {
                            "Bearer web-fixture-secret-synthetic-material"
                        } else {
                            "Bearer meetings-fixture-secret-synthetic-material"
                        },
                    );
                if caller == "hub-web" {
                    request = request
                        .header(
                            tx::ACTOR_KIND_HEADER,
                            if method == "PUT" { "agent" } else { "human" },
                        )
                        .header(tx::ACTOR_HEADER, format!("user:{user}"));
                }
                let response = app
                    .oneshot(request.body(Body::from(body.to_string())).unwrap())
                    .await
                    .unwrap();
                let status = response.status();
                let body = axum::body::to_bytes(response.into_body(), 1 << 20)
                    .await
                    .unwrap();
                (
                    status,
                    serde_json::from_slice::<Value>(&body).unwrap_or_default(),
                )
            }
        };
    let path = "/api/meetings/synthetic/first";
    let input = json!({
        "series_title":"Synthetic series", "title":"Synthetic occurrence", "starts_at":"2026-01-05T13:00:00Z",
        "readers":[reader_id], "captures":[{"source":"test", "external_id":"cap-1", "embedding":[0.25, 0.75],
            "properties":[{"key":"segment_count","value":1}], "segments":[{
            "start_ms":100, "end_ms":250, "speaker":"Fixture", "text":"Synthetic evidence", "embedding":[0.5, 0.6],
            "properties":[{"key":"origin","value":"fixture"}]
        }]}], "ticket_links":[{"legacy_id":"MEET-1","relation":"discussed_in","capture_id":"cap-1","segment_index":0}],
        "embeddings":{"series":[0.1, 0.2],"occurrence":[0.3, 0.4]},
        "series_properties":[{"key":"origin","value":"fixture"}],
        "ticket_annotations":[{"legacy_id":"MEET-1","embedding":[0.1,0.2],"properties":[{"key":"version","value":1}]}]
    });
    let series_path = "/api/meeting-series/synthetic";
    let grant = json!({"title":"Synthetic series","readers":[reader_id]});
    assert_eq!(
        call(&open, "PUT", series_path, "human", grant.clone())
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        request(
            "PUT",
            series_path.into(),
            "hub-web",
            reader_id.clone(),
            grant.clone()
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        request(
            "PUT",
            series_path.into(),
            "hub-meetings",
            String::new(),
            grant
        )
        .await
        .0,
        StatusCode::OK
    );
    let r = call(&open, "PUT", path, "agent", input.clone()).await;
    assert_eq!(r.0, StatusCode::UNAUTHORIZED);
    assert_eq!(
        request(
            "PUT",
            path.into(),
            "hub-web",
            reader_id.clone(),
            input.clone()
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    for _ in 0..2 {
        let r = request(
            "PUT",
            path.into(),
            "hub-meetings",
            String::new(),
            input.clone(),
        )
        .await;
        assert_eq!(r.0, StatusCode::OK, "{}", r.1);
    }
    let mut omitted_embeddings = input.clone();
    omitted_embeddings
        .as_object_mut()
        .unwrap()
        .remove("embeddings");
    omitted_embeddings["captures"][0]["segments"][0]
        .as_object_mut()
        .unwrap()
        .remove("embedding");
    omitted_embeddings["captures"][0]
        .as_object_mut()
        .unwrap()
        .remove("embedding");
    omitted_embeddings["ticket_annotations"][0]
        .as_object_mut()
        .unwrap()
        .remove("embedding");
    assert_eq!(
        request(
            "PUT",
            path.into(),
            "hub-meetings",
            String::new(),
            omitted_embeddings
        )
        .await
        .0,
        StatusCode::OK
    );
    let worker_actor = tx::resolve("hub-meetings", None, None).unwrap();
    let mut worker = tx::begin(&db, &worker_actor).await.unwrap();
    let (capture_properties, vectors): (Value, Value) = sqlx::query_as(
        "select c.properties,jsonb_build_array(s.embedding,o.embedding,c.embedding, \
             c.segments->0->'embedding',a.embedding) from graph.meeting_capture c \
         join graph.meeting_occurrence o using (account,series,occurrence) \
         join graph.meeting_series s using (account,series) \
         join graph.meeting_ticket_annotation a using (account,series,occurrence) \
         where c.series = 'synthetic' and c.occurrence = 'first' and c.external_id = 'cap-1'",
    )
    .fetch_one(&mut *worker)
    .await
    .unwrap();
    assert_eq!(capture_properties, input["captures"][0]["properties"]);
    assert_eq!(
        vectors,
        json!([[0.1, 0.2], [0.3, 0.4], [0.25, 0.75], [0.5, 0.6], [0.1, 0.2]])
    );
    let graph_nodes: i64 = sqlx::query_scalar(
        "select count(*) from graph.node where (kind, key) in (('meeting_series', 'synthetic'), ('meeting', 'import/synthetic/first'))",
    )
    .fetch_one(&mut *worker)
    .await
    .unwrap();
    assert_eq!(graph_nodes, 2, "retries reuse the graph nodes");
    worker.rollback().await.unwrap();
    for (kind, label) in [
        ("node", "meeting"),
        ("node", "transcript"),
        ("edge", "discussed_in"),
        ("edge", "contains"),
        ("edge", "has_transcript"),
    ] {
        let endpoint = format!("/api/property-graph?kind={kind}&label={label}");
        let allowed = request(
            "GET",
            endpoint.clone(),
            "hub-web",
            reader_id.clone(),
            Value::Null,
        )
        .await;
        assert_eq!(allowed.0, StatusCode::OK);
        assert_eq!(allowed.1["total"], 1);
        assert_eq!(allowed.1["items"][0]["label"], label);
        assert!(allowed.1["items"][0]["properties"].is_object());
        if kind == "edge" {
            assert_ne!(allowed.1["items"][0]["from"], allowed.1["items"][0]["to"]);
        }
        let denied = request("GET", endpoint, "hub-web", other_id.clone(), Value::Null).await;
        assert_eq!(
            denied,
            (StatusCode::OK, json!({"kind":kind,"items":[],"total":0}))
        );
    }
    let edge_request = json!({
        "src":{"kind":"ticket","key":ticket}, "rel":"mentioned_in",
        "dst":{"kind":"meeting","key":"import/synthetic/first"}
    });
    assert_eq!(
        call(&open, "POST", "/api/edges", "agent", edge_request)
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    let list_path = format!("/api/meetings?ticket={ticket}");
    assert_eq!(
        request(
            "GET",
            list_path.clone(),
            "hub-web",
            String::new(),
            Value::Null
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    let retire = format!("/api/people/logins/{person}/retire");
    assert_eq!(
        as_user(
            &directory,
            "POST",
            &retire,
            "human",
            &other_id,
            true,
            Value::Null
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        bind(
            &directory,
            &other_id,
            "human",
            true,
            &person,
            Some("ab000000-0000-4000-8000-000000000005")
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    let r = request("GET", path.into(), "hub-web", other_id.clone(), Value::Null).await;
    assert_eq!(
        r.0,
        StatusCode::NOT_FOUND,
        "claiming the old handle never grants access"
    );
    let r = request("GET", list_path.clone(), "hub-web", other_id, Value::Null).await;
    assert_eq!(r, (StatusCode::OK, json!({"items":[],"total":0})));
    let agent = Request::get(path)
        .header(callers::CALLER_HEADER, "hub-web")
        .header(
            "authorization",
            "Bearer web-fixture-secret-synthetic-material",
        )
        .header(tx::ACTOR_KIND_HEADER, "agent")
        .header(tx::ACTOR_HEADER, format!("user:{reader_id}"))
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        signed.clone().oneshot(agent).await.unwrap().status(),
        StatusCode::OK
    );
    let r = request(
        "GET",
        list_path.clone(),
        "hub-web",
        reader_id.clone(),
        Value::Null,
    )
    .await;
    assert_eq!(r.1["total"], 1);
    assert_eq!(r.1["items"][0]["occurrence"], "first");
    let r = request(
        "GET",
        "/api/meetings?ticket=meet-1".into(),
        "hub-web",
        reader_id.clone(),
        Value::Null,
    )
    .await;
    assert_eq!(
        r.1["total"], 1,
        "a legacy ticket key resolves to the same occurrence"
    );
    let r = request(
        "GET",
        path.into(),
        "hub-web",
        reader_id.clone(),
        Value::Null,
    )
    .await;
    assert_eq!(r.1["ticket_links"][0]["code"], ticket);
    assert_eq!(r.1["ticket_links"].as_array().unwrap().len(), 1);
    assert_eq!(r.1["captures"][0]["segment_count"], 1);
    assert_eq!(r.1["captures"][0]["properties"], capture_properties);
    assert!(r.1["captures"][0].get("embedding").is_none());
    assert!(r.1["captures"][0].get("segments").is_none());
    let unrelated_reader = "unrelated-fixture-reader";
    let adopt_legacy = json!({
        "title":"Unrelated source", "readers":[unrelated_reader],
        "binding":{"organizer_id":"another-organizer","online_meeting_id":"another-meeting",
            "calendar_series_id":"another-calendar"}
    });
    let attempt = request(
        "PUT",
        series_path.into(),
        "hub-meetings",
        String::new(),
        adopt_legacy,
    )
    .await;
    assert_eq!(
        attempt.0,
        StatusCode::CONFLICT,
        "legacy captions cannot be adopted by a newly bound source"
    );
    let denied = request(
        "GET",
        format!("{path}?include_transcript=true"),
        "hub-web",
        unrelated_reader.into(),
        Value::Null,
    )
    .await;
    assert_eq!(
        denied.0,
        StatusCode::NOT_FOUND,
        "a rejected first bind cannot change readers"
    );
    let r = request(
        "GET",
        format!("{path}?include_transcript=true"),
        "hub-web",
        reader_id.clone(),
        Value::Null,
    )
    .await;
    assert_eq!(
        r.1["captures"][0]["segments"][0]["text"],
        "Synthetic evidence"
    );
    assert!(r.1["captures"][0]["segments"][0].get("embedding").is_none());
    let r = request(
        "GET",
        "/api/meetings/tickets?project=meeting-test".into(),
        "hub-meetings",
        String::new(),
        Value::Null,
    )
    .await;
    assert_eq!(r.1["items"][0]["code"], ticket);
    for (field, value) in [
        ("embedding", json!([])),
        (
            "properties",
            json!([{"key":"duplicate","value":1}, {"key":"duplicate","value":true}]),
        ),
    ] {
        let mut invalid = input.clone();
        invalid["captures"][0][field] = value;
        assert_eq!(
            request("PUT", path.into(), "hub-meetings", String::new(), invalid)
                .await
                .0,
            StatusCode::BAD_REQUEST
        );
    }
    let mut invalid = input.clone();
    invalid["ticket_links"][0]["segment_index"] = json!(1);
    assert_eq!(
        request("PUT", path.into(), "hub-meetings", String::new(), invalid)
            .await
            .0,
        StatusCode::BAD_REQUEST
    );
    let r = request(
        "GET",
        path.into(),
        "hub-web",
        reader_id.clone(),
        Value::Null,
    )
    .await;
    assert_eq!(r.1["ticket_links"].as_array().unwrap().len(), 1);
    let mut corrected = input.clone();
    corrected["captures"] = json!([]);
    corrected["ticket_links"] = json!([]);
    corrected["ticket_annotations"] = json!([]);
    assert_eq!(
        request(
            "PUT",
            path.into(),
            "hub-meetings",
            String::new(),
            corrected.clone()
        )
        .await
        .0,
        StatusCode::OK
    );
    let r = request(
        "GET",
        list_path.clone(),
        "hub-web",
        reader_id.clone(),
        Value::Null,
    )
    .await;
    assert_eq!(
        r.1["total"], 1,
        "an absent capture and its link are retained"
    );
    let empty_path = "/api/meetings/synthetic/calendar-only";
    let empty = corrected.clone();
    assert_eq!(
        request(
            "PUT",
            empty_path.into(),
            "hub-meetings",
            String::new(),
            empty
        )
        .await
        .0,
        StatusCode::OK
    );
    let r = request(
        "GET",
        empty_path.into(),
        "hub-web",
        reader_id.clone(),
        Value::Null,
    )
    .await;
    assert_eq!(r.0, StatusCode::OK);
    assert_eq!(r.1["captures"], json!([]));
    assert_eq!(r.1["ticket_links"], json!([]));
    let r = request(
        "GET",
        path.into(),
        "hub-web",
        reader_id.clone(),
        Value::Null,
    )
    .await;
    assert_eq!(r.1["ticket_annotations"][0]["code"], ticket);
    let mut refreshed = corrected.clone();
    refreshed["captures"] = input["captures"].clone();
    assert_eq!(
        request("PUT", path.into(), "hub-meetings", String::new(), refreshed)
            .await
            .0,
        StatusCode::OK
    );
    let r = request(
        "GET",
        path.into(),
        "hub-web",
        reader_id.clone(),
        Value::Null,
    )
    .await;
    assert_eq!(r.1["captures"].as_array().unwrap().len(), 1);
    assert_eq!(r.1["ticket_links"], json!([]));
    assert_eq!(r.1["ticket_annotations"], json!([]));
    corrected["removed_capture_ids"] = json!(["cap-1"]);
    assert_eq!(
        request(
            "PUT",
            path.into(),
            "hub-meetings",
            String::new(),
            corrected.clone()
        )
        .await
        .0,
        StatusCode::OK
    );
    let r = request("GET", list_path, "hub-web", reader_id.clone(), Value::Null).await;
    assert_eq!(r.1["total"], 0);
    let r = request(
        "GET",
        path.into(),
        "hub-web",
        reader_id.clone(),
        Value::Null,
    )
    .await;
    assert_eq!(r.1["captures"], json!([]));
    assert_eq!(r.1["ticket_links"], json!([]));
    let manifest = "/api/meeting-series";
    let omitted = json!({"items":[]});
    assert_eq!(
        call(&open, "PUT", manifest, "human", omitted.clone())
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        request(
            "PUT",
            manifest.into(),
            "hub-web",
            reader_id.clone(),
            omitted.clone()
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    let r = request(
        "PUT",
        manifest.into(),
        "hub-meetings",
        String::new(),
        omitted,
    )
    .await;
    assert_eq!(r, (StatusCode::OK, json!({"upserted":0,"cleared":1})));
    assert_eq!(
        request(
            "GET",
            path.into(),
            "hub-web",
            reader_id.clone(),
            Value::Null
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
    let restore =
        json!({"items":[{"key":"synthetic","title":"Restored series","readers":[reader_id]}]});
    let r = request(
        "PUT",
        manifest.into(),
        "hub-meetings",
        String::new(),
        restore,
    )
    .await;
    assert_eq!(r, (StatusCode::OK, json!({"upserted":1,"cleared":0})));
    let r = request(
        "GET",
        path.into(),
        "hub-web",
        reader_id.clone(),
        Value::Null,
    )
    .await;
    assert_eq!(r.0, StatusCode::OK);
    assert_eq!(r.1["series_title"], "Restored series");
    assert_eq!(
        r.1["series_properties"],
        json!([{"key":"origin","value":"fixture"}])
    );
    let revoke = json!({"title":"Renamed series","readers":[]});
    assert_eq!(
        request(
            "PUT",
            series_path.into(),
            "hub-meetings",
            String::new(),
            revoke
        )
        .await
        .0,
        StatusCode::OK
    );
    let r = request(
        "GET",
        path.into(),
        "hub-meetings",
        String::new(),
        Value::Null,
    )
    .await;
    assert_eq!(r.1["series_title"], "Renamed series");
    assert_eq!(
        r.1["series_properties"],
        json!([{"key":"origin","value":"fixture"}])
    );
    assert_eq!(
        request(
            "GET",
            path.into(),
            "hub-web",
            reader_id.clone(),
            Value::Null
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );

    let service = |method, route: &str, body| {
        request(method, route.into(), "hub-meetings", String::new(), body)
    };
    let viewer =
        |route: &str, user: &str| request("GET", route.into(), "hub-web", user.into(), Value::Null);
    let bound_url = "/api/meeting-series/bound-fixture";
    let occurrence = "/api/meetings/bound-fixture/first";
    let listing = "/api/meetings/series?series=bound-fixture";
    let binding = json!({
        "organizer_id":"organizer-fixture", "online_meeting_id":"meeting/opaque==",
        "calendar_series_id":"calendar-fixture", "calendar_user_id":null,
    });
    let installed = json!({"recurring":false,"calendar_policy":"installation preference"});
    let config = json!({"title":"Canonical series","readers":[reader_id],"binding":binding,"properties":installed});
    let mut invalid_config = config.clone();
    invalid_config["binding"]["calendar_series_id"] = json!("..");
    assert_eq!(
        service("PUT", bound_url, invalid_config).await.0,
        StatusCode::BAD_REQUEST
    );
    for _ in 0..2 {
        let response = service("PUT", bound_url, config.clone()).await;
        assert_eq!(
            response,
            (
                StatusCode::OK,
                json!({"series":"bound-fixture","series_revision":1})
            )
        );
    }
    let expected = json!({"items":[{"key":"bound-fixture","title":"Canonical series",
        "readers":[reader_id],"binding":binding,"series_revision":1}]});
    assert_eq!(
        service("GET", manifest, Value::Null).await,
        (StatusCode::OK, expected.clone())
    );
    assert_eq!(viewer(manifest, &reader_id).await.0, StatusCode::FORBIDDEN);
    assert_eq!(
        call(&open, "GET", manifest, "agent", Value::Null).await.0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        viewer(listing, &reader_id).await,
        (
            StatusCode::OK,
            json!({"items":[{"key":"bound-fixture","title":"Canonical series","properties":[],"series_revision":1}],"total":1})
        )
    );
    assert_eq!(
        viewer(&format!("{listing}&limit=1&offset=1"), &reader_id).await,
        (StatusCode::OK, json!({"items":[],"total":1}))
    );
    assert_eq!(
        viewer(listing, "fixture-denied").await,
        (StatusCode::OK, json!({"items":[],"total":0}))
    );

    let stale_manifest = json!({"items":[{"key":"bound-fixture","title":"Legacy title","readers":["fixture-denied"]}]});
    for legacy in [stale_manifest, json!({"items":[]})] {
        assert_eq!(
            service("PUT", manifest, legacy).await,
            (StatusCode::OK, json!({"upserted":0,"cleared":0}))
        );
    }
    assert_eq!(
        service("GET", manifest, Value::Null).await,
        (StatusCode::OK, expected)
    );

    let mut imported = json!({"title":"Synthetic occurrence","starts_at":"2026-01-05T13:00:00Z",
        "captures":[],"ticket_links":[],"series_properties":[
            {"key":"origin","value":"fixture"}, {"key":"embedding_model","value":"fixture-v1"}
        ],
        "embeddings":{"series":[0.1,0.2]}});
    assert_eq!(
        service("PUT", occurrence, imported.clone()).await.0,
        StatusCode::CONFLICT
    );
    imported["series_revision"] = json!(2);
    assert_eq!(
        service("PUT", occurrence, imported.clone()).await.0,
        StatusCode::CONFLICT
    );
    imported["series_revision"] = json!(1);
    assert_eq!(
        service("PUT", occurrence, imported.clone()).await.0,
        StatusCode::OK
    );
    imported["series_title"] = json!("Untrusted worker title");
    imported["readers"] = json!(["fixture-denied"]);
    imported["series_properties"] = json!([
        {"key":"recurring","value":true},
        {"key":"calendar_policy","value":"untrusted worker preference"},
        {"key":"embedding_model","value":"fixture-v2"}
    ]);
    imported.as_object_mut().unwrap().remove("embeddings");
    assert_eq!(
        service("PUT", occurrence, imported.clone()).await.0,
        StatusCode::OK
    );
    let r = viewer(occurrence, &reader_id).await;
    assert_eq!(r.0, StatusCode::OK);
    assert_eq!(r.1["series_title"], "Canonical series");
    assert_eq!(
        r.1["series_properties"],
        json!([
            {"key":"origin","value":"fixture"}, {"key":"embedding_model","value":"fixture-v2"}
        ])
    );
    let (status, series_nodes) = viewer(
        "/api/property-graph?kind=node&label=meeting_series",
        &reader_id,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let registered = series_nodes["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|node| node["properties"]["series"] == "bound-fixture")
        .unwrap();
    assert_eq!(
        registered["properties"]["recurring"],
        installed["recurring"]
    );
    assert_eq!(
        registered["properties"]["calendar_policy"],
        installed["calendar_policy"]
    );
    let series_vector: Vec<f32> = sqlx::query_scalar(
        "select embedding from graph.meeting_series where series = 'bound-fixture'",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(series_vector, vec![0.1, 0.2]);
    assert_eq!(
        viewer(occurrence, "fixture-denied").await.0,
        StatusCode::NOT_FOUND
    );

    let same_binding = service("PUT", bound_url, config.clone()).await;
    assert_eq!(
        same_binding,
        (
            StatusCode::OK,
            json!({"series":"bound-fixture","series_revision":1})
        )
    );
    // The previous Hub always upserted series before writing evidence, even for the same metadata.
    for query in [
        "update graph.meeting_series set title='Legacy writer',readers=array['fixture-denied'] where series='bound-fixture'",
        "update graph.meeting_series set title=title,readers=readers where series='bound-fixture'",
    ] {
        let error = sqlx::query(query).execute(&db).await.unwrap_err();
        assert_eq!(
            error
                .as_database_error()
                .and_then(|error| error.code())
                .as_deref(),
            Some("55000")
        );
    }
    let r = viewer(occurrence, &reader_id).await;
    assert_eq!(r.0, StatusCode::OK);
    assert_eq!(r.1["series_title"], "Canonical series");
    assert_eq!(
        viewer(occurrence, "fixture-denied").await.0,
        StatusCode::NOT_FOUND
    );
    let mut changed_binding = config;
    changed_binding["binding"]["calendar_series_id"] = json!("different-calendar");
    assert_eq!(
        service("PUT", bound_url, changed_binding).await.0,
        StatusCode::CONFLICT
    );
    let update = json!({"title":"Renamed bound series","readers":[reader_id]});
    let r = service("PUT", bound_url, update).await;
    assert_eq!(
        r,
        (
            StatusCode::OK,
            json!({"series":"bound-fixture","series_revision":2})
        )
    );
    assert_eq!(
        service("PUT", occurrence, imported.clone()).await.0,
        StatusCode::CONFLICT
    );
    let r = service("GET", manifest, Value::Null).await;
    assert_eq!(r.1["items"][0]["binding"], binding);
    assert_eq!(r.1["items"][0]["series_revision"], 2);

    let revoke = json!({"title":"Renamed bound series","readers":[]});
    assert_eq!(
        service("PUT", bound_url, revoke).await,
        (
            StatusCode::OK,
            json!({"series":"bound-fixture","series_revision":3})
        )
    );
    assert_eq!(
        service("GET", manifest, Value::Null).await,
        (StatusCode::OK, json!({"items":[]}))
    );
    assert_eq!(
        viewer(listing, &reader_id).await,
        (StatusCode::OK, json!({"items":[],"total":0}))
    );
    imported["series_revision"] = json!(3);
    assert_eq!(
        service("PUT", occurrence, imported).await.0,
        StatusCode::CONFLICT
    );

    let mcp_series = "/api/meeting-series/mcp-fixture";
    let mcp_occurrence = "/api/meetings/mcp-fixture/81c94b771a28757e05905e5846af7314cda19cfe4d60edd9d6d461f391182cc1";
    let reader_only = "fixture-reader-only";
    let mut desired = json!({
        "title":"MCP fixture", "readers":[reader_id,reader_only],
        "binding":{"organizer_id":"organizer-fixture", "online_meeting_id":"meeting-mcp",
            "calendar_series_id":"calendar-mcp"},
        "importers":[reader_id]
    });
    assert_eq!(
        service("PUT", mcp_series, desired.clone()).await.1["series_revision"],
        1
    );
    let mcp =
        |path: &str, user: &str, body| request("PUT", path.into(), "hub-web", user.into(), body);
    let mut snapshot = json!({
        "title":"MCP occurrence", "starts_at":"2026-01-05T13:00:00Z", "series_revision":1,
        "captures":[
            {"source":"Teams", "external_id":"transcript-2", "embedding":[0.5,0.6],"properties":[
                {"key":"capture_started_at","value":"2026-01-05T12:02:00-01:00"},
                {"key":"capture_created_at","value":"2026-01-05T13:03:00Z"},
                {"key":"source_vtt_sha256","value":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}
            ], "segments":[
                {"start_ms":50,"end_ms":150,"text":"Restarted recording","embedding":[0.3,0.4]},
                {"start_ms":200,"end_ms":350,"speaker":null,"text":"Ticket evidence","embedding":[0.7,0.8]},
                {"start_ms":600,"end_ms":800,"text":"Last cue"}
            ]},
            {"source":"teams", "external_id":"transcript-1", "properties":[
                {"key":"capture_started_at","value":"2026-01-05T13:00:00Z"}
            ], "segments":[
                {"start_ms":900,"end_ms":1200,"text":"First cue"},
                {"start_ms":1300,"end_ms":1500,"text":"Before the restart"}
            ]}
        ],
        "embeddings":{"occurrence":[0.1,0.2]},
        "ticket_links":[
            {"legacy_id":"MEET-1","relation":"discussed_in","capture_id":"transcript-1","segment_index":0},
            {"legacy_id":"MEET-1","relation":"discussed_in","capture_id":"transcript-2","segment_index":1}
        ]
    });
    assert_eq!(
        mcp(mcp_occurrence, reader_only, snapshot.clone()).await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        mcp(path, &reader_id, snapshot.clone()).await.0,
        StatusCode::FORBIDDEN
    );
    let mut untrusted_registration = snapshot.clone();
    untrusted_registration["readers"] = json!([reader_only]);
    assert_eq!(
        mcp(mcp_occurrence, &reader_id, untrusted_registration)
            .await
            .0,
        StatusCode::BAD_REQUEST
    );
    for (field, value) in [
        (
            "series_properties",
            json!([{"key":"recurrence","value":"untrusted"}]),
        ),
        ("embeddings", json!({"series":[0.8,0.9]})),
    ] {
        let mut untrusted = snapshot.clone();
        untrusted[field] = value;
        assert_eq!(
            mcp(mcp_occurrence, &reader_id, untrusted).await.0,
            StatusCode::BAD_REQUEST
        );
    }
    let written = mcp(mcp_occurrence, &reader_id, snapshot.clone()).await;
    assert_eq!(written.0, StatusCode::OK);
    assert!(
        written.1["node_id"]
            .as_str()
            .unwrap()
            .parse::<i64>()
            .unwrap()
            > 0
    );
    assert_eq!(
        mcp(mcp_occurrence, &reader_id, snapshot.clone()).await,
        written
    );
    assert_eq!(viewer(mcp_occurrence, reader_only).await.0, StatusCode::OK);

    let mcp_key = mcp_occurrence.rsplit('/').next().unwrap();
    let stored_parts = || async {
        let mut tx = tx::begin(&db, &worker_actor).await.unwrap();
        type StoredCapture = (i64, String, String, Value, Value, Option<Vec<f32>>);
        let parts: Vec<StoredCapture> = sqlx::query_as(
            "select node_id, external_id, source, properties, segments, embedding from graph.meeting_capture \
             where series='mcp-fixture' and occurrence=$1 and lower(source)='teams' order by node_id",
        )
        .bind(mcp_key)
        .fetch_all(&mut *tx)
        .await
        .unwrap();
        tx.rollback().await.unwrap();
        parts
    };
    let physical = stored_parts().await;
    assert_eq!(physical.len(), 2);
    for (row, input) in physical
        .iter()
        .zip(snapshot["captures"].as_array().unwrap())
    {
        assert_eq!(row.1, input["external_id"]);
        assert_eq!(row.2, input["source"]);
        assert_eq!(row.3, input["properties"]);
    }
    let canonical_id = physical[0].0.to_string();
    let legacy_id = physical[1].0.to_string();
    let meeting_id = written.1["node_id"].as_str().unwrap();
    let private = request(
        "POST",
        format!("{mcp_occurrence}/private-transcripts"),
        "hub-web",
        reader_id.clone(),
        json!({"external_id":"personal-fixture", "properties":[{"key":"source_provider","value":"example"}],
            "segments":[{"start_ms":100,"end_ms":300,"text":"Private fixture"}],
            "ticket_links":[{"legacy_id":"MEET-1","relation":"mentioned_in","segment_index":0}]}),
    )
    .await;
    assert_eq!(private.0, StatusCode::OK, "{}", private.1);
    let private_id = private.1["node_id"].as_str().unwrap();
    assert_ne!(private_id, canonical_id);
    assert_ne!(private_id, legacy_id);

    let detail_path = format!("{mcp_occurrence}?include_transcript=true");
    let (status, before) = viewer(&detail_path, reader_only).await;
    assert_eq!(status, StatusCode::OK, "{before}");
    assert_eq!(before["captures"].as_array().unwrap().len(), 1);
    let teams = &before["captures"][0];
    assert_eq!(teams["source"], "teams");
    assert_eq!(teams["node_id"], canonical_id);
    assert_eq!(teams["segment_count"], 5);
    assert_eq!(teams["parts"].as_array().unwrap().len(), 2);
    for (i, (row, offset, count)) in [(&physical[1], 0, 2), (&physical[0], 2, 3)]
        .into_iter()
        .enumerate()
    {
        let part = &teams["parts"][i];
        assert_eq!(part["external_id"], row.1);
        assert_eq!(part["node_id"], row.0.to_string());
        assert_eq!(part["properties"], row.3);
        assert_eq!(part["segment_offset"], offset);
        assert_eq!(part["segment_count"], count);
    }
    let coordinates = |capture: &Value| {
        capture["segments"]
            .as_array()
            .unwrap()
            .iter()
            .map(|cue| {
                json!([
                    cue["capture_id"],
                    cue["segment_index"],
                    cue["start_ms"],
                    cue["end_ms"],
                    cue["timeline_start_ms"],
                    cue["timeline_end_ms"]
                ])
            })
            .collect::<Vec<_>>()
    };
    let timeline = vec![
        json!(["transcript-1", 0, 900, 1200, 900, 1200]),
        json!(["transcript-1", 1, 1300, 1500, 1300, 1500]),
        json!(["transcript-2", 0, 50, 150, 120050, 120150]),
        json!(["transcript-2", 1, 200, 350, 120200, 120350]),
        json!(["transcript-2", 2, 600, 800, 120600, 120800]),
    ];
    assert_eq!(coordinates(teams), timeline);
    for (offset, limit, end) in [(1, 3, 4), (4, 3, 5), (5, 1, 5)] {
        let path = format!("{detail_path}&segment_offset={offset}&segment_limit={limit}");
        let (status, page) = viewer(&path, reader_only).await;
        assert_eq!(status, StatusCode::OK, "{page}");
        assert_eq!(coordinates(&page["captures"][0]), timeline[offset..end]);
    }
    let linked_coordinates = |meeting: &Value| {
        let mut refs: Vec<_> = meeting["ticket_links"]
            .as_array()
            .unwrap()
            .iter()
            .map(|link| {
                (
                    link["capture_id"].as_str().unwrap().to_owned(),
                    link["segment_index"].as_i64().unwrap(),
                )
            })
            .collect();
        refs.sort();
        refs
    };
    assert_eq!(
        linked_coordinates(&before),
        [("transcript-1".into(), 0), ("transcript-2".into(), 1)]
    );
    let (status, owner) = viewer(&detail_path, &reader_id).await;
    assert_eq!(status, StatusCode::OK, "{owner}");
    let captures = owner["captures"].as_array().unwrap();
    assert_eq!(captures.len(), 2);
    assert!(captures.contains(teams));
    let personal = captures.iter().find(|c| c["source"] == "personal").unwrap();
    assert_eq!(personal["id"], private.1["capture_id"]);
    assert_eq!(personal["node_id"], private_id);
    assert_eq!(personal["segments"][0]["text"], "Private fixture");
    assert_eq!(owner["ticket_links"].as_array().unwrap().len(), 3);

    let nodes = "/api/property-graph?kind=node&label=transcript";
    let (status, shared_nodes) = viewer(nodes, reader_only).await;
    assert_eq!(status, StatusCode::OK, "{shared_nodes}");
    assert_eq!(shared_nodes["total"], 1);
    assert_eq!(shared_nodes["items"][0]["id"], canonical_id);
    let (_, by_legacy) = viewer(&format!("{nodes}&id={legacy_id}"), reader_only).await;
    assert_eq!(by_legacy, shared_nodes);
    let (_, hidden) = viewer(&format!("{nodes}&id={private_id}"), reader_only).await;
    assert_eq!(hidden["total"], 0);
    let (_, personal_node) = viewer(&format!("{nodes}&id={private_id}"), &reader_id).await;
    assert_eq!(personal_node["items"][0]["id"], private_id);

    let edges = "/api/property-graph?kind=edge&label=has_transcript";
    let (status, shared_edges) = viewer(&format!("{edges}&node={meeting_id}"), reader_only).await;
    assert_eq!(status, StatusCode::OK, "{shared_edges}");
    assert_eq!(shared_edges["total"], 1);
    assert_eq!(shared_edges["items"][0]["to"], canonical_id);
    let (_, legacy_edges) = viewer(&format!("{edges}&node={legacy_id}"), reader_only).await;
    assert_eq!(legacy_edges, shared_edges);
    let (_, owner_edges) = viewer(&format!("{edges}&node={meeting_id}"), &reader_id).await;
    assert_eq!(owner_edges["total"], 2);
    assert!(
        owner_edges["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["to"] == private_id)
    );
    let (_, evidence) = viewer(
        &format!("/api/property-graph?kind=edge&label=discussed_in&node={meeting_id}"),
        reader_only,
    )
    .await;
    assert_eq!(evidence["total"], 2);
    assert!(evidence["items"].as_array().unwrap().iter().any(|edge| {
        edge["properties"]["capture_id"] == "transcript-2"
            && edge["properties"]["segment_index"] == 1
    }));

    let mut refresh = snapshot.clone();
    refresh["ticket_links"] = json!([]);
    refresh.as_object_mut().unwrap().remove("embeddings");
    for capture in refresh["captures"].as_array_mut().unwrap() {
        capture.as_object_mut().unwrap().remove("properties");
        capture.as_object_mut().unwrap().remove("embedding");
        for cue in capture["segments"].as_array_mut().unwrap() {
            cue.as_object_mut().unwrap().remove("embedding");
        }
    }
    for (caller, input) in [
        ("hub-meetings", refresh.clone()),
        ("hub-web", snapshot.clone()),
    ] {
        let response = request(
            "PUT",
            mcp_occurrence.into(),
            caller,
            reader_id.clone(),
            input,
        )
        .await;
        assert_eq!(response, written);
        assert_eq!(stored_parts().await, physical);
        let (status, shared_retry) = viewer(&detail_path, reader_only).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(shared_retry, before);
        let (status, owner_retry) = viewer(&detail_path, &reader_id).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(owner_retry, owner);
    }

    refresh["captures"][0]["source"] = json!("teams");
    refresh["captures"][0]["segments"][1]["speaker"] = json!("Unknown");
    assert_eq!(
        service("PUT", mcp_occurrence, refresh.clone()).await,
        written
    );
    let retried_parts = stored_parts().await;
    assert_eq!(retried_parts[0].0, physical[0].0);
    assert_eq!(retried_parts[0].2, "teams");
    assert_eq!(retried_parts[0].3, physical[0].3);
    assert_eq!(retried_parts[0].4[1]["speaker"], "Unknown");
    assert_eq!(
        retried_parts[0].4[1]["embedding"],
        physical[0].4[1]["embedding"]
    );
    assert_eq!(retried_parts[0].5, Some(vec![0.5, 0.6]));
    let occurrence_vector = || async {
        sqlx::query_scalar::<_, Option<Vec<f32>>>(
            "select embedding from graph.meeting_occurrence where series='mcp-fixture' and occurrence=$1",
        )
        .bind(mcp_key)
        .fetch_one(&db)
        .await
        .unwrap()
    };
    assert_eq!(occurrence_vector().await, Some(vec![0.1, 0.2]));
    let (status, equivalent) = viewer(&detail_path, reader_only).await;
    assert_eq!(status, StatusCode::OK, "{equivalent}");
    assert_eq!(equivalent["ticket_links"], before["ticket_links"]);
    assert_eq!(coordinates(&equivalent["captures"][0]), timeline);

    refresh["captures"][0]["segments"][1]["end_ms"] = json!(400);
    refresh["captures"][0]["segments"][1]["text"] = json!("Corrected ticket evidence");
    assert_eq!(service("PUT", mcp_occurrence, refresh).await, written);
    let corrected_parts = stored_parts().await;
    assert_eq!(
        corrected_parts[0].4[0]["embedding"],
        physical[0].4[0]["embedding"]
    );
    assert!(corrected_parts[0].4[1].get("embedding").is_none());
    assert_eq!(corrected_parts[0].5, None);
    assert_eq!(occurrence_vector().await, None);
    let (status, changed) = viewer(&detail_path, reader_only).await;
    assert_eq!(status, StatusCode::OK, "{changed}");
    let updated = &changed["captures"][0];
    assert_eq!(updated["node_id"], canonical_id);
    assert_eq!(updated["segment_count"], 5);
    assert_eq!(updated["parts"].as_array().unwrap().len(), 2);
    assert_eq!(
        updated["parts"][1]["properties"],
        json!([
            {"key":"capture_started_at","value":"2026-01-05T12:02:00-01:00"},
            {"key":"capture_created_at","value":"2026-01-05T13:03:00Z"}
        ])
    );
    assert_eq!(updated["segments"][3]["end_ms"], 400);
    assert_eq!(linked_coordinates(&changed), [("transcript-1".into(), 0)]);

    let mut other_capture = snapshot.clone();
    other_capture["captures"] = json!([{
        "source":"fixture-recorder", "external_id":"standalone-capture",
        "properties":[{"key":"capture_started_at","value":"2026-01-05T13:00:00Z"}],
        "segments":[{"start_ms":100,"end_ms":250,"text":"Standalone cue"}]
    }]);
    other_capture["ticket_links"] = json!([]);
    assert_eq!(service("PUT", mcp_occurrence, other_capture).await, written);
    let (status, combined) = viewer(&detail_path, reader_only).await;
    assert_eq!(status, StatusCode::OK, "{combined}");
    let captures = combined["captures"].as_array().unwrap();
    assert_eq!(captures.len(), 2);
    assert!(captures.contains(updated));
    let standalone = captures
        .iter()
        .find(|capture| capture["source"] == "fixture-recorder")
        .unwrap();
    assert_ne!(standalone["node_id"], canonical_id);
    assert!(standalone.get("parts").is_none());
    assert_eq!(
        standalone["segments"],
        json!([
            {"start_ms":100,"end_ms":250,"speaker":null,"text":"Standalone cue","properties":[]}
        ])
    );

    desired["importers"] = json!([reader_id, reader_only]);
    assert_eq!(
        service("PUT", mcp_series, desired.clone()).await.1["series_revision"],
        2
    );
    assert_eq!(
        mcp(mcp_occurrence, &reader_id, snapshot.clone()).await.0,
        StatusCode::CONFLICT
    );
    snapshot["series_revision"] = json!(2);
    assert_eq!(
        mcp(mcp_occurrence, reader_only, snapshot.clone()).await.0,
        StatusCode::OK
    );
    desired["importers"] = json!([]);
    assert_eq!(
        service("PUT", mcp_series, desired).await.1["series_revision"],
        3
    );
    snapshot["series_revision"] = json!(3);
    assert_eq!(
        mcp(mcp_occurrence, &reader_id, snapshot).await.0,
        StatusCode::FORBIDDEN
    );
}

#[tokio::test]
#[ignore = "needs HUB_TEST_DB_URI: sh tools/test-graph-pg.sh"]
async fn meeting_import_retains_mentions_until_the_ticket_has_a_canonical_key() {
    let db = db().await;
    let secret = "meeting-mentions-fixture-secret-synthetic-material";
    let callers = callers::CallerSet::new([("hub-meetings", secret)]).unwrap();
    let signed = legacy_app(db.clone(), callers::Callers::from_set(callers));
    let path = "/api/meetings/mention-fixture/synthetic";
    let request = |method, path, body: Value| {
        let signed = signed.clone();
        async move {
            let result = signed
                .oneshot(
                    Request::builder()
                        .method(method)
                        .uri(path)
                        .header("content-type", "application/json")
                        .header(callers::CALLER_HEADER, "hub-meetings")
                        .header("authorization", format!("Bearer {secret}"))
                        .body(Body::from(body.to_string()))
                        .unwrap(),
                )
                .await
                .unwrap();
            let status = result.status();
            let bytes = axum::body::to_bytes(result.into_body(), 1 << 20)
                .await
                .unwrap();
            (
                status,
                serde_json::from_slice::<Value>(&bytes).unwrap_or_default(),
            )
        }
    };
    let registration = json!({
        "title":"Synthetic mention series", "readers":["fixture-reader"],
        "binding":{"organizer_id":"fixture-organizer","online_meeting_id":"fixture-meeting","calendar_series_id":"fixture-calendar"}
    });
    assert_eq!(
        request("PUT", "/api/meeting-series/mention-fixture", registration)
            .await
            .0,
        StatusCode::OK
    );
    let input = json!({
        "series_revision":1, "title":"Synthetic occurrence", "starts_at":"2026-01-05T13:00:00Z",
        "captures":[{"source":"teams", "external_id":"part-1", "segments":[{
            "start_ms":100, "end_ms":250, "text":"Synthetic evidence for pending references"
        }]}],
        "ticket_links":[
            {"legacy_id":"MEET-PENDING-2", "relation":"discussed_in", "capture_id":"part-1", "segment_index":0},
            {"legacy_id":"MEET-PENDING-1", "relation":"discussed_in", "capture_id":"part-1", "segment_index":0}
        ]
    });
    let expected = json!([
        {"legacy_id":"MEET-PENDING-1", "relation":"discussed_in", "capture_id":"part-1", "segment_index":0, "start_ms":100},
        {"legacy_id":"MEET-PENDING-2", "relation":"discussed_in", "capture_id":"part-1", "segment_index":0, "start_ms":100}
    ]);
    let imported = request("PUT", path, input.clone()).await;
    assert_eq!(imported.0, StatusCode::OK);
    assert_eq!(imported.1["unmatched_tickets"], expected);
    assert_eq!(request("PUT", path, input.clone()).await, imported);
    let mut refresh = input.clone();
    refresh["ticket_links"] = json!([]);
    refresh["captures"][0]["segments"][0]["embedding"] = json!([0.1, 0.2]);
    assert_eq!(request("PUT", path, refresh.clone()).await, imported);
    let (_, detail) = request("GET", path, Value::Null).await;
    assert_eq!(detail["unmatched_tickets"], expected);
    assert_eq!(detail["ticket_links"], json!([]));

    crate::ticket_seed::seed(
        &db,
        &[(
            "pending-meeting-ticket.jsonl".into(),
            r#"{"legacy_id":"MEET-PENDING-1","project":"mention-pg-fixture","summary":"Synthetic pending ticket resolved at creation"}"#.into(),
        )],
    )
    .await
    .unwrap();
    let (_, detail) = request("GET", path, Value::Null).await;
    assert_eq!(detail["unmatched_tickets"], json!([expected[1]]));
    assert_eq!(detail["ticket_links"][0]["legacy_id"], "MEET-PENDING-1");
    assert_eq!(detail["ticket_links"][0]["capture_id"], "part-1");
    assert_eq!(detail["ticket_links"][0]["segment_index"], 0);

    let mut ticket = tx::begin(&db, &tx::Actor::seed("seed:pending-meeting-ticket"))
        .await
        .unwrap();
    sqlx::query("insert into public.tickets (project, code, summary) values ('mention-pg-fixture', 'meet-pending-late-bind', 'Synthetic pending ticket bound after creation')")
        .execute(&mut *ticket).await.unwrap();
    sqlx::query("update public.tickets set legacy_id = 'MEET-PENDING-2' where code = 'meet-pending-late-bind'")
        .execute(&mut *ticket).await.unwrap();
    ticket.commit().await.unwrap();
    let (_, detail) = request("GET", path, Value::Null).await;
    assert_eq!(detail["unmatched_tickets"], json!([]));
    assert_eq!(detail["ticket_links"].as_array().unwrap().len(), 2);
    assert_eq!(request("PUT", path, refresh).await.0, StatusCode::OK);
    let (_, detail) = request("GET", path, Value::Null).await;
    assert_eq!(detail["ticket_links"].as_array().unwrap().len(), 2);

    let mut ticket = tx::begin(&db, &tx::Actor::seed("seed:pending-meeting-ticket"))
        .await
        .unwrap();
    sqlx::query("insert into public.tickets (project, code, summary, legacy_id) values ('mention-pg-fixture', 'meet-canonical-first', 'Synthetic pending ticket in flight', 'MEET-CANONICAL-FIRST')")
        .execute(&mut *ticket).await.unwrap();
    let mut concurrent = input;
    concurrent["ticket_links"]
        .as_array_mut()
        .unwrap()
        .truncate(1);
    concurrent["ticket_links"][0]["legacy_id"] = json!("MEET-CANONICAL-FIRST");
    let other_path = "/api/meetings/mention-fixture/synthetic-parallel";
    let importing = request("PUT", other_path, concurrent.clone());
    tokio::pin!(importing);
    assert!(
        tokio::time::timeout(Duration::from_millis(100), &mut importing)
            .await
            .is_err()
    );
    ticket.commit().await.unwrap();
    let (status, imported) = importing.await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(imported["unmatched_tickets"], json!([]));
    let (_, detail) = request("GET", other_path, Value::Null).await;
    assert_eq!(
        detail["ticket_links"][0]["legacy_id"],
        "MEET-CANONICAL-FIRST"
    );

    let worker_actor = tx::resolve("hub-meetings", None, None).unwrap();
    let mut meeting = tx::begin(&db, &worker_actor).await.unwrap();
    sqlx::query("select graph.lock_meeting_series_write()")
        .execute(&mut *meeting)
        .await
        .unwrap();
    sqlx::query("insert into graph.meeting_ticket_mention (series,occurrence,capture_id,segment_index,legacy_id,relation) \
                 values ('mention-fixture','synthetic-parallel','part-1',0,'MEET-MENTION-FIRST','discussed_in')")
        .execute(&mut *meeting).await.unwrap();
    let batch = [(
        "pending-meeting-ticket.jsonl".into(),
        concat!(r#"{"legacy_id":"MEET-PENDING-1","project":"mention-pg-fixture","summary":"Synthetic existing ticket with same key"}"#, "\n",
                r#"{"legacy_id":"MEET-MENTION-FIRST","project":"mention-pg-fixture","summary":"Synthetic ticket for concurrent mention"}"#).into(),
    )];
    let seeding = crate::ticket_seed::seed(&db, &batch);
    tokio::pin!(seeding);
    assert!(
        tokio::time::timeout(Duration::from_millis(100), &mut seeding)
            .await
            .is_err()
    );
    sqlx::query(
        "select seq from public.tickets where legacy_id = 'MEET-PENDING-1' for update nowait",
    )
    .fetch_one(&mut *meeting)
    .await
    .unwrap();
    meeting.commit().await.unwrap();
    assert_eq!(seeding.await.unwrap().unwrap()["created"], 1);
    let (_, detail) = request("GET", other_path, Value::Null).await;
    assert_eq!(detail["unmatched_tickets"], json!([]));
    assert_eq!(detail["ticket_links"].as_array().unwrap().len(), 2);

    let owner = owner().await;
    let mut snapshot = concurrent;
    snapshot["ticket_links"][0]["legacy_id"] = json!("MEET-CUSTOM-SHAPE");
    snapshot["ticket_links"][0]["relation"] = json!("decided_in");
    let shape_path = "/api/meetings/mention-fixture/synthetic-shape";
    let (status, _) = request("PUT", shape_path, snapshot.clone()).await;
    assert_eq!(status, StatusCode::OK);
    sqlx::query(
        "insert into graph.property_definition (account,rel,src_kind,dst_kind,key,descriptor) \
         values (public.instance_account(),'decided_in','ticket','meeting','classification', \
                 '{\"type\":\"string\",\"required\":true}')",
    )
    .execute(&owner)
    .await
    .unwrap();
    let report = crate::ticket_seed::seed(
        &db,
        &[(
            "pending-meeting-ticket.jsonl".into(),
            r#"{"legacy_id":"MEET-CUSTOM-SHAPE","project":"mention-pg-fixture","summary":"Synthetic pending ticket with a custom relationship shape"}"#.into(),
        )],
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(report["created"], 1);
    let (_, detail) = request("GET", shape_path, Value::Null).await;
    assert_eq!(detail["ticket_links"], json!([]));
    assert_eq!(
        detail["unmatched_tickets"][0]["legacy_id"],
        "MEET-CUSTOM-SHAPE"
    );

    snapshot["ticket_links"] = json!([]);
    snapshot["captures"][0]["segments"][0]["text"] = json!("Synthetic corrected transcript");
    let (status, updated) = request("PUT", shape_path, snapshot).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(updated["unmatched_tickets"], json!([]));
    sqlx::query("delete from graph.property_definition where account = public.instance_account() and rel = 'decided_in' and key = 'classification'")
        .execute(&owner).await.unwrap();
    let unregister = json!({"title":"Synthetic mention series","readers":[]});
    assert_eq!(
        request("PUT", "/api/meeting-series/mention-fixture", unregister)
            .await
            .0,
        StatusCode::OK
    );
}
