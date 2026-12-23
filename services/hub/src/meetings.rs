//! Source snapshots of meetings. The transcript and its ticket links share the series reader grants.

use std::collections::HashSet;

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
    transcripts::{
        self, Capture, CaptureOutput, Property, TicketLinkInput, UnmatchedTicket, check_embedding,
        check_properties, clean, unmatched_tickets,
    },
    tx::{self, Actor},
    valid_project,
};

pub(crate) mod graph;

pub(crate) const CALLER: &str = "hub-meetings";
pub(crate) const SERIES_PATH: &str = "/api/meeting-series";
pub(crate) const VISIBLE_SERIES_PATH: &str = "/api/meetings/series";
pub(crate) const TICKETS_PATH: &str = "/api/meetings/tickets";
pub(crate) const BODY_LIMIT: usize = 16 * 1024 * 1024;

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

pub(crate) fn key(value: &str) -> bool {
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
        if self.ticket_annotations.len() > 500 {
            return Err(bad("too many captures, ticket links or annotations"));
        }
        transcripts::validate_shared(
            &self.captures,
            &self.removed_capture_ids,
            &self.ticket_links,
        )?;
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

pub(crate) async fn begin_series_write(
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
         properties=coalesce($4,s.properties), embedding=coalesce(excluded.embedding, \
           case when s.title = excluded.title then s.embedding end) \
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
                && (!input.series_properties.is_empty() || input.embeddings.series.is_some())
            {
                return Err(bad("meeting import cannot change series evidence metadata"));
            }
            if input.series_properties.is_empty() && input.embeddings.series.is_none() {
                return Ok(());
            }
            sqlx::query(
                "update graph.meeting_series s set properties = coalesce((\
                    select jsonb_agg(latest.property order by latest.idx) from (\
                        select distinct on (property->>'key') property,idx \
                        from jsonb_array_elements(s.properties || $2) with ordinality as combined(property,idx) \
                        where property->>'key' <> 'recurring' and not (n.properties ? (property->>'key')) \
                        order by property->>'key',idx desc\
                    ) latest\
                 ), '[]'), embedding = coalesce($3,s.embedding) \
                 from graph.node n where (n.account,n.id) = (s.account,s.node_id) \
                 and s.account = public.instance_account() and s.series = $1",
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
        "insert into graph.meeting_occurrence as stored (series, occurrence, node_id, title, starts_at, ends_at, source_url, properties, embedding) \
         select $1,$2,n.id,$3,$4,$5,$6,$7,$8 from graph.node n \
         where n.account = public.instance_account() and n.kind = 'meeting' and n.key = $9 \
         on conflict (account, series, occurrence) do update set title=excluded.title, starts_at=excluded.starts_at, \
         ends_at=excluded.ends_at, source_url=excluded.source_url, properties=excluded.properties, \
         embedding=coalesce(excluded.embedding,case when stored.title = excluded.title then stored.embedding end) \
         returning node_id::text",
    )
    .bind(&series).bind(&occurrence).bind(&input.title).bind(input.starts_at).bind(input.ends_at)
    .bind(&input.source_url).bind(DbJson(&input.properties)).bind(&input.embeddings.occurrence)
    .bind(node_key).fetch_one(&mut *tx).await.context("save meeting occurrence")?;

    let shared = transcripts::import_shared(
        &mut tx,
        &series,
        &occurrence,
        &input.captures,
        &input.removed_capture_ids,
        &input.ticket_links,
    )
    .await?;
    if shared.source_text_changed && input.embeddings.occurrence.is_none() {
        sqlx::query(
            "update graph.meeting_occurrence set embedding = null \
             where account = public.instance_account() and series = $1 and occurrence = $2 and embedding is not null",
        )
        .bind(&series)
        .bind(&occurrence)
        .execute(&mut *tx)
        .await
        .context("clear occurrence embedding after source text changes")?;
    }
    save_ticket_annotations(&mut tx, &series, &occurrence, &input.ticket_annotations).await?;
    tx.commit().await.context("commit meeting snapshot")?;
    Ok(Json(
        json!({"series":series, "occurrence":occurrence, "node_id":node_id, "unmatched_tickets":shared.unmatched_tickets}),
    ))
}

pub(crate) async fn check_relations<'a>(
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

async fn save_ticket_annotations(
    tx: &mut Transaction<'_, Postgres>,
    series: &str,
    occurrence: &str,
    annotations: &[TicketAnnotationInput],
) -> Result<(), AppError> {
    sqlx::query(
        "insert into graph.meeting_ticket_annotation as stored (series, occurrence, ticket_seq, properties, embedding) \
         select $1,$2,t.seq,a.properties,a.embedding from jsonb_to_recordset($3) a(legacy_id text, properties jsonb, embedding real[]) \
         join public.tickets t on t.legacy_id = a.legacy_id \
         on conflict (account, series, occurrence, ticket_seq) do update set properties=excluded.properties, \
             embedding=coalesce(excluded.embedding,stored.embedding)",
    )
    .bind(series).bind(occurrence).bind(DbJson(annotations))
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
    Ok(())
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
    tx::set_identity(&mut tx, actor).await?;
    Ok((tx, reader))
}

pub(crate) async fn read_graph_scope(
    db: &PgPool,
    caller: &Caller,
    actor: &Actor,
) -> Result<(Transaction<'static, Postgres>, String), AppError> {
    let (mut tx, reader) = read_scope(db, caller, actor).await?;
    let reader = reader.ok_or(AppError::Client(
        StatusCode::FORBIDDEN,
        "a verified sign-in is required",
    ))?;
    tx::require_graph_scope(&mut tx).await?;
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
    let items: Vec<VisibleSeries> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "select series as key,title,properties,series_revision {scope} order by series limit $3 offset $4"
    )))
    .bind(&reader)
    .bind(&filter.series)
    .bind(limit)
    .bind(offset)
    .fetch_all(&mut *tx)
    .await
    .context("list visible meeting series")?;
    let total: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!("select count(*) {scope}")))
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
    let items: Vec<MeetingSummary> = sqlx::query_as(sqlx::AssertSqlSafe(query))
        .bind(&owner)
        .bind(&filter.series)
        .bind(&ticket)
        .bind(limit)
        .bind(offset)
        .fetch_all(&mut *tx)
        .await
        .context("list visible meetings")?;
    let count = format!("select count(*) {MEETING_VISIBLE} {LIST_FILTER}");
    let total: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(count))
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
    let detail = sqlx::query_as(sqlx::AssertSqlSafe(query))
        .bind(&owner)
        .bind(&series)
        .bind(&occurrence)
        .fetch_optional(&mut *tx)
        .await
        .context("read visible meeting")?
        .ok_or(AppError::Client(StatusCode::NOT_FOUND, "meeting not found"))?;
    let captures = transcripts::read(
        &mut tx,
        &series,
        &occurrence,
        filter.include_transcript.then_some((offset, limit)),
    )
    .await?;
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
