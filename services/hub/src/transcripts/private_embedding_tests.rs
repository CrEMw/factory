use axum::{
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use tower::ServiceExt;

use crate::{callers, tx};

async fn stored_capture(
    db: &PgPool,
    actor_id: &str,
    actor_kind: &str,
    capture: i64,
) -> Option<(Option<Vec<f32>>, Value)> {
    let actor = tx::Actor {
        id: actor_id.into(),
        kind: actor_kind.into(),
        meta: None,
    };
    let mut tx = tx::begin(db, &actor).await.unwrap();
    let row =
        sqlx::query_as("select embedding,segments from graph.meeting_capture where node_id = $1")
            .bind(capture)
            .fetch_optional(&mut *tx)
            .await
            .unwrap();
    tx.commit().await.unwrap();
    row
}

#[tokio::test]
#[ignore = "needs HUB_TEST_DB_URI: sh tools/test-graph-pg.sh"]
async fn private_embedding_only_updates_the_owners_unchanged_capture() {
    const SERIES: &str = "/api/meeting-series/private-vectors-fixture";
    const OCCURRENCE: &str = "/api/meetings/private-vectors-fixture/occurrence";
    const PRIVATE: &str = "/api/meetings/private-vectors-fixture/occurrence/private-transcripts";
    const DETAIL: &str = "/api/meetings/private-vectors-fixture/occurrence?includeTranscript=true";
    const AUTHOR: &str = "private-vectors-author";
    const COLLEAGUE: &str = "private-vectors-colleague";
    const WEB: &str = "synthetic-private-vector-web-caller";
    const WORKER: &str = "synthetic-private-vector-worker-caller";

    let db = crate::pg_tests::db().await;
    crate::ticket_seed::seed(
        &db,
        &[(
            "private-vectors.jsonl".into(),
            r#"{"legacy_id":"PV-VECTORS","project":"private-vectors","summary":"Synthetic evidence"}"#.into(),
        )],
    )
    .await
    .unwrap();
    let callers = callers::CallerSet::new([("hub-web", WEB), ("hub-meetings", WORKER)]).unwrap();
    let app = crate::pg_tests::legacy_app(db.clone(), callers::Callers::from_set(callers));
    let call = |method, path: &str, user: Option<&str>, body: Value| {
        let (caller, secret) = if user.is_some() {
            ("hub-web", WEB)
        } else {
            ("hub-meetings", WORKER)
        };
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header("content-type", "application/json")
            .header(callers::CALLER_HEADER, caller)
            .header("authorization", format!("Bearer {secret}"));
        if let Some(user) = user {
            request = request
                .header(tx::ACTOR_KIND_HEADER, "agent")
                .header(tx::ACTOR_HEADER, format!("user:{user}"));
        }
        let request = request.body(Body::from(body.to_string())).unwrap();
        let app = app.clone();
        async move {
            let response = app.oneshot(request).await.unwrap();
            let status = response.status();
            let bytes = to_bytes(response.into_body(), 1 << 20).await.unwrap();
            (
                status,
                serde_json::from_slice::<Value>(&bytes).unwrap_or_default(),
            )
        }
    };

    let registration = json!({
        "title":"Synthetic series", "readers":[AUTHOR,COLLEAGUE],
        "binding":{"organizer_id":"fixture","online_meeting_id":"fixture","calendar_series_id":"fixture"}
    });
    assert_eq!(
        call("PUT", SERIES, None, registration).await.0,
        StatusCode::OK
    );
    let shared = json!({
        "series_revision":1,"title":"Synthetic meeting","starts_at":"2026-01-05T13:00:00Z",
        "properties":[{"key":"team_summary","value":"Only the shared meeting"}],
        "captures":[{"source":"teams","external_id":"team","segments":[{
            "start_ms":0,"end_ms":10,"text":"Shared cue"
        }]}], "ticket_links":[]
    });
    assert_eq!(
        call("PUT", OCCURRENCE, None, shared).await.0,
        StatusCode::OK
    );
    let texts = ["Private \"quoted\" cue", "Private cue\nwith a newline"];
    let private = json!({
        "external_id":"synthetic-private-transcript",
        "segments":[{"start_ms":20,"end_ms":30,"speaker":"Synthetic","text":texts[0]},
                    {"start_ms":40,"end_ms":50,"text":texts[1]}],
        "properties":[{"key":"private_summary","value":"Only the owner"}],
        "ticket_links":[{"legacy_id":"PV-VECTORS","relation":"discussed_in","segment_index":1}]
    });
    let imported = call("POST", PRIVATE, Some(AUTHOR), private.clone()).await;
    assert_eq!(imported.0, StatusCode::OK, "private import: {}", imported.1);
    let capture_id = imported.1["node_id"].as_str().unwrap().parse().unwrap();
    let endpoint = format!("{PRIVATE}/{capture_id}/embedding");
    let owner = format!("user:{AUTHOR}");
    let other = format!("user:{COLLEAGUE}");
    let raw_before = stored_capture(&db, &owner, "agent", capture_id)
        .await
        .unwrap();
    assert_eq!(raw_before.0, None);
    let owner_before = call("GET", DETAIL, Some(AUTHOR), Value::Null).await;
    let other_before = call("GET", DETAIL, Some(COLLEAGUE), Value::Null).await;
    let worker_before = call("GET", DETAIL, None, Value::Null).await;
    assert_eq!(owner_before.0, StatusCode::OK);
    assert_eq!(other_before.0, StatusCode::OK);
    assert_eq!(worker_before.0, StatusCode::OK);
    assert_eq!(owner_before.1["captures"].as_array().unwrap().len(), 2);
    assert_eq!(owner_before.1["ticket_links"].as_array().unwrap().len(), 1);
    assert_eq!(other_before.1["captures"].as_array().unwrap().len(), 1);
    assert_eq!(worker_before.1["captures"].as_array().unwrap().len(), 1);

    let vectors = json!({
        "source_sha256":format!("{:x}", Sha256::digest(serde_json::to_vec(&texts).unwrap())),
        "embedding":[0.5,0.6]
    });
    assert_eq!(
        call("PATCH", &endpoint, Some(COLLEAGUE), vectors.clone())
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        call("PATCH", &endpoint, None, vectors.clone()).await.0,
        StatusCode::FORBIDDEN
    );
    let mut stale = vectors.clone();
    stale["source_sha256"] = json!("0".repeat(64));
    assert_eq!(
        call("PATCH", &endpoint, Some(AUTHOR), stale).await.0,
        StatusCode::CONFLICT
    );
    assert_eq!(
        stored_capture(&db, &owner, "agent", capture_id).await,
        Some(raw_before.clone())
    );

    let stored = call("PATCH", &endpoint, Some(AUTHOR), vectors.clone()).await;
    assert_eq!(stored.0, StatusCode::OK, "embedding patch: {}", stored.1);
    assert_eq!(
        stored.1,
        json!({"node_id":capture_id.to_string(),"dimensions":2})
    );
    assert_eq!(
        call("PATCH", &endpoint, Some(AUTHOR), vectors).await,
        stored
    );
    assert_eq!(
        call("POST", PRIVATE, Some(AUTHOR), private.clone()).await,
        imported
    );
    assert_eq!(
        stored_capture(&db, &owner, "agent", capture_id).await,
        Some((Some(vec![0.5, 0.6]), raw_before.1))
    );
    assert_eq!(stored_capture(&db, &other, "agent", capture_id).await, None);
    assert_eq!(
        stored_capture(&db, "hub-meetings", "service:hub-meetings", capture_id).await,
        None
    );
    // The usual read strips vectors, preserves owner evidence, and stays unchanged for other readers.
    assert_eq!(
        call("GET", DETAIL, Some(AUTHOR), Value::Null).await,
        owner_before
    );
    assert_eq!(
        call("GET", DETAIL, Some(COLLEAGUE), Value::Null).await,
        other_before
    );
    assert_eq!(call("GET", DETAIL, None, Value::Null).await, worker_before);

    let mut corrected = private;
    corrected["segments"][0]["text"] = json!("Corrected private cue");
    assert_eq!(
        call("POST", PRIVATE, Some(AUTHOR), corrected).await,
        imported
    );
    assert_eq!(
        stored_capture(&db, &owner, "agent", capture_id)
            .await
            .unwrap()
            .0,
        None
    );
}
