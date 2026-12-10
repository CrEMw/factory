use std::sync::{
    Arc,
    atomic::{AtomicU8, Ordering},
};

use axum::{
    Json, Router,
    body::Body,
    extract::{Query, State},
    http::{Request, StatusCode, Uri},
    response::{IntoResponse, Response},
    routing::get,
};
use serde_json::{Value, json};
use tower::ServiceExt;

use super::*;
use crate::{callers, pg_tests::legacy_app, ticket_seed};

const SITE: &str = "0f1e2d3c-0000-4000-8000-000000000001";
const WEB: &str = "web-sprint-fixture-secret-synthetic-material";
const MEETING: &str = "meeting-sprint-fixture-secret-synthetic-material";

fn sprint(id: i64, state: &str) -> Value {
    json!({
        "id": id, "name": format!("Example sprint {id}"), "state": state,
        "goal": "Example goal", "originBoardId": 11,
        "startDate": "2026-01-02T09:00:00.000Z", "endDate": "2026-01-09T09:00:00.000Z",
        "completeDate": (state == "closed").then_some("2026-01-09T11:00:00.000Z"),
        "activatedDate": (state != "future").then_some("2026-01-02T10:00:00.000Z")
    })
}

async fn source(
    State(phase): State<Arc<AtomicU8>>,
    Query(query): Query<BTreeMap<String, String>>,
    uri: Uri,
) -> Response {
    let phase = phase.load(Ordering::SeqCst);
    let response = match uri.path() {
        "/rest/agile/1.0/board/11" => json!({"id":11,"name":"Example Board"}),
        "/rest/agile/1.0/board/12" => json!({"id":12,"name":"Example Shared Board"}),
        "/rest/agile/1.0/board/11/sprint" => match query["startAt"].as_str() {
            "0" => json!({"startAt":0,"isLast":false,"values":[sprint(21,"active")]}),
            "1" => json!({"startAt":1,"isLast":true,"values":[sprint(22,"closed")]}),
            _ => panic!("unexpected board page"),
        },
        "/rest/agile/1.0/board/12/sprint" => {
            json!({"startAt":0,"isLast":true,"values":[sprint(21,"active"),sprint(23,"future")]})
        }
        "/rest/software/1.0/sprint/21/issue" => {
            assert_eq!(query["jql"], "project in (SYN)");
            assert_eq!(query["fields"], "project");
            match query.get("nextPageToken").map(String::as_str) {
                None => json!({"isLast":false,"nextPageToken":"cursor+/=","issues":[]}),
                Some("cursor+/=") if matches!(phase, 0 | 3) => json!({
                    "isLast":true,"issues":[{"id":"301","key":"SYN-1"},{"id":"399","key":"OUT-2"}]
                }),
                Some("cursor+/=") => json!({"isLast":true,"issues":[]}),
                _ => panic!("incorrectly encoded cursor"),
            }
        }
        "/rest/software/1.0/sprint/22/issue" => {
            if phase == 2 {
                return StatusCode::FORBIDDEN.into_response();
            }
            json!({"isLast":true,"issues":[{"id":"302","key":"SYN-2"}]})
        }
        "/rest/software/1.0/sprint/23/issue" => json!({"isLast":true,"issues": if phase == 1 {
            json!([{"id":"301","key":"SYN-1"}])
        } else {
            json!([])
        }}),
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    Json(response).into_response()
}

async fn request(hub: &Router, path: &str, user: &str, body: Option<Value>) -> (StatusCode, Value) {
    let caller = if body.is_some() {
        "hub-meetings"
    } else {
        "hub-web"
    };
    let mut request = Request::builder()
        .uri(path)
        .header(callers::CALLER_HEADER, caller)
        .header("content-type", "application/json")
        .header(
            "authorization",
            format!("Bearer {}", if body.is_some() { MEETING } else { WEB }),
        );
    let body = if let Some(body) = body {
        request = request.method("PUT");
        Body::from(body.to_string())
    } else {
        request = request
            .header(tx::ACTOR_KIND_HEADER, "human")
            .header(tx::ACTOR_HEADER, format!("user:{user}"));
        Body::empty()
    };
    let response = hub
        .clone()
        .oneshot(request.body(body).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .unwrap();
    (status, serde_json::from_slice(&body).unwrap_or_default())
}

async fn graph(hub: &Router, query: &str) -> Vec<Value> {
    let (status, result) = request(
        hub,
        &format!("/api/property-graph?{query}"),
        "sprint-reader",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{result}");
    result["items"].as_array().unwrap().clone()
}

async fn direct_counts(db: &PgPool, reader: &str) -> (i64, i64, i64, i64) {
    let actor = Actor {
        id: format!("user:{reader}"),
        kind: "human".into(),
        meta: None,
    };
    let mut tx = tx::begin(db, &actor).await.unwrap();
    let counts = sqlx::query_as(
        "select (select count(*) from graph.node where kind in ('jira_sprint','jira_board')),
            (select count(*) from sync.jira_board_sprint),
            (select count(*) from sync.jira_sprint_member),
            (select count(*) from sync.jira_sprint_issue)",
    )
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();
    counts
}

#[tokio::test]
#[ignore = "needs HUB_TEST_DB_URI: sh tools/test-graph-pg.sh"]
async fn jira_sprint_graph_reconciles_source_membership() {
    let db = crate::pg_tests::db().await;
    if cfg!(chain)
        && !sqlx::query_scalar::<_, bool>(
            "select to_regclass('sync.jira_board_sprint') is not null",
        )
        .fetch_one(&db)
        .await
        .unwrap()
    {
        return;
    }
    ticket_seed::seed(
        &db,
        &[(
            "sprint-fixture.jsonl".into(),
            [
                r#"{"legacy_id":"SYN-1","project":"sprint-fixture","summary":"Moved ticket"}"#,
                r#"{"legacy_id":"SYN-2","project":"sprint-fixture","summary":"Completed ticket"}"#,
            ]
            .join("\n"),
        )],
    )
    .await
    .unwrap();
    let callers = callers::CallerSet::new([("hub-web", WEB), ("hub-meetings", MEETING)]).unwrap();
    let hub = legacy_app(db.clone(), callers::Callers::from_set(callers));

    let phase = Arc::new(AtomicU8::new(0));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let api = Router::new()
        .fallback(get(source))
        .with_state(phase.clone());
    let server = tokio::spawn(async move { axum::serve(listener, api).await.unwrap() });
    let config = crate::tracker::tests::TOML.replace(
        "[[project]]\nhub = \"widgets\"\njira = \"WID\"",
        "sprint_boards = [11, 12]\nsprint_readers = [\"sprint-reader\", \"meeting-unlisted\"]\n\n[[project]]\nhub = \"sprint-fixture\"\njira = \"SYN\"",
    );
    assert!(
        Config::parse(&config.replace(
            "sprint_readers = [\"sprint-reader\", \"meeting-unlisted\"]",
            ""
        ))
        .is_err()
    );
    let mut config = Config::parse(&config).unwrap();
    config.api_base = format!("http://{address}");
    let tracker = Tracker::new(config, "demo").unwrap();
    *tracker.token.lock().unwrap() = Some("fixture".into());
    let snapshot = fetch(&tracker).await.unwrap();
    let first = "2026-01-03T00:00:00Z".parse().unwrap();
    assert!(apply(&db, SITE, first, &snapshot).await.unwrap());
    assert!(!apply(&db, SITE, first, &snapshot).await.unwrap());
    assert_eq!(direct_counts(&db, "sprint-reader").await, (0, 0, 0, 0));
    assert!(graph(&hub, "label=jira_sprint").await.is_empty());
    sync_readers(&db, Some(&tracker.cfg)).await.unwrap();
    assert_eq!(direct_counts(&db, "sprint-reader").await, (5, 4, 2, 2));
    assert_eq!(direct_counts(&db, "outsider").await, (0, 0, 0, 0));
    for label in [
        "label=jira_board",
        "label=jira_sprint",
        "kind=edge&label=in_sprint",
        "kind=edge&label=visible_on_board",
        "kind=edge&label=participates_in_sprint",
    ] {
        let (status, hidden) = request(
            &hub,
            &format!("/api/property-graph?{label}"),
            "outsider",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(hidden["total"], 0);
    }

    let nodes = graph(&hub, "label=jira_sprint").await;
    assert_eq!(nodes.len(), 3);
    let node = |source_id: &str| {
        nodes
            .iter()
            .find(|row| row["properties"]["sprint_id"] == source_id)
            .unwrap()
    };
    assert_eq!(node("21")["properties"]["state"], "active");
    assert_eq!(
        node("21")["properties"]["activated_date"],
        "2026-01-02T10:00:00Z"
    );
    assert_eq!(node("22")["properties"]["state"], "closed");
    assert_eq!(
        node("22")["properties"]["complete_date"],
        "2026-01-09T11:00:00Z"
    );
    assert_eq!(node("23")["properties"]["state"], "future");
    let boards = graph(&hub, "kind=edge&label=visible_on_board").await;
    let shared: BTreeSet<_> = boards
        .iter()
        .filter(|row| row["from"] == node("21")["id"])
        .map(|row| row["to"].as_str().unwrap())
        .collect();
    assert_eq!(shared.len(), 2);
    let before = graph(&hub, "kind=edge&label=in_sprint").await;
    assert_eq!(before.len(), 2);

    let meeting = json!({
        "series_title":"Sprint sessions","title":"Review and planning","starts_at":"2026-01-03T00:00:00Z",
        "readers":["sprint-reader","outsider"],"captures":[],"ticket_links":[],
        "properties":[{"key":"jira_sprints","value":[
            {"site":SITE,"id":22,"role":"review"},{"site":SITE,"id":23,"role":"planning"},
            {"site":"00000000-0000-4000-8000-000000000002","id":22,"role":"review"},
            {"site":SITE,"id":22,"role":"inferred"}
        ]}]
    });
    let path = "/api/meetings/synthetic-sprints/fixture";
    assert_eq!(
        request(&hub, path, "", Some(meeting)).await.0,
        StatusCode::OK
    );
    let planning = graph(&hub, "kind=edge&label=plans_sprint").await;
    let review = graph(&hub, "kind=edge&label=reviews_sprint").await;
    assert_eq!(planning.len(), 1);
    assert_eq!(planning[0]["to"], node("23")["id"]);
    assert_eq!(review.len(), 1);
    assert_eq!(review[0]["to"], node("22")["id"]);
    assert_eq!(
        request(
            &hub,
            "/api/property-graph?kind=edge&label=reviews_sprint",
            "outsider",
            None
        )
        .await
        .1["total"],
        0
    );

    phase.store(2, Ordering::SeqCst);
    assert!(reconcile(&tracker, &db).await.is_err());
    assert_eq!(graph(&hub, "kind=edge&label=in_sprint").await, before);
    phase.store(1, Ordering::SeqCst);
    let moved = fetch(&tracker).await.unwrap();
    let second = "2026-01-04T00:00:00Z".parse().unwrap();
    assert!(apply(&db, SITE, second, &moved).await.unwrap());
    assert!(!apply(&db, SITE, first, &snapshot).await.unwrap());
    let after = graph(&hub, "kind=edge&label=in_sprint").await;
    let old = before
        .iter()
        .find(|row| row["to"] == node("21")["id"])
        .unwrap();
    let previous = after
        .iter()
        .find(|row| row["to"] == node("21")["id"])
        .unwrap();
    let current = after
        .iter()
        .find(|row| row["to"] == node("23")["id"])
        .unwrap();
    assert_eq!(previous["id"], old["id"]);
    assert_eq!(previous["from"], current["from"]);
    assert_eq!(previous["properties"]["jira_issue_id"], "301");
    assert!(previous["properties"]["last_observed_at"].is_string());
    assert!(current["properties"]["last_observed_at"].is_null());
    assert_eq!(
        graph(&hub, "kind=edge&label=participates_in_sprint")
            .await
            .len(),
        3
    );
    assert!(!apply(&db, SITE, second, &moved).await.unwrap());
    assert_eq!(graph(&hub, "kind=edge&label=in_sprint").await, after);

    phase.store(3, Ordering::SeqCst);
    let returned = fetch(&tracker).await.unwrap();
    let third = "2026-01-05T00:00:00Z".parse().unwrap();
    assert!(apply(&db, SITE, third, &returned).await.unwrap());
    let history = graph(&hub, "kind=edge&label=in_sprint").await;
    assert_eq!(history.len(), 4);
    assert_eq!(
        history
            .iter()
            .filter(|row| row["to"] == node("21")["id"])
            .count(),
        2
    );

    let other_site = "00000000-0000-4000-8000-000000000002";
    assert!(apply(&db, other_site, third, &snapshot).await.unwrap());
    assert_eq!(graph(&hub, "label=jira_sprint").await.len(), 3);
    assert_eq!(graph(&hub, "kind=edge&label=in_sprint").await, history);
    assert_eq!(graph(&hub, "kind=edge&label=reviews_sprint").await.len(), 1);
    let mut scope = tracker.cfg.clone();
    scope.sprint_boards = vec![12];
    sync_readers(&db, Some(&scope)).await.unwrap();
    assert_eq!(direct_counts(&db, "sprint-reader").await, (3, 2, 3, 1));
    assert!(
        graph(&hub, "kind=edge&label=reviews_sprint")
            .await
            .is_empty()
    );
    scope.projects[0].jira = "OTHER".into();
    sync_readers(&db, Some(&scope)).await.unwrap();
    assert_eq!(direct_counts(&db, "sprint-reader").await, (3, 2, 0, 0));
    scope = tracker.cfg.clone();
    scope.cloud_id = other_site.into();
    sync_readers(&db, Some(&scope)).await.unwrap();
    let switched = graph(&hub, "label=jira_sprint").await;
    assert_eq!(switched.len(), 3);
    assert!(
        switched
            .iter()
            .all(|row| row["properties"]["site"] == other_site)
    );
    assert!(graph(&hub, "kind=edge&label=in_sprint").await.is_empty());
    assert_eq!(graph(&hub, "kind=edge&label=reviews_sprint").await.len(), 1);

    let actor = Actor {
        id: "user:sprint-reader".into(),
        kind: "agent".into(),
        meta: None,
    };
    let mut unauthorized = tx::begin(&db, &actor).await.unwrap();
    let result =
        sqlx::query("insert into graph.node (kind, key) values ('jira_sprint', 'abc/989')")
            .execute(&mut *unauthorized)
            .await
            .unwrap_err();
    assert_eq!(
        result.as_database_error().unwrap().code().as_deref(),
        Some("42501")
    );
    unauthorized.rollback().await.unwrap();

    // Disable the whole tracker as well as a changed reader list.
    scope.sprint_readers = vec!["outsider".into()];
    sync_readers(&db, Some(&scope)).await.unwrap();
    assert_eq!(direct_counts(&db, "sprint-reader").await, (0, 0, 0, 0));
    assert_eq!(direct_counts(&db, "outsider").await, (5, 4, 2, 0));
    assert!(
        crate::tracker::start(&db, None, "demo")
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(direct_counts(&db, "outsider").await, (0, 0, 0, 0));

    server.abort();
}
