//! Authorization and source evidence for records anchored to imported meetings.

use anyhow::Context;
use axum::http::StatusCode;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use sqlx::{Postgres, Transaction};

use crate::{AppError, bad, graph, transcripts::clean};

#[cfg(test)]
mod pg_tests;

pub(crate) const GRAPH_EVIDENCE_PROPERTIES: &str =
    "case when n.meeting_parent_id is not null and n.properties ? 'source_cue_sha256' then
        jsonb_build_object('source_evidence_current',
            graph.meeting_knowledge_evidence_current(n.account,n.meeting_parent_id,n.properties))
        else '{}'::jsonb end";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Cue {
    pub(crate) capture_id: String,
    pub(crate) segment_index: i32,
}

pub(crate) struct MeetingParent {
    pub(crate) id: i64,
    series: String,
    occurrence: String,
}

pub(crate) async fn authorize_parent(
    tx: &mut Transaction<'_, Postgres>,
    parent: &str,
    expected_revision: Option<i64>,
) -> Result<MeetingParent, AppError> {
    let id = parent
        .parse::<i64>()
        .ok()
        .filter(|id| *id > 0 && id.to_string() == parent)
        .ok_or_else(|| bad("invalid meeting parent ID"))?;
    sqlx::query("select graph.lock_meeting_series_write()")
        .execute(&mut **tx)
        .await
        .context("lock meeting graph write")?;
    let (series, occurrence, revision, allowed): (String, String, i64, bool) = sqlx::query_as(
        "select o.series,o.occurrence,s.series_revision,graph.meeting_knowledge_authorized(o.account,o.node_id)
         from graph.meeting_occurrence o join graph.meeting_series s using (account,series)
         join graph.node n on (n.account,n.id) = (o.account,o.node_id)
         where o.account = public.instance_account() and o.node_id = $1 and n.retired_at is null
           and graph.meeting_reader() = any(s.readers)",
    )
    .bind(id)
    .fetch_optional(&mut **tx)
    .await
    .context("resolve writable meeting")?
    .ok_or(AppError::Client(StatusCode::NOT_FOUND, "meeting not found"))?;
    if !allowed {
        return Err(AppError::Client(
            StatusCode::FORBIDDEN,
            "meeting knowledge permission required",
        ));
    }
    if expected_revision.is_some_and(|expected| expected != revision) {
        return Err(AppError::Client(
            StatusCode::CONFLICT,
            "meeting series revision changed",
        ));
    }
    sqlx::query("select set_config('factory.meeting_knowledge_write','on',true)")
        .execute(&mut **tx)
        .await
        .context("authorize the meeting knowledge transaction")?;
    Ok(MeetingParent {
        id,
        series,
        occurrence,
    })
}

pub(crate) async fn cue_properties(
    tx: &mut Transaction<'_, Postgres>,
    parent: &MeetingParent,
    cue: &Cue,
) -> Result<Map<String, Value>, AppError> {
    let (start_ms, hash) = shared_cue(tx, &parent.series, &parent.occurrence, cue).await?;
    Ok(Map::from_iter([
        ("source_capture_id".to_owned(), json!(cue.capture_id)),
        ("source_segment_index".to_owned(), json!(cue.segment_index)),
        ("source_cue_sha256".to_owned(), json!(hash)),
        ("start_ms".to_owned(), json!(start_ms)),
    ]))
}

pub(crate) fn validate_record(
    label: &str,
    key: &str,
    properties: &Map<String, Value>,
    has_evidence: bool,
) -> Result<(), AppError> {
    match label {
        "meeting_action" | "meeting_decision" | "meeting_proposal" => {
            let description = properties.get("description").and_then(Value::as_str);
            if !has_evidence || !description.is_some_and(|value| clean(value, 4096)) {
                return Err(bad(
                    "meeting items require a description and shared segment evidence",
                ));
            }
            if properties.get("status").is_some_and(|status| {
                label != "meeting_proposal"
                    || !status.as_str().is_some_and(|value| clean(value, 100))
            }) {
                return Err(bad("invalid meeting item status"));
            }
        }
        "document" => {
            let url = properties
                .get("url")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if !clean(url, 4096)
                || !reqwest::Url::parse(url).is_ok_and(|url| {
                    matches!(url.scheme(), "http" | "https")
                        && url.host().is_some()
                        && url.username().is_empty()
                        && url.password().is_none()
                })
            {
                return Err(bad("invalid material reference"));
            }
            // Existing material records use the digest of the original URL.
            if key != format!("material:{:x}", Sha256::digest(url.as_bytes())) {
                return Err(bad("material key must contain the SHA-256 of its URL"));
            }
        }
        _ => {}
    }
    Ok(())
}

