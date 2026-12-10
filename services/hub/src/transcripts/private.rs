use anyhow::Context;
use axum::{
    Extension, Json,
    extract::{Path, State},
    http::StatusCode,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Postgres, Transaction, types::Json as DbJson};

use crate::{AppError, bad, callers::Caller, tx::Actor};

use crate::meetings::{
    begin_series_write, check_relations, graph_reader, is_occurrence_route, key,
};

use super::{
    Capture, MAX_CAPTURES, PERSONAL_SOURCE, PRIVATE_CAPTURE_PREFIX, Property, Segment,
    check_embedding, clean, import::unmatched_tickets,
};

pub(crate) const EMBEDDING_PATH: &str =
    "/api/meetings/{series}/{occurrence}/private-transcripts/{capture}/embedding";

pub(crate) fn is_private_transcript_route(path: &str) -> bool {
    path.strip_suffix("/private-transcripts")
        .is_some_and(is_occurrence_route)
}

pub(crate) fn is_private_embedding_route(path: &str) -> bool {
    path.strip_suffix("/embedding")
        .and_then(|path| path.rsplit_once("/private-transcripts/"))
        .is_some_and(|(path, capture)| !capture.contains('/') && is_occurrence_route(path))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PrivateEmbeddingInput {
    source_sha256: String,
    embedding: Vec<f32>,
}

pub(crate) async fn set_private_embedding(
    State(db): State<PgPool>,
    Extension(caller): Extension<Caller>,
    Path((series, occurrence, capture)): Path<(String, String, i64)>,
    actor: Actor,
    Json(input): Json<PrivateEmbeddingInput>,
) -> Result<Json<Value>, AppError> {
    if graph_reader(&caller, &actor)?.is_none() {
        return Err(AppError::Client(
            StatusCode::FORBIDDEN,
            "a verified sign-in is required",
        ));
    }
    if !key(&series) || !key(&occurrence) || capture < 1 {
        return Err(bad("invalid series, occurrence or transcript ID"));
    }
    if input.source_sha256.len() != 64
        || !input
            .source_sha256
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err(bad("invalid transcript source digest"));
    }
    check_embedding(Some(&input.embedding))?;

    let mut tx = begin_series_write(&db, &actor, false).await?;
    let DbJson(texts): DbJson<Vec<String>> = sqlx::query_scalar(
        "select jsonb_path_query_array(segments, '$[*].text') from graph.meeting_capture \
         where account = public.instance_account() and series = $1 and occurrence = $2 \
           and node_id = $3 and private_owner = $4 for update",
    )
    .bind(&series)
    .bind(&occurrence)
    .bind(capture)
    .bind(&actor.id)
    .fetch_optional(&mut *tx)
    .await
    .context("read private transcript embedding source")?
    .ok_or(AppError::Client(
        StatusCode::NOT_FOUND,
        "private transcript not found",
    ))?;
    if texts.is_empty() {
        return Err(bad("empty private transcript"));
    }
    let source =
        serde_json::to_vec(&texts).context("encode private transcript embedding source")?;
    if input.source_sha256 != format!("{:x}", Sha256::digest(&source)) {
        return Err(AppError::Client(
            StatusCode::CONFLICT,
            "private transcript source changed",
        ));
    }
    sqlx::query(
        "update graph.meeting_capture set embedding = $5 \
         where account = public.instance_account() and series = $1 and occurrence = $2 \
           and node_id = $3 and private_owner = $4 and embedding is distinct from $5",
    )
    .bind(&series)
    .bind(&occurrence)
    .bind(capture)
    .bind(&actor.id)
    .bind(&input.embedding)
    .execute(&mut *tx)
    .await
    .context("set private transcript embedding")?;
    tx.commit()
        .await
        .context("commit private transcript embedding")?;
    Ok(Json(
        json!({"node_id":capture.to_string(),"dimensions":input.embedding.len()}),
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PrivateTranscriptInput {
    external_id: String,
    segments: Vec<Segment>,
    #[serde(default)]
    properties: Vec<Property>,
    embedding: Option<Vec<f32>>,
    #[serde(default)]
    ticket_links: Vec<PrivateTicketLink>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct PrivateTicketLink {
    legacy_id: String,
    relation: String,
    segment_index: i32,
}

fn capture_key(owner: &str, external_id: &str) -> String {
    let mut digest = Sha256::new();
    digest.update(owner);
    digest.update([0]);
    digest.update(external_id);
    format!("{PRIVATE_CAPTURE_PREFIX}{:x}", digest.finalize())
}

pub(crate) async fn import_private_transcript(
    State(db): State<PgPool>,
    Extension(caller): Extension<Caller>,
    Path((series, occurrence)): Path<(String, String)>,
    actor: Actor,
    Json(input): Json<PrivateTranscriptInput>,
) -> Result<Json<Value>, AppError> {
    let reader = graph_reader(&caller, &actor)?.ok_or(AppError::Client(
        StatusCode::FORBIDDEN,
        "a verified sign-in is required",
    ))?;
    if !key(&series) || !key(&occurrence) || !clean(&input.external_id, 512) {
        return Err(bad("invalid series, occurrence or transcript ID"));
    }
    let capture = Capture {
        source: PERSONAL_SOURCE.to_owned(),
        external_id: capture_key(&actor.id, &input.external_id),
        segments: input.segments,
        properties: input.properties,
        embedding: input.embedding,
    };
    capture.validate()?;
    if input.ticket_links.len() > 1000
        || input.ticket_links.iter().any(|link| {
            !clean(&link.legacy_id, 256)
                || !crate::graph::valid_word(&link.relation)
                || !usize::try_from(link.segment_index)
                    .is_ok_and(|index| index < capture.segments.len())
        })
    {
        return Err(bad("invalid ticket link or segment reference"));
    }

    let mut tx = begin_series_write(&db, &actor, false).await?;
    sqlx::query_scalar::<_, i64>(
        "select o.node_id from graph.meeting_occurrence o join graph.meeting_series s using (account, series) \
         where o.account = public.instance_account() and o.series = $1 and o.occurrence = $2 \
           and $3 = any(s.readers) for share of s, o",
    )
    .bind(&series).bind(&occurrence).bind(&reader)
    .fetch_optional(&mut *tx).await.context("check private transcript parent and readers")?
    .ok_or(AppError::Client(StatusCode::NOT_FOUND, "meeting not found"))?;
    check_relations(
        &mut tx,
        input.ticket_links.iter().map(|link| link.relation.as_str()),
    )
    .await?;
    let node_id: Option<String> = sqlx::query_scalar(
        "insert into graph.meeting_capture as stored (series,occurrence,external_id,source,segments,properties,embedding,private_owner) \
         values ($1,$2,$3,$4,$5,$6,$7,$8) \
         on conflict (account,series,occurrence,external_id) do update set segments=excluded.segments, \
           properties=excluded.properties, embedding=coalesce(excluded.embedding, case when \
             jsonb_path_query_array(stored.segments, '$[*].text') = \
             jsonb_path_query_array(excluded.segments, '$[*].text') then stored.embedding end) \
         where stored.private_owner = excluded.private_owner and \
           ((stored.segments,stored.properties) is distinct from (excluded.segments,excluded.properties) \
             or (excluded.embedding is not null and stored.embedding is distinct from excluded.embedding)) \
         returning node_id::text",
    )
    .bind(&series).bind(&occurrence).bind(&capture.external_id).bind(&capture.source)
    .bind(DbJson(&capture.segments)).bind(DbJson(&capture.properties)).bind(&capture.embedding).bind(&actor.id)
    .fetch_optional(&mut *tx).await.context("save private transcript")?;
    let node_id = match node_id {
        Some(id) => id,
        None => {
            read_capture_id(
                &mut tx,
                &series,
                &occurrence,
                &capture.external_id,
                &actor.id,
            )
            .await?
        }
    };
    let capture_count: i64 = sqlx::query_scalar(
        "select count(*) from graph.meeting_capture where account = public.instance_account() \
         and series = $1 and occurrence = $2 and private_owner = $3",
    )
    .bind(&series)
    .bind(&occurrence)
    .bind(&actor.id)
    .fetch_one(&mut *tx)
    .await
    .context("count private meeting transcripts")?;
    if capture_count > MAX_CAPTURES {
        return Err(bad("too many private transcripts"));
    }
    save_links(
        &mut tx,
        &series,
        &occurrence,
        &capture.external_id,
        &input.ticket_links,
    )
    .await?;
    let unmatched = unmatched_tickets(
        &mut tx,
        &series,
        &occurrence,
        Some(&capture.external_id),
        true,
    )
    .await?;
    tx.commit().await.context("commit private transcript")?;
    Ok(Json(
        json!({"series":series,"occurrence":occurrence,"capture_id":capture.external_id,
        "node_id":node_id,"unmatched_tickets":unmatched}),
    ))
}

async fn read_capture_id(
    tx: &mut Transaction<'_, Postgres>,
    series: &str,
    occurrence: &str,
    capture_id: &str,
    owner: &str,
) -> Result<String, AppError> {
    sqlx::query_scalar(
        "select node_id::text from graph.meeting_capture where account = public.instance_account() \
         and series = $1 and occurrence = $2 and external_id = $3 and private_owner = $4",
    )
    .bind(series)
    .bind(occurrence)
    .bind(capture_id)
    .bind(owner)
    .fetch_optional(&mut **tx)
    .await
    .context("read unchanged private transcript ID")?
    .ok_or(AppError::Client(
        StatusCode::CONFLICT,
        "private transcript ID is unavailable",
    ))
}

async fn save_links(
    tx: &mut Transaction<'_, Postgres>,
    series: &str,
    occurrence: &str,
    capture_id: &str,
    links: &[PrivateTicketLink],
) -> Result<(), AppError> {
    sqlx::query(
        "with desired as (\
             select l.*, t.seq from jsonb_to_recordset($4) l(legacy_id text, relation text, segment_index integer) \
             left join public.tickets t on t.legacy_id = l.legacy_id\
         ), remove_links as (\
             delete from graph.meeting_ticket m where m.account = public.instance_account() \
               and (m.series,m.occurrence,m.capture_id) = ($1,$2,$3) and not exists (\
                 select 1 from desired d where (d.seq,d.relation,d.segment_index) = (m.ticket_seq,m.relation,m.segment_index))\
         ), remove_mentions as (\
             delete from graph.meeting_ticket_mention m where m.account = public.instance_account() \
               and (m.series,m.occurrence,m.capture_id) = ($1,$2,$3) and not exists (\
                 select 1 from desired d where (d.legacy_id,d.relation,d.segment_index) = (m.legacy_id,m.relation,m.segment_index))\
         ), matched as (\
             insert into graph.meeting_ticket (series,occurrence,capture_id,ticket_seq,relation,segment_index) \
             select $1,$2,$3,seq,relation,segment_index from desired where seq is not null on conflict do nothing\
         ) \
         insert into graph.meeting_ticket_mention (series,occurrence,capture_id,legacy_id,relation,segment_index) \
         select $1,$2,$3,legacy_id,relation,segment_index from desired where seq is null on conflict do nothing",
    )
    .bind(series).bind(occurrence).bind(capture_id).bind(DbJson(links))
    .execute(&mut **tx).await.context("reconcile private transcript ticket evidence")?;
    Ok(())
}

#[cfg(test)]
#[path = "private_embedding_tests.rs"]
mod private_embedding_pg_tests;

#[cfg(test)]
mod pg_tests {
    use axum::{
        body::{Body, to_bytes},
        http::Request,
    };
    use tower::ServiceExt;

    use super::*;

    #[tokio::test]
    #[ignore = "needs HUB_TEST_DB_URI: sh tools/test-graph-pg.sh"]
    async fn private_transcript_requires_reader_and_keeps_each_import_separate() {
        let db = crate::pg_tests::db().await;
        crate::ticket_seed::seed(&db, &[(
            "private-route.jsonl".into(),
            concat!(r#"{"legacy_id":"PVT-SHARED","project":"private-route","summary":"Synthetic team ticket"}"#, "\n",
                r#"{"legacy_id":"PVT-OWNER","project":"private-route","summary":"Synthetic personal ticket"}"#).into(),
        )]).await.unwrap();
        let service_secret = "fixture-meetings-private-0000000000000";
        let web_secret = "fixture-web-private-000000000000000000";
        let callers = crate::callers::CallerSet::new([
            ("hub-meetings", service_secret),
            ("hub-web", web_secret),
        ])
        .unwrap();
        let app =
            crate::pg_tests::legacy_app(db.clone(), crate::callers::Callers::from_set(callers));
        let call = |method, path: &str, user: Option<&str>, body: Value| {
            let (caller, secret) = if user.is_some() {
                ("hub-web", web_secret)
            } else {
                ("hub-meetings", service_secret)
            };
            let mut request = Request::builder()
                .method(method)
                .uri(path)
                .header("content-type", "application/json")
                .header(crate::callers::CALLER_HEADER, caller)
                .header("authorization", format!("Bearer {secret}"));
            if let Some(user) = user {
                request = request
                    .header(crate::tx::ACTOR_KIND_HEADER, "agent")
                    .header(crate::tx::ACTOR_HEADER, format!("user:{user}"));
            }
            let request = request.body(Body::from(body.to_string())).unwrap();
            let app = app.clone();
            async move {
                let result = app.oneshot(request).await.unwrap();
                let status = result.status();
                let bytes = to_bytes(result.into_body(), 1 << 20).await.unwrap();
                (
                    status,
                    serde_json::from_slice::<Value>(&bytes).unwrap_or_default(),
                )
            }
        };
        let series = "/api/meeting-series/private-route-fixture";
        let parent = "/api/meetings/private-route-fixture/occurrence";
        let detail = format!("{parent}?includeTranscript=true");
        let private = format!("{parent}/private-transcripts");
        let registration = json!({
            "title":"Synthetic team series", "readers":["private-a","private-b"],
            "binding":{"organizer_id":"organizer-fixture","online_meeting_id":"meeting-fixture","calendar_series_id":"calendar-fixture"}
        });
        assert_eq!(
            call("PUT", series, None, registration).await.0,
            StatusCode::OK
        );
        let shared = json!({
            "series_revision":1,"title":"Synthetic shared occurrence","starts_at":"2026-01-05T13:00:00Z",
            "properties":[{"key":"team_summary","value":"Only the team snapshot can edit this"}],
            "captures":[{"source":"teams","external_id":"team","segments":[{"start_ms":0,"end_ms":10,"text":"Shared evidence"}]}],
            "ticket_links":[{"legacy_id":"PVT-SHARED","relation":"discussed_in","capture_id":"team","segment_index":0}]
        });
        assert_eq!(
            call("PUT", parent, None, shared.clone()).await.0,
            StatusCode::OK
        );
        let team_before = call("GET", &detail, None, Value::Null).await;
        assert_eq!(team_before.0, StatusCode::OK);
        let payload = json!({
            "external_id":"same-source-id", "segments":[{"start_ms":20,"end_ms":30,"text":"First personal evidence"}],
            "properties":[{"key":"private_summary","value":"Private only"}],
            "ticket_links":[{"legacy_id":"PVT-OWNER","relation":"discussed_in","segment_index":0},
                {"legacy_id":"PVT-MISSING","relation":"mentioned_in","segment_index":0}]
        });
        assert_eq!(
            call("POST", &private, None, payload.clone()).await.0,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            call("POST", &private, Some("nonreader"), payload.clone())
                .await
                .0,
            StatusCode::NOT_FOUND
        );
        let mut spoofed_owner = payload.clone();
        spoofed_owner["private_owner"] = json!("user:private-b");
        assert_eq!(
            call("POST", &private, Some("private-a"), spoofed_owner)
                .await
                .0,
            StatusCode::UNPROCESSABLE_ENTITY
        );
        let first = call("POST", &private, Some("private-a"), payload.clone()).await;
        assert_eq!(first.0, StatusCode::OK, "private import: {}", first.1);
        assert_eq!(first.1["unmatched_tickets"][0]["legacy_id"], "PVT-MISSING");
        assert_eq!(first.1["unmatched_tickets"][0]["start_ms"], 20);
        assert_eq!(
            call("POST", &private, Some("private-a"), payload.clone()).await,
            first
        );
        let second = call("POST", &private, Some("private-b"), json!({
            "external_id":"same-source-id", "segments":[{"start_ms":40,"end_ms":50,"text":"Second personal evidence"}]
        })).await;
        assert_eq!(
            second.0,
            StatusCode::OK,
            "second private import: {}",
            second.1
        );
        assert_ne!(first.1["capture_id"], second.1["capture_id"]);
        assert_ne!(first.1["node_id"], second.1["node_id"]);
        let seen_a = call("GET", &detail, Some("private-a"), Value::Null).await.1;
        let seen_b = call("GET", &detail, Some("private-b"), Value::Null).await.1;
        assert_eq!(seen_a["captures"].as_array().unwrap().len(), 2);
        assert_eq!(seen_b["captures"].as_array().unwrap().len(), 2);
        for (detail, own, hidden) in [
            (&seen_a, &first.1, &second.1),
            (&seen_b, &second.1, &first.1),
        ] {
            let captures = detail["captures"].as_array().unwrap();
            assert!(
                captures
                    .iter()
                    .any(|capture| capture["id"] == own["capture_id"])
            );
            assert!(
                !captures
                    .iter()
                    .any(|capture| capture["id"] == hidden["capture_id"])
            );
            assert_eq!(detail["properties"], shared["properties"]);
        }
        assert_eq!(seen_a["ticket_links"].as_array().unwrap().len(), 2);
        assert_eq!(seen_b["ticket_links"].as_array().unwrap().len(), 1);
        assert_eq!(seen_b["unmatched_tickets"], json!([]));
        assert_eq!(call("GET", &detail, None, Value::Null).await, team_before);

        crate::ticket_seed::seed(&db, &[(
            "private-route.jsonl".into(),
            r#"{"legacy_id":"PVT-MISSING","project":"private-route","summary":"Synthetic late ticket"}"#.into(),
        )]).await.unwrap();
        let promoted = call("GET", &detail, Some("private-a"), Value::Null).await.1;
        assert_eq!(promoted["unmatched_tickets"], json!([]));
        assert!(
            promoted["ticket_links"]
                .as_array()
                .unwrap()
                .iter()
                .any(|link| {
                    link["legacy_id"] == "PVT-MISSING"
                        && link["capture_id"] == first.1["capture_id"]
                })
        );
        assert_eq!(
            call("GET", &detail, Some("private-b"), Value::Null).await.1,
            seen_b
        );
        assert_eq!(call("GET", &detail, None, Value::Null).await, team_before);

        let mut spoofed = shared.clone();
        spoofed["captures"][0]["source"] = json!("Personal");
        assert_eq!(
            call("PUT", parent, None, spoofed).await.0,
            StatusCode::BAD_REQUEST
        );
        let mut tombstone = shared.clone();
        tombstone["removed_capture_ids"] = json!([first.1["capture_id"]]);
        assert_eq!(
            call("PUT", parent, None, tombstone).await.0,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(call("PUT", parent, None, shared).await.0, StatusCode::OK);
        let mut updated = payload;
        updated["ticket_links"] = json!([]);
        let result = call("POST", &private, Some("private-a"), updated).await;
        assert_eq!(
            result.0,
            StatusCode::OK,
            "private evidence replacement: {}",
            result.1
        );
        assert_eq!(result.1["capture_id"], first.1["capture_id"]);
        assert_eq!(result.1["unmatched_tickets"], json!([]));
        let seen_a = call("GET", &detail, Some("private-a"), Value::Null).await.1;
        assert_eq!(seen_a["ticket_links"].as_array().unwrap().len(), 1);
        assert_eq!(call("GET", &detail, None, Value::Null).await, team_before);
        assert_eq!(
            call("GET", &detail, Some("private-b"), Value::Null).await.1,
            seen_b
        );
        assert_eq!(
            call(
                "PUT",
                series,
                None,
                json!({"title":"Synthetic team series","readers":[]})
            )
            .await
            .0,
            StatusCode::OK
        );
        assert_eq!(
            call("GET", &detail, Some("private-a"), Value::Null).await.0,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            call(
                "POST",
                &private,
                Some("private-a"),
                json!({
                    "external_id":"same-source-id", "segments":[]
                })
            )
            .await
            .0,
            StatusCode::NOT_FOUND
        );
    }
}
