use serde_json::{Value, json};
use sqlx::{PgPool, postgres::PgPoolOptions};

use crate::{
    migrations,
    tx::{self, Actor},
};

const SITE: &str = "00000000-0000-4000-8000-000000000001";

async fn fresh(name: &str) -> (PgPool, PgPool) {
    let uri = std::env::var("HUB_TEST_DB_URI").unwrap();
    let admin = PgPool::connect(&uri).await.unwrap();
    let db_name = format!("jira_sprint_sync_{name}_{}", std::process::id());
    sqlx::query(sqlx::AssertSqlSafe(format!("create database {db_name}")))
        .execute(&admin)
        .await
        .unwrap();
    let (base, _) = uri.rsplit_once('/').unwrap();
    let uri = format!("{base}/{db_name}");
    let owner = PgPool::connect(&uri).await.unwrap();
    migrations::baseline().run(&owner).await.unwrap();
    let db = PgPoolOptions::new()
        .after_connect(|connection, _| {
            Box::pin(async move {
                sqlx::query("set role hub").execute(connection).await?;
                Ok(())
            })
        })
        .connect(&uri)
        .await
        .unwrap();
    (owner, db)
}

fn actor(id: &str, kind: &str) -> Actor {
    Actor {
        id: id.into(),
        kind: kind.into(),
        meta: None,
    }
}

async fn seed(owner: &PgPool) {
    sqlx::raw_sql(
        "select public.seed_instance('demo', 'Etc/UTC', 20, null, '{}');
         insert into graph.circle (id, home) values ('home', true), ('alpha', false), ('beta', false);
         insert into graph.circle_parent (child, parent) values ('alpha', 'home'), ('beta', 'home');
         insert into graph.circle_member (circle, principal) values
             ('alpha', 'user:alice'), ('beta', 'user:bob'), ('alpha', 'user:carol');
         select set_config('hub.actor', 'fixture', true), set_config('hub.actor_kind', 'seed', true);
         insert into public.tickets (code, summary, project, legacy_id) values ('1', 'Fixture issue', 'demo', 'WID-1');
         update graph.node set circle_labels=array['alpha'], writer_circle='alpha'
           where kind='ticket' or (kind,key)=('project','demo');"
    ).execute(owner).await.unwrap();
}

