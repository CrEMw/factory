use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};

use axum::{
    Json, Router,
    extract::{Request, State},
    http::{Method, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde_json::json;

use super::*;

#[derive(Default)]
struct Requests {
    token: AtomicUsize,
    rejected: AtomicBool,
    redirect: AtomicBool,
    reads: AtomicUsize,
    unexpected: AtomicUsize,
}

async fn token(State(requests): State<Arc<Requests>>) -> impl IntoResponse {
    let id = requests.token.fetch_add(1, Ordering::SeqCst) + 1;
    Json(json!({"access_token":format!("fixture-{id}"),"token_type":"Bearer","expires_in":120}))
}

async fn jira(State(requests): State<Arc<Requests>>, request: Request) -> Response {
    if request.method() != Method::GET {
        requests.unexpected.fetch_add(1, Ordering::SeqCst);
        return StatusCode::METHOD_NOT_ALLOWED.into_response();
    }
    let path = request.uri().path();
    if path == "/redirect-target" {
        requests.unexpected.fetch_add(1, Ordering::SeqCst);
        return StatusCode::BAD_REQUEST.into_response();
    }
    requests.reads.fetch_add(1, Ordering::SeqCst);
    if path == "/rest/agile/1.0/board/11" && !requests.rejected.swap(true, Ordering::SeqCst) {
        assert_eq!(request.headers()[header::AUTHORIZATION], "Bearer fixture-1");
        return StatusCode::UNAUTHORIZED.into_response();
    }
    assert_eq!(request.headers()[header::AUTHORIZATION], "Bearer fixture-2");
    let body = match path {
        "/rest/agile/1.0/board/11" => json!({"id":11,"name":"Fixture Board"}),
        "/rest/agile/1.0/board/11/sprint" => json!({
            "values":[{"id":21,"name":"Fixture Sprint","state":"active"}],
            "startAt":0,"isLast":true
        }),
        "/rest/software/1.0/sprint/21/issue" => {
            if requests.redirect.load(Ordering::SeqCst) {
                return (
                    StatusCode::TEMPORARY_REDIRECT,
                    [(header::LOCATION, "/redirect-target")],
                )
                    .into_response();
            }
            assert!(
                request
                    .uri()
                    .query()
                    .unwrap()
                    .contains("jql=project+in+%28FIX%29")
            );
            json!({"issues":[{"id":"41","key":"FIX-1"}],"isLast":true})
        }
        _ => {
            requests.unexpected.fetch_add(1, Ordering::SeqCst);
            return StatusCode::NOT_FOUND.into_response();
        }
    };
    Json(body).into_response()
}

#[tokio::test]
async fn service_account_sprint_reads_refresh_oauth_without_writes_or_redirects() {
    let requests = Arc::new(Requests::default());
    let app = Router::new()
        .route("/oauth/token", post(token))
        .fallback(jira)
        .with_state(requests.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let fixtures =
        std::env::temp_dir().join(format!("hub-jira-reads-fixture-{}", std::process::id()));
    std::fs::create_dir(&fixtures).unwrap();
    let credentials = fixtures.join("oauth.json");
    std::fs::write(
        &credentials,
        r#"{"client_id":"test-id","client_secret":"example"}"#,
    )
    .unwrap();
    let jira =
        ReadOnlyJira::with_endpoints(&credentials, base.clone(), format!("{base}/oauth/token"))
            .unwrap();
    let projects = BTreeMap::from([("FIX".to_owned(), "fixture".to_owned())]);

    let snapshot = jira.fetch(&[11], &projects).await.unwrap();
    assert_eq!(snapshot.boards[0].id, 11);
    assert_eq!(snapshot.sprints[&21].state, SprintState::Active);
    assert_eq!(snapshot.visibility[0].board_id, 11);
    assert_eq!(snapshot.members[0].issue_id, "41");
    assert_eq!(snapshot.members[0].project, "fixture");
    assert_eq!(requests.token.load(Ordering::SeqCst), 2);

    requests.redirect.store(true, Ordering::SeqCst);
    assert!(jira.fetch(&[11], &projects).await.is_err());
    assert_eq!(requests.reads.load(Ordering::SeqCst), 7);
    assert_eq!(requests.unexpected.load(Ordering::SeqCst), 0);

    std::fs::remove_dir_all(fixtures).unwrap();
    server.abort();
}

#[tokio::test]
async fn delegated_sprint_reads_pin_and_verify_the_source_principal() {
    async fn myself(headers: axum::http::HeaderMap) -> impl IntoResponse {
        let body = match headers[header::AUTHORIZATION].to_str().unwrap() {
            "Bearer fixture-alice" => json!({"accountId":"jira-alice","active":true}),
            "Bearer fixture-bob" => json!({"accountId":"jira-bob","active":true}),
            "Bearer fixture-inactive" => json!({"accountId":"jira-alice","active":false}),
            _ => panic!("unexpected principal fixture"),
        };
        Json(body)
    }

    let app = Router::new().route("/rest/api/3/myself", get(myself));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let fixtures =
        std::env::temp_dir().join(format!("hub-jira-actor-fixture-{}", std::process::id()));
    std::fs::create_dir(&fixtures).unwrap();
    let token_file = fixtures.join("token");
    let jira_for_token = |token| {
        std::fs::write(&token_file, token).unwrap();
        let mut jira = ReadOnlyJira::delegated("abcd", &token_file).unwrap();
        jira.api_base = base.clone();
        jira
    };

    let alice = jira_for_token("fixture-alice\n");
    alice.verify_reader("jira-alice").await.unwrap();
    let bob = jira_for_token("fixture-bob\n");
    assert!(bob.verify_reader("jira-alice").await.is_err());
    alice.verify_reader("jira-alice").await.unwrap();
    let inactive = jira_for_token("fixture-inactive\n");
    assert!(inactive.verify_reader("jira-alice").await.is_err());

    std::fs::remove_dir_all(fixtures).unwrap();
    server.abort();
}
