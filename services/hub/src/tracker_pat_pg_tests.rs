use super::{tests::polling_toml, *};
use axum::{
    Json, Router,
    body::to_bytes,
    extract::{Request, State},
    response::{IntoResponse, Response},
};
use base64::engine::general_purpose::STANDARD;

const PROJECT: &str = "trk-personal-pat";
const ISSUE_KEY: &str = "WID-841";
const ISSUE_ID: &str = "10841";

struct FakeJira {
    issue: Value,
    calls: Vec<(&'static str, &'static str)>,
}

async fn jira(State(fake): State<Arc<Mutex<FakeJira>>>, request: Request) -> Response {
    let (parts, body) = request.into_parts();
    let authorization = parts.headers.get(AUTHORIZATION);
    let actor = [
        ("poll", "poll@example.test:read-example"),
        ("alice", "alice@example.test:alice-example"),
        ("bob", "bob@example.test:bob-example"),
    ]
    .into_iter()
    .find_map(|(actor, credential)| {
        let expected = format!("Basic {}", STANDARD.encode(credential));
        authorization
            .is_some_and(|header| header == &expected)
            .then_some(actor)
    })
    .expect("request must use a configured test PAT");
    let body = to_bytes(body, 16_384).await.unwrap();
    let mut fake = fake.lock().unwrap();
    match (parts.method, parts.uri.path()) {
        (Method::POST, "/rest/api/3/search/jql") => {
            let body: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(body["jql"], "project = WID ORDER BY key ASC");
            fake.calls.push((actor, "scan"));
            Json(json!({"issues": [&fake.issue], "isLast": true})).into_response()
        }
        (Method::GET, "/rest/api/3/issue/10841" | "/rest/api/3/issue/WID-841") => {
            fake.calls.push((actor, "read"));
            Json(fake.issue.clone()).into_response()
        }
        (Method::PUT, "/rest/api/3/issue/10841") => {
            let body: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(body, json!({"fields": {"summary": "Alice title"}}));
            fake.calls.push((actor, "edit"));
            fake.issue["fields"]["summary"] = body["fields"]["summary"].clone();
            StatusCode::NO_CONTENT.into_response()
        }
        (Method::GET, "/rest/api/3/issue/10841/transitions") => {
            fake.calls.push((actor, "list transitions"));
            Json(json!({"transitions": [{"id": "21", "to": {"name": "In Progress"}}]}))
                .into_response()
        }
        (Method::POST, "/rest/api/3/issue/10841/transitions") => {
            let body: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(body, json!({"transition": {"id": "21"}}));
            fake.calls.push((actor, "transition"));
            fake.issue["fields"]["status"]["name"] = json!("In Progress");
            StatusCode::NO_CONTENT.into_response()
        }
        _ => panic!("unexpected Jira PAT test route"),
    }
}

#[tokio::test]
#[ignore = "needs HUB_TEST_DB_URI: sh tools/test-graph-pg.sh"]
async fn personal_pat_writes_retain_actor_order_and_retry_a_missing_token() {
    let db = crate::pg_tests::db().await;
    let fake = Arc::new(Mutex::new(FakeJira {
        issue: json!({"key": ISSUE_KEY, "id": ISSUE_ID, "fields": {
            "summary": "Jira title", "status": {"name": "To Do"}, "labels": [],
            "issuelinks": [], "updated": "2030-01-01T00:00:00.000+0000", "project": {"key": "WID"}
        }}),
        calls: Vec::new(),
    }));
    let app = Router::new().fallback(jira).with_state(fake.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let api_base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let path =
        std::env::temp_dir().join(format!("factory-pat-pg-test-{}.json", std::process::id()));
    std::fs::write(
        &path,
        br#"{
          "poll": {"email":"poll@example.test","token":"read-example"},
          "users": {
            "user:pat-alice": {"email":"alice@example.test","token":"alice-example"},
            "user:pat-bob": {"email":"bob@example.test","token":"bob-example"}
          }
        }"#,
    )
    .unwrap();
    let text = polling_toml(path.to_str().unwrap())
        .replace("hub = \"widgets\"", &format!("hub = \"{PROJECT}\""))
        .replace(
            "interval_seconds = 300",
            "interval_seconds = 300\nauth = \"pat\"\npersonal_writes = true",
        );
    let mut cfg = Config::parse(&text).unwrap();
    cfg.api_base = api_base;
    let mut tracker = Tracker::new(cfg, "demo").unwrap();
    tracker.pat_writes = true;
    tracker_pat_outbox::set_projects(&db, &[PROJECT.to_owned()])
        .await
        .unwrap();

    // Concurrent tracker tests may briefly hold the shared advisory lock.
    tokio::time::timeout(Duration::from_secs(5), async {
        while !tracker.poll_ready.load(Ordering::Relaxed) {
            tracker.round(&db).await.unwrap();
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("initial Jira PAT scan completed");
    let (seq, summary, legacy_id, jira_id): (i64, String, String, String) = sqlx::query_as(
        "select seq, summary, legacy_id, jira_issue_id from public.tickets where project = $1",
    )
    .bind(PROJECT)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(summary, "Jira title");
    assert_eq!(legacy_id, ISSUE_KEY);
    assert_eq!(jira_id, ISSUE_ID);
    assert_eq!(fake.lock().unwrap().calls, [("poll", "scan")]);

    for (actor, sql, value) in [
        (
            "user:pat-alice",
            "update public.tickets set summary = $2 where seq = $1",
            "Alice title",
        ),
        (
            "user:pat-bob",
            "update public.tickets set status = $2 where seq = $1",
            "doing",
        ),
        (
            "user:pat-carol",
            "update public.tickets set summary = $2 where seq = $1",
            "Carol title",
        ),
    ] {
        let mut tx = begin(&db, actor, "human").await.unwrap();
        sqlx::query(sql)
            .bind(seq)
            .bind(value)
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
    }

    let pending = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            tracker.round(&db).await.unwrap();
            let rows: Vec<(String, String, i32, Option<String>)> = sqlx::query_as(
                "select j.actor, j.field, p.attempts, p.last_error \
                from sync.jira_pat_pending p join public.ticket_change j on j.id = p.change_id \
                where p.ticket_seq = $1 order by p.change_id",
            )
            .bind(seq)
            .fetch_all(&db)
            .await
            .unwrap();
            if rows.iter().any(|row| row.2 > 0) || rows.is_empty() {
                break rows;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("Jira PAT writes processed");
    assert_eq!(
        pending,
        [(
            "user:pat-carol".to_owned(),
            "summary".to_owned(),
            1,
            Some("no Jira PAT for the Hub author".to_owned()),
        )]
    );
    {
        let fake = fake.lock().unwrap();
        assert_eq!(
            fake.calls,
            [
                ("poll", "scan"),
                ("alice", "read"),
                ("alice", "edit"),
                ("poll", "read"),
                ("bob", "read"),
                ("bob", "list transitions"),
                ("bob", "transition"),
                ("poll", "read"),
            ],
        );
        assert_eq!(fake.issue["fields"]["summary"], "Alice title");
        assert_eq!(fake.issue["fields"]["status"]["name"], "In Progress");
    }
    let summary: String = sqlx::query_scalar("select summary from public.tickets where seq = $1")
        .bind(seq)
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(summary, "Carol title");

    server.abort();
    std::fs::remove_file(path).unwrap();
}