const TICKET_EVIDENCE_RELATIONS: [&str; 4] =
    ["discussed_in", "mentioned_in", "raised_in", "decided_in"];

pub(crate) fn is_ticket_evidence_relation(label: &str) -> bool {
    TICKET_EVIDENCE_RELATIONS.contains(&label)
}

pub(crate) fn ticket_evidence_shape() -> String {
    format!(
        "r.src_kind = 'ticket' and r.dst_kind = 'meeting' and r.rel in ('{}')",
        TICKET_EVIDENCE_RELATIONS.join("','")
    )
}

pub(crate) async fn write_ticket_evidence(
    tx: &mut Transaction<'_, Postgres>,
    parent: &MeetingParent,
    from: i64,
    label: &str,
    cue: &Cue,
    graph_representation: bool,
) -> Result<(bool, Value), AppError> {
    shared_cue(tx, &parent.series, &parent.occurrence, cue).await?;
    let seq: i64 = sqlx::query_scalar(
        "select ticket_seq from graph.ticket where account = public.instance_account() and node_id = $1",
    )
    .bind(from)
    .fetch_optional(&mut **tx)
    .await
    .context("resolve meeting evidence ticket")?
    .ok_or(AppError::Client(StatusCode::NOT_FOUND, "ticket not found"))?;
    let created = sqlx::query(
        "insert into graph.meeting_ticket (series,occurrence,ticket_seq,relation,capture_id,segment_index,properties)
         values ($1,$2,$3,$4,$5,$6,'{\"source\":\"meeting_knowledge\"}') on conflict do nothing",
    )
    .bind(&parent.series)
    .bind(&parent.occurrence)
    .bind(seq)
    .bind(label)
    .bind(&cue.capture_id)
    .bind(cue.segment_index)
    .execute(&mut **tx)
    .await
    .map_err(|error| graph::write_error(error, "add public ticket evidence"))?
    .rows_affected() != 0;
    // Match the source edge projected by meetings::graph::EDGES, including pre-existing evidence.
    let (id, name, properties): (String, String, Value) = sqlx::query_as(
        "select jsonb_build_array('meeting',$7::bigint,$8::bigint,l.relation,l.capture_id,l.segment_index)::text,
           coalesce(l.name,l.relation),graph.project_properties(l.relation,l.src_kind,l.dst_kind,null,
             l.properties || jsonb_build_object('capture_id',l.capture_id,'segment_index',l.segment_index))
         from graph.meeting_ticket l where l.account = public.instance_account()
           and (l.series,l.occurrence,l.ticket_seq,l.relation,l.capture_id,l.segment_index) = ($1,$2,$3,$4,$5,$6)",
    )
    .bind(&parent.series)
    .bind(&parent.occurrence)
    .bind(seq)
    .bind(label)
    .bind(&cue.capture_id)
    .bind(cue.segment_index)
    .bind(from)
    .bind(parent.id)
    .fetch_one(&mut **tx)
    .await
    .context("project public ticket evidence")?;
    let mut result = json!({
        "id": id, "label": label, "name": name, "from": from.to_string(),
        "to": parent.id.to_string(), "properties": properties
    });
    if graph_representation {
        result["from_label"] = json!("ticket");
        result["to_label"] = json!("meeting");
    }
    Ok((created, result))
}

async fn shared_cue(
    tx: &mut Transaction<'_, Postgres>,
    series: &str,
    occurrence: &str,
    cue: &Cue,
) -> Result<(i64, String), AppError> {
    if !clean(&cue.capture_id, 512) || cue.segment_index < 0 {
        return Err(bad("invalid transcript coordinate"));
    }
    sqlx::query_as(
        "select (c.segments->$4->>'start_ms')::bigint, graph.meeting_knowledge_cue_hash(c.segments->$4)
         from graph.meeting_capture c
         join graph.node n on (n.account,n.id) = (c.account,c.node_id)
         where c.account = public.instance_account() and c.series = $1 and c.occurrence = $2
           and c.external_id = $3 and c.private_owner is null and n.retired_at is null
           and c.segments->$4 is not null",
    )
    .bind(series)
    .bind(occurrence)
    .bind(&cue.capture_id)
    .bind(cue.segment_index)
    .fetch_optional(&mut **tx)
    .await
    .context("validate a shared transcript cue")?
    .ok_or_else(|| bad("shared transcript cue not found"))
}
