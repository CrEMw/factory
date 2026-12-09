//! Source snapshots of meetings. The transcript and its ticket links share the series reader grants.

use std::collections::{HashMap, HashSet};

use anyhow::Context;
use axum::{
    Extension, Json,
    extract::{Path, Query, State},
    http::StatusCode,
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{PgPool, Postgres, Transaction, types::Json as DbJson};

use crate::{
    AppError, bad,
    callers::Caller,
    logins,
    tx::{self, Actor},
    valid_project,
};

mod private;
pub(crate) use private::{import_private_transcript, is_private_transcript_route};

pub(crate) const CALLER: &str = "hub-meetings";
pub(crate) const SERIES_PATH: &str = "/api/meeting-series";
pub(crate) const VISIBLE_SERIES_PATH: &str = "/api/meetings/series";
pub(crate) const TICKETS_PATH: &str = "/api/meetings/tickets";
pub(crate) const BODY_LIMIT: usize = 16 * 1024 * 1024;
const MAX_CAPTURES: i64 = 8;
const PERSONAL_SOURCE: &str = "personal";
const PRIVATE_CAPTURE_PREFIX: &str = "personal:";

pub(crate) fn is_route(path: &str) -> bool {
    path == "/api/meetings" || path.starts_with("/api/meetings/") || is_series_route(path)
}

pub(crate) fn is_series_route(path: &str) -> bool {
    path == SERIES_PATH || path.starts_with("/api/meeting-series/")
}

pub(crate) fn is_occurrence_route(path: &str) -> bool {
    path.strip_prefix("/api/meetings/")
        .and_then(|path| path.split_once('/'))
        .is_some_and(|(series, occurrence)| {
            !series.is_empty() && !occurrence.is_empty() && !occurrence.contains('/')
        })
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Property {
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
struct Capture {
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
struct TicketLinkInput {
    legacy_id: String,
    relation: String,
    capture_id: String,
    segment_index: i32,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct TicketAnnotationInput {
    legacy_id: String,
    #[serde(default)]
    properties: Vec<Property>,
    embedding: Option<Vec<f32>>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Embeddings {
    series: Option<Vec<f32>>,
    occurrence: Option<Vec<f32>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Import {
    series_title: Option<String>,
    series_revision: Option<i64>,
    title: String,
    starts_at: DateTime<Utc>,
    ends_at: Option<DateTime<Utc>>,
    source_url: Option<String>,
    readers: Option<Vec<String>>,
    captures: Vec<Capture>,
    #[serde(default)]
    removed_capture_ids: Vec<String>,
    ticket_links: Vec<TicketLinkInput>,
    #[serde(default)]
    ticket_annotations: Vec<TicketAnnotationInput>,
    #[serde(default)]
    series_properties: Vec<Property>,
    #[serde(default)]
    properties: Vec<Property>,
    #[serde(default)]
    embeddings: Embeddings,
}

fn clean(value: &str, max: usize) -> bool {
    !value.trim().is_empty() && value.len() <= max && !value.contains('\0')
}

fn key(value: &str) -> bool {
    clean(value, 120)
        && value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'.' | b':' | b'+'))
        && !matches!(value, "." | "..")
}

fn valid_reader_id(value: &str) -> bool {
    (1..=128).contains(&value.len())
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

fn check_properties(properties: &[Property]) -> Result<(), AppError> {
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

fn check_embedding(embedding: Option<&[f32]>) -> Result<(), AppError> {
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

impl Import {
    fn validate(&self) -> Result<(), AppError> {
        if !clean(&self.title, 512) {
            return Err(bad("invalid meeting title"));
        }
        if self.ends_at.is_some_and(|end| end < self.starts_at) {
            return Err(bad("ends_at precedes starts_at"));
        }
        if let Some(value) = self.source_url.as_deref() {
            let url = reqwest::Url::parse(value).ok();
            if !clean(value, 4096)
                || !url.is_some_and(|url| {
                    matches!(url.scheme(), "http" | "https")
                        && url.host().is_some()
                        && url.username().is_empty()
                        && url.password().is_none()
                })
            {
                return Err(bad("invalid source_url"));
            }
        }
        check_properties(&self.series_properties)?;
        check_properties(&self.properties)?;
        check_embedding(self.embeddings.series.as_deref())?;
        check_embedding(self.embeddings.occurrence.as_deref())?;
        if self.captures.len() > MAX_CAPTURES as usize
            || self.removed_capture_ids.len() > MAX_CAPTURES as usize
            || self.ticket_links.len() > 1000
            || self.ticket_annotations.len() > 500
        {
            return Err(bad("too many captures, ticket links or annotations"));
        }
        let mut captures = HashMap::new();
        for capture in &self.captures {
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
        if self.removed_capture_ids.iter().any(|id| {
            !clean(id, 512)
                || id.starts_with(PRIVATE_CAPTURE_PREFIX)
                || captures.contains_key(id.as_str())
                || !removals.insert(id)
        }) {
            return Err(bad("invalid or duplicate removed capture"));
        }
        for link in &self.ticket_links {
            if !clean(&link.legacy_id, 256)
                || !crate::graph::valid_word(&link.relation)
                || !captures.get(link.capture_id.as_str()).is_some_and(|&len| {
                    usize::try_from(link.segment_index).is_ok_and(|index| index < len)
                })
            {
                return Err(bad("invalid ticket link or segment reference"));
            }
        }
        let mut annotations = HashSet::new();
        for annotation in &self.ticket_annotations {
            if !clean(&annotation.legacy_id, 256) || !annotations.insert(&annotation.legacy_id) {
                return Err(bad("invalid or duplicate ticket annotation"));
            }
            check_properties(&annotation.properties)?;
            check_embedding(annotation.embedding.as_deref())?;
        }
        Ok(())
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct SeriesBinding {
    organizer_id: String,
    online_meeting_id: String,
    calendar_series_id: String,
    calendar_user_id: Option<String>,
}

impl SeriesBinding {
    fn validate(&self) -> Result<(), AppError> {
        let ids = [
            Some(self.organizer_id.as_str()),
            Some(self.online_meeting_id.as_str()),
            Some(self.calendar_series_id.as_str()),
            self.calendar_user_id.as_deref(),
        ];
        if ids.into_iter().flatten().any(|id| {
            !clean(id, 1024)
                || id != id.trim()
                || matches!(id, "." | "..")
                || id.chars().any(char::is_control)
        }) {
            return Err(bad("invalid meeting source binding"));
        }
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SeriesUpdate {
    title: String,
    readers: Vec<String>,
    binding: Option<SeriesBinding>,
    properties: Option<Value>,
    importers: Option<Vec<String>>,
}

pub(crate) async fn put_series(
    State(db): State<PgPool>,
    Path(series): Path<String>,
    actor: Actor,
    Json(mut input): Json<SeriesUpdate>,
) -> Result<Json<Value>, AppError> {
    if !key(&series) || (input.binding.is_some() && !valid_project(&series)) {
        return Err(bad("invalid series key"));
    }
    if let Some(binding) = &input.binding {
        binding.validate()?;
    }
    check_series_metadata(&input.title, &input.readers)?;
    crate::graph::check_properties(input.properties.as_ref())?;
    input.readers.sort_unstable();
    if let Some(importers) = &mut input.importers {
        importers.sort_unstable();
        if importers.len() > 100
            || importers.windows(2).any(|pair| pair[0] == pair[1])
            || importers
                .iter()
                .any(|id| input.readers.binary_search(id).is_err())
        {
            return Err(bad("importers must be distinct registered readers"));
        }
    }
    let mut tx = begin_series_write(&db, &actor, true).await?;
    ensure_series_node(&mut tx, &series).await?;
    let revision: i64 = sqlx::query_scalar(
        "insert into graph.meeting_series as s (series, node_id, title, readers, properties, binding, series_revision, importers) \
         select $1,n.id,$2,$3,'[]'::jsonb,$4,case when $4::jsonb is null then 0 else 1 end, \
           coalesce($5,'{}'::text[]) from graph.node n \
         where n.account = public.instance_account() and n.kind = 'meeting_series' and n.key = $1 \
         on conflict (account, series) do update set title=excluded.title, readers=excluded.readers, \
         binding=coalesce(excluded.binding,s.binding), importers=coalesce($5,s.importers), \
         series_revision=s.series_revision + case when coalesce(excluded.binding,s.binding) is not null and \
           (s.title,s.readers,s.binding,s.importers) is distinct from \
           (excluded.title,excluded.readers,coalesce(excluded.binding,s.binding),coalesce($5,s.importers)) \
           then 1 else 0 end \
         where excluded.binding is null or s.binding = excluded.binding or not exists (\
             select 1 from graph.meeting_occurrence o where o.account = s.account and o.series = s.series) \
         returning series_revision",
    )
    .bind(&series)
    .bind(&input.title)
    .bind(&input.readers)
    .bind(input.binding.as_ref().map(DbJson))
    .bind(input.importers.as_deref())
    .fetch_optional(&mut *tx)
    .await.context("save meeting series configuration")?
    .ok_or(AppError::Client(StatusCode::CONFLICT, "meeting source is fixed after import"))?;
    sqlx::query(
        "update graph.node n set name = $2, properties = coalesce($3, n.properties) \
         from graph.meeting_series s where s.account = public.instance_account() and s.series = $1 and s.node_id = n.id",
    )
    .bind(&series)
    .bind(&input.title)
    .bind(input.properties)
    .execute(&mut *tx)
    .await
    .context("save meeting series graph properties")?;
    tx.commit()
        .await
        .context("commit meeting series configuration")?;
    Ok(Json(json!({"series":series, "series_revision":revision})))
}

#[derive(Serialize, sqlx::FromRow)]
struct BoundSeries {
    key: String,
    title: String,
    readers: Vec<String>,
    binding: DbJson<SeriesBinding>,
    series_revision: i64,
}

pub(crate) async fn bound_series(State(db): State<PgPool>) -> Result<Json<Value>, AppError> {
    let items: Vec<BoundSeries> = sqlx::query_as(
        "select series as key,title,readers,binding,series_revision from graph.meeting_series \
         where account = public.instance_account() and binding is not null and cardinality(readers) > 0 \
         order by series",
    )
    .fetch_all(&db)
    .await.context("read active meeting source bindings")?;
    Ok(Json(json!({"items":items})))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SeriesManifest {
    items: Vec<SeriesManifestItem>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SeriesManifestItem {
    key: String,
    title: String,
    readers: Vec<String>,
}

pub(crate) async fn put_series_manifest(
    State(db): State<PgPool>,
    actor: Actor,
    Json(input): Json<SeriesManifest>,
) -> Result<Json<Value>, AppError> {
    let keys: HashSet<_> = input.items.iter().map(|item| item.key.as_str()).collect();
    if keys.len() != input.items.len() || keys.iter().any(|series| !key(series)) {
        return Err(bad("invalid or duplicate series key"));
    }
    let mut tx = begin_series_write(&db, &actor, true).await?;
    let mut upserted = 0;
    for item in &input.items {
        upserted +=
            save_legacy_series(&mut tx, &item.key, &item.title, &item.readers, None, None).await?;
    }
    let cleared = sqlx::query(
        "update graph.meeting_series set readers = '{}' where account = public.instance_account() \
         and binding is null and not (series = any($1)) and cardinality(readers) > 0",
    )
    .bind(keys.into_iter().collect::<Vec<_>>())
    .execute(&mut *tx)
    .await
    .context("clear readers of omitted meeting series")?
    .rows_affected();
    tx.commit()
        .await
        .context("commit meeting series manifest")?;
    Ok(Json(json!({"upserted":upserted, "cleared":cleared})))
}

async fn begin_series_write(
    db: &PgPool,
    actor: &Actor,
    shared: bool,
) -> Result<Transaction<'static, Postgres>, AppError> {
    let mut tx = tx::begin(db, actor).await?;
    // Serialize the desired-state pass with occurrence imports and individual series updates.
    sqlx::query(
        "select graph.lock_meeting_series_write(), \
         set_config('factory.graph_owned_meeting_series', $1, true)",
    )
    .bind(if shared { "on" } else { "off" })
    .execute(&mut *tx)
    .await
    .context("authorize and lock meeting series writes")?;
    Ok(tx)
}

fn check_series_metadata(title: &str, readers: &[String]) -> Result<(), AppError> {
    if !clean(title, 512) {
        return Err(bad("invalid meeting series title"));
    }
    let unique_readers: HashSet<_> = readers.iter().collect();
    if unique_readers.len() > 100
        || unique_readers.len() != readers.len()
        || readers.iter().any(|reader| !valid_reader_id(reader))
    {
        return Err(bad("invalid or duplicate reader"));
    }
    Ok(())
}

async fn ensure_series_node(
    tx: &mut Transaction<'_, Postgres>,
    series: &str,
) -> Result<(), AppError> {
    sqlx::query("insert into graph.node (kind, key) values ('meeting_series', $1) on conflict (account, kind, key) do nothing")
        .bind(series).execute(&mut **tx).await.context("ensure meeting series node")?;
    Ok(())
}

async fn save_legacy_series(
    tx: &mut Transaction<'_, Postgres>,
    series: &str,
    title: &str,
    readers: &[String],
    properties: Option<&[Property]>,
    embedding: Option<&[f32]>,
) -> Result<u64, AppError> {
    check_series_metadata(title, readers)?;
    ensure_series_node(tx, series).await?;
    let result = sqlx::query(
        "insert into graph.meeting_series as s (series, node_id, title, readers, properties, embedding) \
         select $1,n.id,$2,$3,coalesce($4,'[]'::jsonb),$5 from graph.node n \
         where n.account = public.instance_account() and n.kind = 'meeting_series' and n.key = $1 \
         on conflict (account, series) do update set title=excluded.title, readers=excluded.readers, \
         properties=coalesce($4,s.properties), embedding=case when $4 is null then s.embedding else excluded.embedding end \
         where s.binding is null",
    )
    .bind(series).bind(title).bind(readers)
    .bind(properties.map(DbJson)).bind(embedding)
    .execute(&mut **tx).await.context("save legacy meeting series")?;
    Ok(result.rows_affected())
}

async fn save_imported_series(
    tx: &mut Transaction<'_, Postgres>,
    series: &str,
    input: &Import,
    importer: Option<&str>,
) -> Result<(), AppError> {
    let current: Option<(i64, bool, bool)> = sqlx::query_as(
        "select series_revision, cardinality(readers) > 0, \
         coalesce($2 = any(importers) and $2 = any(readers), false) from graph.meeting_series \
         where account = public.instance_account() and series = $1 and binding is not null",
    )
    .bind(series)
    .bind(importer)
    .fetch_optional(&mut **tx)
    .await
    .context("read meeting series revision")?;
    if importer.is_some() {
        if !matches!(current, Some((_, _, true))) {
            return Err(AppError::Client(
                StatusCode::FORBIDDEN,
                "meeting import permission required",
            ));
        }
        if input.series_title.is_some()
            || input.readers.is_some()
            || !input.removed_capture_ids.is_empty()
        {
            return Err(bad(
                "meeting import cannot change series registration or remove captures",
            ));
        }
    }
    match (current, input.series_revision) {
        (None, None) => {
            let title = input
                .series_title
                .as_deref()
                .ok_or_else(|| bad("series_title is required for legacy import"))?;
            let readers = input
                .readers
                .as_deref()
                .ok_or_else(|| bad("readers are required for legacy import"))?;
            save_legacy_series(
                tx,
                series,
                title,
                readers,
                Some(&input.series_properties),
                input.embeddings.series.as_deref(),
            )
            .await?;
        }
        (Some((revision, true, _)), Some(observed)) if revision == observed => {
            if importer.is_some()
                && input.series_properties.is_empty()
                && input.embeddings.series.is_none()
            {
                return Ok(());
            }
            sqlx::query(
                "update graph.meeting_series set properties = $2, embedding = $3 \
                        where account = public.instance_account() and series = $1",
            )
            .bind(series)
            .bind(DbJson(&input.series_properties))
            .bind(&input.embeddings.series)
            .execute(&mut **tx)
            .await
            .context("save meeting series evidence metadata")?;
        }
        _ => {
            return Err(AppError::Client(
                StatusCode::CONFLICT,
                "meeting series revision is stale or unavailable",
            ));
        }
    }
    Ok(())
}

pub(crate) async fn put(
    State(db): State<PgPool>,
    Extension(caller): Extension<Caller>,
    Path((series, occurrence)): Path<(String, String)>,
    actor: Actor,
    Json(input): Json<Import>,
) -> Result<Json<Value>, AppError> {
    if !key(&series) || !key(&occurrence) {
        return Err(bad("invalid series or occurrence key"));
    }
    let importer = graph_reader(&caller, &actor)?;
    input.validate()?;
    let mut tx = begin_series_write(&db, &actor, true).await?;
    save_imported_series(&mut tx, &series, &input, importer.as_deref()).await?;
    check_relations(
        &mut tx,
        input.ticket_links.iter().map(|link| link.relation.as_str()),
    )
    .await?;
    let node_key = format!("import/{series}/{occurrence}");
    sqlx::query("insert into graph.node (kind, key) values ('meeting', $1) on conflict (account, kind, key) do nothing")
        .bind(&node_key).execute(&mut *tx).await.context("ensure meeting node")?;
    let node_id: String = sqlx::query_scalar(
        "insert into graph.meeting_occurrence (series, occurrence, node_id, title, starts_at, ends_at, source_url, properties, embedding) \
         select $1,$2,n.id,$3,$4,$5,$6,$7,$8 from graph.node n \
         where n.account = public.instance_account() and n.kind = 'meeting' and n.key = $9 \
         on conflict (account, series, occurrence) do update set title=excluded.title, starts_at=excluded.starts_at, \
         ends_at=excluded.ends_at, source_url=excluded.source_url, properties=excluded.properties, embedding=excluded.embedding \
         returning node_id::text",
    )
    .bind(&series).bind(&occurrence).bind(&input.title).bind(input.starts_at).bind(input.ends_at)
    .bind(&input.source_url).bind(DbJson(&input.properties)).bind(&input.embeddings.occurrence)
    .bind(node_key).fetch_one(&mut *tx).await.context("save meeting occurrence")?;

    let unmatched_tickets = replace_evidence(&mut tx, &series, &occurrence, &input).await?;
    tx.commit().await.context("commit meeting snapshot")?;
    Ok(Json(
        json!({"series":series, "occurrence":occurrence, "node_id":node_id, "unmatched_tickets":unmatched_tickets}),
    ))
}

async fn check_relations<'a>(
    tx: &mut Transaction<'_, Postgres>,
    relations: impl Iterator<Item = &'a str>,
) -> Result<(), AppError> {
    let distinct: HashSet<_> = relations.collect();
    let known: i64 = sqlx::query_scalar(
        "select count(*) from graph.rel_shape where account = public.instance_account() \
         and src_kind = 'ticket' and dst_kind = 'meeting' and rel = any($1)",
    )
    .bind(distinct.iter().copied().collect::<Vec<_>>())
    .fetch_one(&mut **tx)
    .await
    .context("check meeting relations against ontology")?;
    if known as usize != distinct.len() {
        return Err(bad("unknown meeting relation"));
    }
    Ok(())
}

async fn replace_evidence(
    tx: &mut Transaction<'_, Postgres>,
    series: &str,
    occurrence: &str,
    input: &Import,
) -> Result<Vec<UnmatchedTicket>, AppError> {
    // Keep evidence for unchanged cues when another import omits it. The Teams worker
    // uses "Unknown" for a missing VTT speaker, while MCP can leave the speaker unset.
    let (retained_mentions, retained_links, provenance): (Value, Value, Value) = sqlx::query_as(
        "with prior as materialized (\
            select c.external_id,lower(c.source) = 'teams' as teams,c.segments,c.properties, \
              f.segments as fresh_segments,f.properties as fresh_properties \
            from graph.meeting_capture c \
            join jsonb_to_recordset($3) f(external_id text,source text,segments jsonb,properties jsonb) \
              on f.external_id = c.external_id \
              and (f.source = c.source or (lower(f.source) = 'teams' and lower(c.source) = 'teams')) \
            where c.account = public.instance_account() and c.series = $1 and c.occurrence = $2 and c.private_owner is null\
         ), compared_teams as materialized (\
            select p.external_id,coalesce(cues.unchanged,array[]::boolean[]) as unchanged \
            from prior p cross join lateral (\
              select array_agg(coalesce(\
                (a.segment - array['properties','embedding','speaker']) = \
                  (b.segment - array['properties','embedding','speaker']) \
                and nullif(a.segment->>'speaker','Unknown') is not distinct from nullif(b.segment->>'speaker','Unknown'), \
                false) order by idx) as unchanged \
              from jsonb_array_elements(p.segments) with ordinality a(segment,idx) \
              full join jsonb_array_elements(p.fresh_segments) with ordinality b(segment,idx) using (idx)\
            ) cues where p.teams\
         ) \
         select coalesce((select jsonb_agg(jsonb_build_object(\
            'legacy_id',m.legacy_id,'relation',m.relation,'capture_id',m.capture_id,\
            'segment_index',m.segment_index,'ticket_seq',m.ticket_seq)) \
            from graph.meeting_ticket_mention m join prior p on p.external_id = m.capture_id \
            left join compared_teams cues on cues.external_id = m.capture_id \
            where m.account = public.instance_account() and m.series = $1 and m.occurrence = $2 \
              and case when p.teams then cues.unchanged[m.segment_index + 1] \
                else (p.segments->m.segment_index) - array['properties','embedding'] \
                  = (p.fresh_segments->m.segment_index) - array['properties','embedding'] end), '[]'), \
         coalesce((select jsonb_agg(jsonb_build_object(\
            'ticket_seq',t.ticket_seq,'relation',t.relation,'capture_id',t.capture_id,\
            'segment_index',t.segment_index,'name',t.name,'properties',t.properties)) \
            from graph.meeting_ticket t join compared_teams cues on cues.external_id = t.capture_id \
            where t.account = public.instance_account() and t.series = $1 and t.occurrence = $2 \
              and t.private_owner is null and cues.unchanged[t.segment_index + 1]), '[]'), \
         coalesce((select jsonb_agg(jsonb_build_object('external_id',p.external_id,'properties',coalesce((\
            select jsonb_agg(old.property order by old.idx) from jsonb_array_elements(p.properties) \
              with ordinality as old(property,idx) \
            where old.property->>'key' in ('capture_started_at','capture_ended_at','capture_created_at', \
              'content_correlation_id','source_vtt_sha256') \
              and not exists (select from jsonb_array_elements(p.fresh_properties) f(property) \
                where f.property->>'key' = old.property->>'key') \
              and (old.property->>'key' <> 'source_vtt_sha256' or true = all(cues.unchanged))\
            ), '[]'))) from prior p join compared_teams cues using (external_id)), '[]')",
    )
    .bind(series)
    .bind(occurrence)
    .bind(DbJson(&input.captures))
    .fetch_one(&mut **tx)
    .await
    .context("keep meeting ticket evidence and Teams part provenance")?;
    // A provider can stop returning older captures. Replace evidence only for supplied captures and explicit tombstones.
    let touched: Vec<_> = input
        .captures
        .iter()
        .map(|capture| capture.external_id.as_str())
        .chain(input.removed_capture_ids.iter().map(String::as_str))
        .collect();
    sqlx::query("delete from graph.meeting_capture where account = public.instance_account() and series = $1 and occurrence = $2 and private_owner is null and external_id = any($3)")
        .bind(series).bind(occurrence).bind(&touched).execute(&mut **tx).await.context("reconcile meeting captures")?;
    sqlx::query(
        "insert into graph.meeting_capture (series, occurrence, external_id, source, segments, properties, embedding) \
         select $1,$2,c.external_id,c.source,c.segments,coalesce(p.properties,'[]') || c.properties,c.embedding \
         from jsonb_to_recordset($3) c(external_id text, source text, segments jsonb, properties jsonb, embedding real[]) \
         left join jsonb_to_recordset($4) p(external_id text, properties jsonb) using (external_id)",
    )
    .bind(series).bind(occurrence).bind(DbJson(&input.captures)).bind(DbJson(provenance))
    .execute(&mut **tx).await.context("save meeting captures")?;
    let captures: i64 = sqlx::query_scalar(
        "select count(*) from graph.meeting_capture where account = public.instance_account() and series = $1 and occurrence = $2 and private_owner is null",
    )
    .bind(series)
    .bind(occurrence)
    .fetch_one(&mut **tx)
    .await
    .context("count retained meeting captures")?;
    if captures > MAX_CAPTURES {
        return Err(bad("too many retained captures"));
    }
    sqlx::query(
        "insert into graph.meeting_ticket (series, occurrence, ticket_seq, relation, capture_id, segment_index, name, properties) \
         select $1,$2,t.ticket_seq,t.relation,t.capture_id,t.segment_index,t.name,t.properties \
         from jsonb_to_recordset($3) t(ticket_seq bigint,relation text,capture_id text,segment_index integer,name text,properties jsonb)",
    )
    .bind(series).bind(occurrence).bind(DbJson(retained_links))
    .execute(&mut **tx).await.context("restore matched Teams ticket evidence")?;
    sqlx::query(
        "with links as (\
             select l.*, t.seq from jsonb_to_recordset($3) l(legacy_id text, relation text, capture_id text, segment_index integer) \
             left join public.tickets t on t.legacy_id = l.legacy_id\
         ), carried as (\
             select r.legacy_id,r.relation,r.capture_id,r.segment_index,coalesce(l.seq,r.ticket_seq) as ticket_seq \
             from jsonb_to_recordset($4) r(legacy_id text, relation text, capture_id text, segment_index integer, ticket_seq bigint) \
             left join links l using (legacy_id,relation,capture_id,segment_index)\
         ), matched as (\
             insert into graph.meeting_ticket (series, occurrence, ticket_seq, relation, capture_id, segment_index) \
             select $1,$2,seq,relation,capture_id,segment_index from links where seq is not null \
             union all \
             select $1,$2,ticket_seq,relation,capture_id,segment_index from carried where ticket_seq is not null \
             on conflict do nothing\
         ) \
         insert into graph.meeting_ticket_mention (series, occurrence, legacy_id, relation, capture_id, segment_index, ticket_seq) \
         select $1,$2,l.legacy_id,l.relation,l.capture_id,l.segment_index,null::bigint from links l \
         where l.seq is null and not exists (select 1 from carried r where \
             (l.legacy_id,l.relation,l.capture_id,l.segment_index) = (r.legacy_id,r.relation,r.capture_id,r.segment_index)) \
         union all \
         select $1,$2,legacy_id,relation,capture_id,segment_index,ticket_seq from carried \
         on conflict do nothing",
    )
    .bind(series).bind(occurrence).bind(DbJson(&input.ticket_links)).bind(DbJson(retained_mentions))
    .execute(&mut **tx).await.context("save meeting ticket links")?;
    sqlx::query(
        "insert into graph.meeting_ticket_annotation (series, occurrence, ticket_seq, properties, embedding) \
         select $1,$2,t.seq,a.properties,a.embedding from jsonb_to_recordset($3) a(legacy_id text, properties jsonb, embedding real[]) \
         join public.tickets t on t.legacy_id = a.legacy_id \
         on conflict (account, series, occurrence, ticket_seq) do update set properties=excluded.properties, embedding=excluded.embedding",
    )
    .bind(series).bind(occurrence).bind(DbJson(&input.ticket_annotations))
    .execute(&mut **tx).await.context("save meeting ticket annotations")?;
    sqlx::query(
        "delete from graph.meeting_ticket_annotation a where a.account = public.instance_account() \
         and a.series = $1 and a.occurrence = $2 and not exists (\
             select 1 from graph.meeting_ticket t join graph.meeting_capture c \
             on (c.account,c.series,c.occurrence,c.external_id) = (t.account,t.series,t.occurrence,t.capture_id) \
             where (t.account,t.series,t.occurrence,t.ticket_seq) = (a.account,a.series,a.occurrence,a.ticket_seq) \
             and c.private_owner is null)",
    )
    .bind(series)
    .bind(occurrence)
    .execute(&mut **tx)
    .await
    .context("prune meeting ticket annotations without evidence")?;
    unmatched_tickets(tx, series, occurrence, None, false).await
}

#[derive(Serialize, sqlx::FromRow)]
struct UnmatchedTicket {
    legacy_id: String,
    relation: String,
    capture_id: String,
    segment_index: i32,
    start_ms: i64,
}

async fn unmatched_tickets(
    tx: &mut Transaction<'_, Postgres>,
    series: &str,
    occurrence: &str,
    capture_id: Option<&str>,
    include_private: bool,
) -> Result<Vec<UnmatchedTicket>, AppError> {
    sqlx::query_as(
        "select m.legacy_id,m.relation,m.capture_id,m.segment_index,(c.segments->m.segment_index->>'start_ms')::bigint start_ms \
         from graph.meeting_ticket_mention m join graph.meeting_capture c \
           on (c.account,c.series,c.occurrence,c.external_id) = (m.account,m.series,m.occurrence,m.capture_id) \
         where m.account = public.instance_account() and m.series = $1 and m.occurrence = $2 and m.ticket_seq is null \
           and ($3::text is null or m.capture_id = $3) and ($4 or c.private_owner is null) \
         order by m.capture_id,m.segment_index,m.legacy_id,m.relation",
    )
    .bind(series)
    .bind(occurrence)
    .bind(capture_id)
    .bind(include_private)
    .fetch_all(&mut **tx)
    .await
    .context("read unmatched meeting ticket mentions")
    .map_err(Into::into)
}

#[derive(Deserialize)]
pub(crate) struct ListFilter {
    series: Option<String>,
    ticket: Option<String>,
    offset: Option<i64>,
    limit: Option<i64>,
}

#[derive(Serialize, sqlx::FromRow)]
struct MeetingSummary {
    series: String,
    series_title: String,
    occurrence: String,
    title: String,
    starts_at: DateTime<Utc>,
    ends_at: Option<DateTime<Utc>>,
    source_url: Option<String>,
}

const MEETING_FIELDS: &str =
    "o.series,s.title as series_title,o.occurrence,o.title,o.starts_at,o.ends_at,o.source_url";
const MEETING_VISIBLE: &str = "from graph.meeting_occurrence o join graph.meeting_series s using (account, series) \
    where o.account = public.instance_account() and ($1::text is null or $1 = any(s.readers))";
const LIST_FILTER: &str = "and ($2::text is null or o.series = $2) and ($3::text is null or exists (\
    select 1 from graph.meeting_ticket mt join public.tickets t on t.seq = mt.ticket_seq \
    where (mt.account, mt.series, mt.occurrence) = (o.account, o.series, o.occurrence) and (t.code = $3 or lower(t.legacy_id) = $3)))";

pub(crate) fn bounds(
    offset: Option<i64>,
    limit: Option<i64>,
    default_limit: i64,
    max_limit: i64,
) -> Result<(i64, i64), AppError> {
    let (offset, limit) = (offset.unwrap_or(0), limit.unwrap_or(default_limit));
    if !(0..=1_000_000).contains(&offset) || !(1..=max_limit).contains(&limit) {
        return Err(bad("page parameters out of range"));
    }
    Ok((offset, limit))
}

pub(crate) fn graph_reader(caller: &Caller, actor: &Actor) -> Result<Option<String>, AppError> {
    let missing_identity =
        || AppError::Client(StatusCode::FORBIDDEN, "a verified sign-in is required");
    let reader = match caller.0.as_str() {
        CALLER => None,
        "hub-web" if matches!(actor.kind.as_str(), "human" | "agent") => Some(
            logins::login_user(actor)
                .filter(|id| valid_reader_id(id))
                .ok_or_else(missing_identity)?
                .to_owned(),
        ),
        _ => return Err(missing_identity()),
    };
    Ok(reader)
}

pub(crate) async fn read_scope(
    db: &PgPool,
    caller: &Caller,
    actor: &Actor,
) -> Result<(Transaction<'static, Postgres>, Option<String>), AppError> {
    let reader = graph_reader(caller, actor)?;
    let mut tx = db.begin().await.context("begin meeting read")?;
    sqlx::query("set transaction isolation level repeatable read read only")
        .execute(&mut *tx)
        .await
        .context("set meeting read snapshot")?;
    sqlx::query("select set_config('hub.actor', $1, true), set_config('hub.actor_kind', $2, true)")
        .bind(&actor.id)
        .bind(&actor.kind)
        .execute(&mut *tx)
        .await
        .context("set graph reader")?;
    Ok((tx, reader))
}

#[derive(Deserialize)]
pub(crate) struct SeriesFilter {
    series: Option<String>,
    offset: Option<i64>,
    limit: Option<i64>,
}

#[derive(Serialize, sqlx::FromRow)]
struct VisibleSeries {
    key: String,
    title: String,
    properties: Value,
    series_revision: i64,
}

pub(crate) async fn visible_series(
    State(db): State<PgPool>,
    Extension(caller): Extension<Caller>,
    actor: Actor,
    Query(filter): Query<SeriesFilter>,
) -> Result<Json<Value>, AppError> {
    if filter.series.as_deref().is_some_and(|s| !key(s)) {
        return Err(bad("invalid series filter"));
    }
    let (offset, limit) = bounds(filter.offset, filter.limit, 50, 100)?;
    let (mut tx, reader) = read_scope(&db, &caller, &actor).await?;
    let scope = "from graph.meeting_series where account = public.instance_account() \
        and ($1::text is null or $1 = any(readers)) and ($2::text is null or series = $2)";
    let items: Vec<VisibleSeries> = sqlx::query_as(&format!(
        "select series as key,title,properties,series_revision {scope} order by series limit $3 offset $4"
    ))
    .bind(&reader)
    .bind(&filter.series)
    .bind(limit)
    .bind(offset)
    .fetch_all(&mut *tx)
    .await
    .context("list visible meeting series")?;
    let total: i64 = sqlx::query_scalar(&format!("select count(*) {scope}"))
        .bind(&reader)
        .bind(&filter.series)
        .fetch_one(&mut *tx)
        .await
        .context("count visible meeting series")?;
    tx.commit().await.context("close meeting series list")?;
    Ok(Json(json!({"items":items, "total":total})))
}

pub(crate) async fn list(
    State(db): State<PgPool>,
    Extension(caller): Extension<Caller>,
    actor: Actor,
    Query(filter): Query<ListFilter>,
) -> Result<Json<Value>, AppError> {
    if filter.series.as_deref().is_some_and(|s| !key(s))
        || filter.ticket.as_deref().is_some_and(|t| !key(t))
    {
        return Err(bad("invalid series or ticket filter"));
    }
    let ticket = filter.ticket.as_deref().map(str::to_ascii_lowercase);
    let (offset, limit) = bounds(filter.offset, filter.limit, 50, 100)?;
    let (mut tx, owner) = read_scope(&db, &caller, &actor).await?;
    let query = format!(
        "select {MEETING_FIELDS} {MEETING_VISIBLE} {LIST_FILTER} order by o.starts_at desc,o.series,o.occurrence limit $4 offset $5"
    );
    let items: Vec<MeetingSummary> = sqlx::query_as(&query)
        .bind(&owner)
        .bind(&filter.series)
        .bind(&ticket)
        .bind(limit)
        .bind(offset)
        .fetch_all(&mut *tx)
        .await
        .context("list visible meetings")?;
    let count = format!("select count(*) {MEETING_VISIBLE} {LIST_FILTER}");
    let total: i64 = sqlx::query_scalar(&count)
        .bind(&owner)
        .bind(&filter.series)
        .bind(&ticket)
        .fetch_one(&mut *tx)
        .await
        .context("count visible meetings")?;
    tx.commit().await.context("close meeting list")?;
    Ok(Json(json!({"items":items, "total":total})))
}

#[derive(Deserialize)]
pub(crate) struct DetailFilter {
    #[serde(default)]
    include_transcript: bool,
    segment_offset: Option<i64>,
    segment_limit: Option<i64>,
}

#[derive(Serialize, sqlx::FromRow)]
struct Detail {
    #[serde(flatten)]
    #[sqlx(flatten)]
    summary: MeetingSummary,
    properties: Value,
    series_properties: Value,
}

#[derive(Clone, sqlx::FromRow)]
struct CaptureRow {
    node_id: i64,
    external_id: String,
    source: String,
    segment_count: i32,
    properties: Value,
    shared_teams: bool,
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
struct CaptureOutput {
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
    let (teams, other): (Vec<_>, Vec<_>) = rows.into_iter().partition(|row| row.shared_teams);
    let mut captures: Vec<_> = other.into_iter().map(CaptureOutput::from).collect();
    if let Some(representative) = teams.iter().min_by_key(|row| row.node_id) {
        let mut logical = CaptureOutput::from(representative.clone());
        let mut parts: Vec<_> = teams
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
        logical.source = "teams".to_owned();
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
fn legacy_teams_parts_keep_their_order_without_inventing_a_clock() {
    let part = |node_id: i64, external_id: &str| CaptureRow {
        node_id,
        external_id: external_id.to_owned(),
        source: "teams".to_owned(),
        segment_count: 2,
        properties: json!([{"key":"capture_started_at","value":"invalid time"}]),
        shared_teams: true,
    };
    let captures = project_captures(vec![part(13, "part-a"), part(12, "part-z")]);
    let [logical] = captures.as_slice() else {
        panic!("expected one Teams transcript");
    };
    assert_eq!(logical.node_id, "12");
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
        .flat_map(CaptureOutput::source_parts)
        .filter_map(|(external_id, part_start, part_count, _)| {
            let first_index = offset.max(part_start) - part_start;
            let end_index = (offset + limit).min(part_start + part_count) - part_start;
            (first_index < end_index).then_some(SegmentWindow {
                external_id,
                first_index,
                end_index,
            })
        })
        .collect();
    let mut pages: HashMap<_, _> = sqlx::query_as::<_, (String, DbJson<Vec<Value>>)>(
        "select c.external_id, coalesce((select jsonb_agg(
             (s.segment - 'embedding') || case when c.private_owner is null and lower(c.source) = 'teams'
                 then jsonb_build_object('capture_id',c.external_id,'segment_index',s.idx - 1)
                 else '{}'::jsonb end order by s.idx)
             from jsonb_array_elements(c.segments) with ordinality as s(segment,idx)
             where s.idx > w.first_index and s.idx <= w.end_index), '[]'::jsonb)
         from graph.meeting_capture c
         join jsonb_to_recordset($3) w(external_id text,first_index bigint,end_index bigint) using (external_id)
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

#[derive(Serialize, sqlx::FromRow)]
struct TicketLinkOutput {
    code: String,
    legacy_id: String,
    relation: String,
    capture_id: String,
    segment_index: i32,
}

#[derive(Serialize, sqlx::FromRow)]
struct TicketAnnotationOutput {
    code: String,
    legacy_id: String,
    properties: Value,
}

#[derive(Serialize)]
pub(crate) struct MeetingOutput {
    #[serde(flatten)]
    detail: Detail,
    captures: Vec<CaptureOutput>,
    ticket_links: Vec<TicketLinkOutput>,
    ticket_annotations: Vec<TicketAnnotationOutput>,
    unmatched_tickets: Vec<UnmatchedTicket>,
}

pub(crate) async fn detail(
    State(db): State<PgPool>,
    Extension(caller): Extension<Caller>,
    Path((series, occurrence)): Path<(String, String)>,
    actor: Actor,
    Query(filter): Query<DetailFilter>,
) -> Result<Json<MeetingOutput>, AppError> {
    if !key(&series) || !key(&occurrence) {
        return Err(bad("invalid series or occurrence key"));
    }
    let (offset, limit) = bounds(filter.segment_offset, filter.segment_limit, 50, 100)?;
    let (mut tx, owner) = read_scope(&db, &caller, &actor).await?;
    let query = format!(
        "select {MEETING_FIELDS},o.properties,s.properties as series_properties \
                        {MEETING_VISIBLE} and o.series = $2 and o.occurrence = $3"
    );
    let detail = sqlx::query_as(&query)
        .bind(&owner)
        .bind(&series)
        .bind(&occurrence)
        .fetch_optional(&mut *tx)
        .await
        .context("read visible meeting")?
        .ok_or(AppError::Client(StatusCode::NOT_FOUND, "meeting not found"))?;
    let rows = sqlx::query_as(
        "select c.node_id,c.external_id,c.source,jsonb_array_length(c.segments) as segment_count,c.properties, \
            c.private_owner is null and lower(c.source) = 'teams' as shared_teams \
         from graph.meeting_capture c join graph.node n on (n.account,n.id) = (c.account,c.node_id) \
         where c.account = public.instance_account() and c.series = $1 and c.occurrence = $2 and n.retired_at is null",
    )
    .bind(&series).bind(&occurrence)
    .fetch_all(&mut *tx).await.context("read visible meeting captures")?;
    let mut captures = project_captures(rows);
    if filter.include_transcript {
        load_capture_segments(&mut tx, &series, &occurrence, &mut captures, offset, limit).await?;
    }
    let ticket_links = sqlx::query_as(
        "select t.code,t.legacy_id,l.relation,l.capture_id,l.segment_index \
         from graph.meeting_ticket l join public.tickets t on t.seq = l.ticket_seq \
         where l.account = public.instance_account() and l.series = $1 and l.occurrence = $2 and t.legacy_id is not null \
         order by l.capture_id,l.segment_index,t.code,l.relation",
    )
    .bind(&series).bind(&occurrence).fetch_all(&mut *tx).await.context("read visible meeting links")?;
    let ticket_annotations = sqlx::query_as(
        "select t.code,t.legacy_id,a.properties \
         from graph.meeting_ticket_annotation a join public.tickets t on t.seq = a.ticket_seq \
         where a.account = public.instance_account() and a.series = $1 and a.occurrence = $2 and t.legacy_id is not null \
         order by t.code",
    )
    .bind(&series).bind(&occurrence).fetch_all(&mut *tx).await.context("read visible meeting annotations")?;
    let unmatched_tickets = unmatched_tickets(&mut tx, &series, &occurrence, None, true).await?;
    tx.commit().await.context("close meeting detail")?;
    Ok(Json(MeetingOutput {
        detail,
        captures,
        ticket_links,
        ticket_annotations,
        unmatched_tickets,
    }))
}

#[derive(Deserialize)]
pub(crate) struct TicketFilter {
    project: String,
    offset: Option<i64>,
    limit: Option<i64>,
}

#[derive(Serialize, sqlx::FromRow)]
struct CatalogTicket {
    code: String,
    legacy_id: String,
    summary: String,
}

pub(crate) async fn tickets(
    State(db): State<PgPool>,
    Query(filter): Query<TicketFilter>,
) -> Result<Json<Value>, AppError> {
    if !valid_project(&filter.project) {
        return Err(bad("invalid project slug"));
    }
    let (offset, limit) = bounds(filter.offset, filter.limit, 200, 500)?;
    let items: Vec<CatalogTicket> = sqlx::query_as(
        "select code,legacy_id,summary from public.tickets \
         where project = $1 and legacy_id is not null order by seq limit $2 offset $3",
    )
    .bind(&filter.project)
    .bind(limit)
    .bind(offset)
    .fetch_all(&db)
    .await
    .context("read meeting ticket catalog")?;
    let total: i64 = sqlx::query_scalar(
        "select count(*) from public.tickets where project = $1 and legacy_id is not null",
    )
    .bind(&filter.project)
    .fetch_one(&db)
    .await
    .context("count meeting ticket catalog")?;
    Ok(Json(json!({"items":items, "total":total})))
}
