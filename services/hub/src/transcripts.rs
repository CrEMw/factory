//! Source-independent transcript parts, logical transcripts and page coordinates.

use std::collections::{HashMap, HashSet};

use anyhow::Context;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{Postgres, Transaction, types::Json as DbJson};

use crate::{AppError, bad};

pub(crate) mod graph;
mod import;
mod private;
mod teams;

pub(crate) use import::{UnmatchedTicket, import_shared, unmatched_tickets};
pub(crate) use private::{
    EMBEDDING_PATH, import_private_transcript, is_private_embedding_route,
    is_private_transcript_route, set_private_embedding,
};

const MAX_CAPTURES: i64 = 8;
const PERSONAL_SOURCE: &str = "personal";
const PRIVATE_CAPTURE_PREFIX: &str = "personal:";

struct SourceAdapter {
    grouping_key: &'static str,
    equivalent_source: &'static str,
    equivalent_speaker: &'static str,
    content_hash: &'static str,
}

const SOURCE: SourceAdapter = teams::ADAPTER;

fn group_key() -> String {
    format!(
        "case when c.private_owner is null then {} end",
        SOURCE.grouping_key
    )
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Property {
    key: String,
    value: Value,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Segment {
    start_ms: i64,
    end_ms: i64,
    speaker: Option<String>,
    text: String,
    #[serde(default)]
    properties: Vec<Property>,
    #[serde(skip_serializing_if = "Option::is_none")]
    embedding: Option<Vec<f32>>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Capture {
    source: String,
    external_id: String,
    segments: Vec<Segment>,
    #[serde(default)]
    properties: Vec<Property>,
    #[serde(skip_serializing_if = "Option::is_none")]
    embedding: Option<Vec<f32>>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TicketLinkInput {
    pub(crate) legacy_id: String,
    pub(crate) relation: String,
    capture_id: String,
    segment_index: i32,
}

pub(crate) fn clean(value: &str, max: usize) -> bool {
    !value.trim().is_empty() && value.len() <= max && !value.contains('\0')
}

pub(crate) fn check_properties(properties: &[Property]) -> Result<(), AppError> {
    let mut keys = HashSet::new();
    if properties.len() > 32
        || properties.iter().any(|property| {
            !clean(&property.key, 100)
                || property.value.to_string().len() > 4096
                || !keys.insert(&property.key)
        })
    {
        return Err(bad("invalid or duplicate property"));
    }
    Ok(())
}

pub(crate) fn check_embedding(embedding: Option<&[f32]>) -> Result<(), AppError> {
    if embedding.is_some_and(|values| {
        !(1..=4096).contains(&values.len()) || values.iter().any(|value| !value.is_finite())
    }) {
        return Err(bad("invalid embedding"));
    }
    Ok(())
}

impl Capture {
    fn validate(&self) -> Result<(), AppError> {
        if !clean(&self.source, 120)
            || !clean(&self.external_id, 512)
            || self.segments.len() > 20_000
        {
            return Err(bad("invalid capture"));
        }
        check_properties(&self.properties)?;
        check_embedding(self.embedding.as_deref())?;
        for segment in &self.segments {
            if segment.start_ms < 0
                || segment.end_ms < segment.start_ms
                || !clean(&segment.text, 16_384)
                || segment
                    .speaker
                    .as_ref()
                    .is_some_and(|speaker| !clean(speaker, 512))
            {
                return Err(bad("invalid segment"));
            }
            check_properties(&segment.properties)?;
            check_embedding(segment.embedding.as_deref())?;
        }
        Ok(())
    }
}

pub(crate) fn validate_shared(
    parts: &[Capture],
    removed: &[String],
    links: &[TicketLinkInput],
) -> Result<(), AppError> {
    if parts.len() > MAX_CAPTURES as usize
        || removed.len() > MAX_CAPTURES as usize
        || links.len() > 1000
    {
        return Err(bad("too many captures, ticket links or annotations"));
    }
    let mut captures = HashMap::new();
    for capture in parts {
        capture.validate()?;
        if capture.source.eq_ignore_ascii_case(PERSONAL_SOURCE)
            || capture.external_id.starts_with(PRIVATE_CAPTURE_PREFIX)
            || captures
                .insert(capture.external_id.as_str(), capture.segments.len())
                .is_some()
        {
            return Err(bad("invalid or duplicate capture"));
        }
    }
    let mut removals = HashSet::new();
    if removed.iter().any(|id| {
        !clean(id, 512)
            || id.starts_with(PRIVATE_CAPTURE_PREFIX)
            || captures.contains_key(id.as_str())
            || !removals.insert(id)
    }) {
        return Err(bad("invalid or duplicate removed capture"));
    }
    for link in links {
        if !clean(&link.legacy_id, 256)
            || !crate::graph::valid_word(&link.relation)
            || !captures.get(link.capture_id.as_str()).is_some_and(|&len| {
                usize::try_from(link.segment_index).is_ok_and(|index| index < len)
            })
        {
            return Err(bad("invalid ticket link or segment reference"));
        }
    }
    Ok(())
}

#[derive(Clone, sqlx::FromRow)]
struct CaptureRow {
    node_id: i64,
    external_id: String,
    source: String,
    segment_count: i32,
    properties: Value,
    group_source: Option<String>,
}

impl CaptureRow {
    fn timestamp(&self, key: &str) -> Option<DateTime<Utc>> {
        let property = self
            .properties
            .as_array()?
            .iter()
            .find(|p| p["key"].as_str() == Some(key))?;
        DateTime::parse_from_rfc3339(property["value"].as_str()?)
            .ok()
            .map(|instant| instant.with_timezone(&Utc))
    }
}

#[derive(Serialize)]
struct CapturePart {
    node_id: String,
    external_id: String,
    segment_count: i32,
    segment_offset: i64,
    properties: Value,
    #[serde(skip)]
    timeline_offset_ms: Option<i64>,
}

#[derive(Serialize)]
pub(crate) struct CaptureOutput {
    id: String,
    node_id: String,
    external_id: String,
    source: String,
    segment_count: i64,
    properties: Value,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    parts: Vec<CapturePart>,
    #[serde(skip_serializing_if = "Option::is_none")]
    segments: Option<Vec<Value>>,
}

impl From<CaptureRow> for CaptureOutput {
    fn from(row: CaptureRow) -> Self {
        Self {
            id: row.external_id.clone(),
            node_id: row.node_id.to_string(),
            external_id: row.external_id,
            source: row.source,
            segment_count: row.segment_count.into(),
            properties: row.properties,
            parts: Vec::new(),
            segments: None,
        }
    }
}

impl CaptureOutput {
    fn source_parts(&self) -> impl Iterator<Item = (&str, i64, i64, Option<i64>)> {
        self.parts
            .is_empty()
            .then_some((self.external_id.as_str(), 0, self.segment_count, None))
            .into_iter()
            .chain(self.parts.iter().map(|part| {
                (
                    part.external_id.as_str(),
                    part.segment_offset,
                    part.segment_count.into(),
                    part.timeline_offset_ms,
                )
            }))
    }
}

fn project_captures(rows: Vec<CaptureRow>) -> Vec<CaptureOutput> {
    let mut captures = Vec::new();
    let mut groups = HashMap::<_, Vec<_>>::new();
    for mut row in rows {
        if let Some(source) = row.group_source.take() {
            groups.entry(source).or_default().push(row);
        } else {
            captures.push(CaptureOutput::from(row));
        }
    }
    for (source, rows) in groups {
        let representative = rows
            .iter()
            .min_by_key(|row| row.node_id)
            .expect("nonempty capture group");
        let mut logical = CaptureOutput::from(representative.clone());
        let mut parts: Vec<_> = rows
            .into_iter()
            .map(|row| {
                let start = row.timestamp("capture_started_at");
                let order = start.or_else(|| row.timestamp("capture_created_at"));
                (order, start, row)
            })
            .collect();
        parts.sort_unstable_by_key(|(order, _, row)| (order.is_none(), *order, row.node_id));
        // A creation timestamp orders a part but does not establish its recording clock.
        let origin = parts
            .first()
            .and_then(|(_, start, _)| *start)
            .filter(|_| parts.iter().all(|(_, start, _)| start.is_some()));
        let mut offset = 0;
        logical.parts = parts
            .into_iter()
            .map(|(_, start, part)| {
                let segment_offset = offset;
                offset += i64::from(part.segment_count);
                CapturePart {
                    node_id: part.node_id.to_string(),
                    external_id: part.external_id,
                    segment_count: part.segment_count,
                    segment_offset,
                    properties: part.properties,
                    timeline_offset_ms: origin.zip(start).map(|(origin, start)| {
                        start.signed_duration_since(origin).num_milliseconds()
                    }),
                }
            })
            .collect();
        logical.segment_count = offset;
        logical.source = source;
        if logical.parts.len() > 1 {
            logical.properties = json!([]);
        }
        captures.push(logical);
    }
    captures.sort_unstable_by(|a, b| a.external_id.cmp(&b.external_id));
    captures
}

#[cfg(test)]
#[test]
fn projection_groups_source_parts_without_inventing_a_clock() {
    let part = |node_id: i64, external_id: &str| CaptureRow {
        node_id,
        external_id: external_id.to_owned(),
        source: "fixture-recorder".to_owned(),
        segment_count: 2,
        properties: json!([{"key":"capture_started_at","value":"invalid time"}]),
        group_source: Some("fixture-recorder".to_owned()),
    };
    let captures = project_captures(vec![part(13, "part-a"), part(12, "part-z")]);
    let [logical] = captures.as_slice() else {
        panic!("expected one grouped transcript");
    };
    assert_eq!(logical.node_id, "12");
    assert_eq!(logical.source, "fixture-recorder");
    assert_eq!(
        logical.source_parts().collect::<Vec<_>>(),
        [("part-z", 0, 2, None), ("part-a", 2, 2, None)]
    );

    let mut created = part(13, "part-a");
    created.properties = json!([{"key":"capture_created_at","value":"2026-01-01T10:00:00Z"}]);
    let mut started = part(12, "part-z");
    started.properties = json!([{"key":"capture_started_at","value":"2026-01-01T12:00:00Z"}]);
    let captures = project_captures(vec![started, created]);
    assert_eq!(
        captures[0].source_parts().collect::<Vec<_>>(),
        [("part-a", 0, 2, None), ("part-z", 2, 2, None)]
    );
}

#[derive(Serialize)]
struct SegmentWindow<'a> {
    external_id: &'a str,
    first_index: i64,
    end_index: i64,
    projected: bool,
}

async fn load_capture_segments(
    tx: &mut Transaction<'_, Postgres>,
    series: &str,
    occurrence: &str,
    captures: &mut [CaptureOutput],
    offset: i64,
    limit: i64,
) -> anyhow::Result<()> {
    let windows: Vec<_> = captures
        .iter()
        .flat_map(|capture| {
            capture
                .source_parts()
                .map(move |part| (part, !capture.parts.is_empty()))
        })
        .filter_map(|((external_id, part_start, part_count, _), projected)| {
            let first_index = offset.max(part_start) - part_start;
            let end_index = (offset + limit).min(part_start + part_count) - part_start;
            (first_index < end_index).then_some(SegmentWindow {
                external_id,
                first_index,
                end_index,
                projected,
            })
        })
        .collect();
    let mut pages: HashMap<_, _> = sqlx::query_as::<_, (String, DbJson<Vec<Value>>)>(
        "select c.external_id, coalesce((select jsonb_agg(
             (s.segment - 'embedding') || case when w.projected
                 then jsonb_build_object('capture_id',c.external_id,'segment_index',s.idx - 1)
                 else '{}'::jsonb end order by s.idx)
             from jsonb_array_elements(c.segments) with ordinality as s(segment,idx)
             where s.idx > w.first_index and s.idx <= w.end_index), '[]'::jsonb)
         from graph.meeting_capture c
         join jsonb_to_recordset($3) w(external_id text,first_index bigint,end_index bigint,projected boolean) using (external_id)
         where c.account = public.instance_account() and c.series = $1 and c.occurrence = $2",
    )
    .bind(series)
    .bind(occurrence)
    .bind(DbJson(windows))
    .fetch_all(&mut **tx)
    .await
    .context("read visible meeting segments")?
    .into_iter()
    .map(|(id, DbJson(segments))| (id, segments))
    .collect();
    for capture in captures {
        let mut segments = Vec::new();
        for (id, _, _, timeline_offset_ms) in capture.source_parts() {
            let mut page = pages.remove(id).unwrap_or_default();
            if let Some(offset) = timeline_offset_ms {
                for segment in &mut page {
                    let start = segment["start_ms"]
                        .as_i64()
                        .and_then(|n| n.checked_add(offset));
                    let end = segment["end_ms"]
                        .as_i64()
                        .and_then(|n| n.checked_add(offset));
                    if let Some((start, end)) = start.zip(end) {
                        segment["timeline_start_ms"] = json!(start);
                        segment["timeline_end_ms"] = json!(end);
                    }
                }
            }
            segments.extend(page);
        }
        capture.segments = Some(segments);
    }
    Ok(())
}

pub(crate) async fn read(
    tx: &mut Transaction<'_, Postgres>,
    series: &str,
    occurrence: &str,
    page: Option<(i64, i64)>,
) -> anyhow::Result<Vec<CaptureOutput>> {
    let group_key = group_key();
    let rows = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "select c.node_id,c.external_id,c.source,jsonb_array_length(c.segments) as segment_count,c.properties, \
          {group_key} as group_source \
         from graph.meeting_capture c join graph.node n on (n.account,n.id) = (c.account,c.node_id) \
         where c.account = public.instance_account() and c.series = $1 and c.occurrence = $2 and n.retired_at is null",
    )))
    .bind(series)
    .bind(occurrence)
    .fetch_all(&mut **tx)
    .await
    .context("read visible transcript parts")?;
    let mut transcripts = project_captures(rows);
    if let Some((offset, limit)) = page {
        load_capture_segments(tx, series, occurrence, &mut transcripts, offset, limit).await?;
    }
    Ok(transcripts)
}