async fn edge_total(db: &PgPool, label: &str) -> i64 {
    use crate::{app, callers, tx};
    use axum::{
        body::{Body, to_bytes},
        http::{Request, StatusCode},
    };
    use tower::ServiceExt;
    let secret = "synthetic-hub-web-sprint-test-fixture";
    let router = app(
        db.clone(),
        callers::Callers::from_set(callers::CallerSet::new([("hub-web", secret)]).unwrap()),
    );
    let response = router
        .oneshot(
            Request::builder()
                .uri(format!("/api/property-graph?kind=edge&label={label}"))
                .header("authorization", format!("Bearer {secret}"))
                .header(callers::CALLER_HEADER, "hub-web")
                .header(tx::ACTOR_HEADER, "user:alice")
                .header(tx::ACTOR_KIND_HEADER, "human")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let body = to_bytes(response.into_body(), 1 << 20).await.unwrap();
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    serde_json::from_slice::<Value>(&body).unwrap()["total"]
        .as_i64()
        .unwrap()
}

#[tokio::test]
#[ignore = "needs a fresh PostgreSQL resource and HUB_TEST_DB_URI"]
async fn jira_sprint_sync_requires_both_circle_and_jira_access() {
    let (owner, db) = fresh("write").await;
    seed(&owner).await;

    let service = actor("service:jira-sprints", "service:jira-sprints");
    let mut batch = tx::begin(&db, &service).await.unwrap();
    let declared: bool =
        sqlx::query_scalar("select sync.configure_jira_sprint_source($1, $2, $3, $4)")
            .bind(SITE)
            .bind(&[11_i64][..])
            .bind(&["demo/WID"][..])
            .bind("alpha")
            .fetch_one(&mut *batch)
            .await
            .unwrap();
    assert!(declared);
    batch.commit().await.unwrap();

    let fixture = json!({
        "boards":[{"id":11,"name":"Fixture board"}],
        "sprints":[{"id":21,"name":"Fixture sprint", "state":"active"},
                   {"id":22,"name":"Second sprint","state":"future"}],
        "visibility":[{"board_id":11,"sprint_id":21},{"board_id":11,"sprint_id":22}],
        "members":[{"sprint_id":21,"issue_id":"101","issue_key":"WID-1","project":"demo"}],
    });
    let mut batch = tx::begin(&db, &service).await.unwrap();
    let query = "select sync.apply_jira_sprint_snapshot($1, $2, $3)";
    let time: chrono::DateTime<chrono::Utc> = sqlx::query_scalar("select clock_timestamp()")
        .fetch_one(&mut *batch)
        .await
        .unwrap();
    async fn apply(
        batch: &mut sqlx::PgConnection,
        query: &str,
        time: chrono::DateTime<chrono::Utc>,
        fixture: &Value,
    ) -> bool {
        sqlx::query_scalar(sqlx::AssertSqlSafe(query))
            .bind(SITE)
            .bind(time)
            .bind(fixture)
            .fetch_one(batch)
            .await
            .unwrap()
    }
    assert!(apply(&mut batch, query, time, &fixture).await);
    assert!(!apply(&mut batch, query, time, &fixture).await);
    sqlx::query(
        "insert into sync.jira_sprint_proof(site,principal,kind,object_id,expires_at)
         select $1, principal, kind, object_id, now() + interval '5 minutes'
         from (values ('alice'), ('bob')) readers(principal)
         cross join (values ('board','11'), ('sprint','21'), ('sprint','22'), ('issue','101')) objects(kind,object_id)",
    )
    .bind(SITE)
    .execute(&mut *batch)
    .await
    .unwrap();
    batch.commit().await.unwrap();

    async fn visible(db: &PgPool, principal: &str) -> (i64, i64) {
        let mut reader = tx::begin_graph(db, &actor(principal, "human"))
            .await
            .unwrap();
        sqlx::query_as(
            "select (select count(*) from graph.node where kind in ('jira_board','jira_sprint')),
                    (select count(*) from graph.edge where rel='visible_on_board')",
        )
        .fetch_one(&mut *reader)
        .await
        .unwrap()
    }
    assert_eq!(visible(&db, "user:alice").await, (3, 2));
    assert_eq!(edge_total(&db, "visible_on_board").await, 2);
    assert_eq!(edge_total(&db, "participates_in_sprint").await, 1);
    async fn membership(db: &PgPool) -> Vec<(String, bool)> {
        let mut reader = tx::begin_graph(db, &actor("user:alice", "human"))
            .await
            .unwrap();
        sqlx::query_as(
            "select n.properties->>'sprint_id', e.valid_to is null
             from graph.edge e join graph.node n on (n.account,n.id) = (e.account,e.dst)
             where e.rel='in_sprint' order by e.created_at,e.id",
        )
        .fetch_all(&mut *reader)
        .await
        .unwrap()
    }
    assert_eq!(membership(&db).await, [("21".into(), true)]);

    let mut second = fixture.clone();
    second["members"][0]["sprint_id"] = json!(22);
    let mut batch = tx::begin(&db, &service).await.unwrap();
    let next_time = time + chrono::TimeDelta::seconds(1);
    assert!(apply(&mut batch, query, next_time, &second).await);
    assert!(!apply(&mut batch, query, time, &fixture).await);
    batch.commit().await.unwrap();
    assert_eq!(
        membership(&db).await,
        [("21".into(), false), ("22".into(), true)]
    );

    let mut partial = second;
    partial["boards"] = json!([]);
    let mut batch = tx::begin(&db, &service).await.unwrap();
    let invalid = sqlx::query_scalar::<_, bool>(query)
        .bind(SITE)
        .bind(next_time + chrono::TimeDelta::seconds(1))
        .bind(partial)
        .fetch_one(&mut *batch)
        .await
        .unwrap_err();
    assert!(invalid.to_string().contains("incomplete or out of scope"));
    batch.rollback().await.unwrap();
    assert_eq!(
        membership(&db).await,
        [("21".into(), false), ("22".into(), true)]
    );
    sqlx::query(
        "delete from sync.jira_sprint_proof where site=$1 and principal='alice' and kind='issue'",
    )
    .bind(SITE)
    .execute(&owner)
    .await
    .unwrap();
    assert!(membership(&db).await.is_empty());
    assert_eq!(edge_total(&db, "in_sprint").await, 0);
    assert_eq!(edge_total(&db, "participates_in_sprint").await, 0);
    assert_eq!(visible(&db, "user:alice").await, (3, 2));
    assert_eq!(visible(&db, "user:bob").await, (0, 0));
    assert_eq!(visible(&db, "user:carol").await, (0, 0));
    sqlx::query("delete from sync.jira_sprint_proof where site=$1 and principal='alice'")
        .bind(SITE)
        .execute(&owner)
        .await
        .unwrap();
    assert_eq!(visible(&db, "user:alice").await, (0, 0));
}

#[tokio::test]
#[ignore = "needs a fresh PostgreSQL resource and HUB_TEST_DB_URI"]
async fn jira_sprint_source_access_requires_fresh_proof_for_each_fact() {
    let (owner, _) = fresh("proof").await;
    sqlx::raw_sql(include_str!("../tests/jira_sprint_source_access.sql"))
        .execute(&owner)
        .await
        .unwrap();
}

#[tokio::test]
#[ignore = "needs a fresh PostgreSQL resource and HUB_TEST_DB_URI"]
async fn jira_sprint_sync_worker_reconciles_source_and_revokes_reader_independently() {
    use super::{Config, ReadOnlyJira, Reader, reconcile};
    use axum::{
        Json, Router,
        extract::{Request, State},
        http::{Method, StatusCode},
        response::IntoResponse,
        routing::post,
    };
    use std::{
        collections::BTreeMap,
        sync::{
            Arc,
            atomic::{AtomicU8, Ordering},
        },
    };

    async fn jira(State(phase): State<Arc<AtomicU8>>, request: Request) -> impl IntoResponse {
        assert_eq!(request.method(), Method::GET);
        let bearer = request.headers()["authorization"].to_str().unwrap();
        assert!(matches!(
            bearer,
            "Bearer fixture-service" | "Bearer fixture-delegated"
        ));
        let phase = phase.load(Ordering::SeqCst);
        let data = match request.uri().path() {
            "/rest/api/3/myself" if bearer == "Bearer fixture-delegated" && phase != 2 => {
                json!({"accountId":"fixture-alice","active":true})
            }
            "/rest/api/3/myself" => return StatusCode::FORBIDDEN.into_response(),
            "/rest/agile/1.0/board/11" => json!({"id":11,"name":"Fixture Board"}),
            "/rest/agile/1.0/board/11/sprint" => json!({
                "values":[{"id":21,"name":"Fixture Sprint","state":"active"}],
                "startAt":0,"isLast":true
            }),
            "/rest/software/1.0/sprint/21/issue"
                if bearer == "Bearer fixture-service" && matches!(phase, 1 | 2) =>
            {
                return StatusCode::FORBIDDEN.into_response();
            }
            "/rest/software/1.0/sprint/21/issue" if phase >= 3 => {
                json!({"issues":[],"isLast":true})
            }
            "/rest/software/1.0/sprint/21/issue" => {
                json!({"issues":[{"id":"101","key":"WID-1"}],"isLast":true})
            }
            "/rest/api/3/search/jql" if bearer == "Bearer fixture-delegated" && phase == 3 => {
                json!({"issues":[{"id":"101","key":"WID-1"}],"isLast":true})
            }
            "/rest/api/3/search/jql" if bearer == "Bearer fixture-delegated" && phase == 4 => {
                json!({"issues":[],"isLast":true})
            }
            _ => panic!("unexpected Jira fixture path"),
        };
        Json(data).into_response()
    }

    let (owner, db) = fresh("worker").await;
    seed(&owner).await;
    let phase = Arc::new(AtomicU8::new(0));
    let router = Router::new()
        .route("/oauth/token", post(|| async {
            Json(json!({"access_token":"fixture-service","token_type":"Bearer","expires_in":120}))
        }))
        .fallback(jira)
        .with_state(phase.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let endpoint = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    let path = std::env::temp_dir().join(format!("sprint-worker-fixtures-{}", std::process::id()));
    std::fs::create_dir(&path).unwrap();
    let service_file = path.join("service.json");
    let delegated_file = path.join("reader");
    std::fs::write(
        &service_file,
        r#"{"client_id":"test-id","client_secret":"example"}"#,
    )
    .unwrap();
    std::fs::write(&delegated_file, "fixture-delegated").unwrap();

    let config = Config {
        bind: "127.0.0.1:0".parse().unwrap(),
        signing_keys: Vec::new(),
        site: SITE.into(),
        board_id: 11,
        circle: "alpha".into(),
        projects: BTreeMap::from([("WID".into(), "demo".into())]),
        service_credentials_file: service_file.clone(),
        readers: vec![Reader {
            principal: "alice".into(),
            jira_account_id: "fixture-alice".into(),
            token_file: delegated_file,
        }],
    };
    let source =
        ReadOnlyJira::with_endpoints(&service_file, base.clone(), format!("{base}/oauth/token"))
            .unwrap();
    config.configure(&db).await.unwrap();

    async fn edge(db: &PgPool) -> Option<String> {
        let mut reader = tx::begin_graph(db, &actor("user:alice", "human"))
            .await
            .unwrap();
        sqlx::query_scalar(
            "select id::text from graph.edge where rel='in_sprint' and valid_to is null",
        )
        .fetch_optional(&mut *reader)
        .await
        .unwrap()
    }
    reconcile(&db, &config, &source).await.unwrap();
    let visible = edge(&db).await;
    assert!(visible.is_some());
    reconcile(&db, &config, &source).await.unwrap();
    assert_eq!(edge(&db).await, visible);

    phase.store(1, Ordering::SeqCst);
    assert!(reconcile(&db, &config, &source).await.is_err());
    assert_eq!(edge(&db).await, visible);
    phase.store(2, Ordering::SeqCst);
    assert!(reconcile(&db, &config, &source).await.is_err());
    assert_eq!(edge(&db).await, None);
    let stored: i64 = sqlx::query_scalar(
        "select count(*) from graph.edge where rel='in_sprint' and valid_to is null",
    )
    .fetch_one(&owner)
    .await
    .unwrap();
    assert_eq!(
        stored, 1,
        "an incomplete source snapshot cannot alter the graph"
    );

    phase.store(3, Ordering::SeqCst);
    reconcile(&db, &config, &source).await.unwrap();
    assert_eq!(edge(&db).await, None, "issue left the sprint");
    assert_eq!(
        edge_total(&db, "in_sprint").await,
        1,
        "authorized reader keeps history"
    );
    phase.store(4, Ordering::SeqCst);
    reconcile(&db, &config, &source).await.unwrap();
    assert_eq!(
        edge_total(&db, "in_sprint").await,
        0,
        "Jira revoked access to the historical issue"
    );

    endpoint.abort();
    std::fs::remove_dir_all(path).unwrap();
}
