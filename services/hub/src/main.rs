mod adopt;
mod callers;
mod capacity;
#[cfg(test)]
mod circle_policy_seed_pg_tests;
#[cfg(test)]
mod circles_pg_tests;
mod comments;
#[cfg(test)]
mod comments_pg_tests;
// Critical chain computation: parts of the module (Plan::buffer, fixture parsing) are used only by tests and the next stage (pages).
#[allow(dead_code)]
mod ccpm;
mod config;
mod datalog;
mod delivery_graph;
mod directory_identity;
mod documents;
mod graph;
mod graph_events;
mod graph_records;
mod graph_view;
mod handoffs;
mod jira_sprint_sync;
mod jira_sprint_workflow;
mod logins;
mod mailbox;
mod meeting_grants;
mod meeting_knowledge;
mod meetings;
mod migrations;
#[cfg(test)]
mod object_numbers_pg_tests;
mod ontology;
#[cfg(test)]
mod ontology_edits_pg_tests;
mod people;
#[cfg(test)]
mod pg_tests;
mod plan;
mod plan_seed;
#[cfg(test)]
mod private_transcript_rls_pg_tests;
#[cfg(test)]
mod project_graph_pg_tests;
mod property_graph;
mod query;
#[cfg(test)]
mod scoped_domain_pg_tests;
mod seed;
mod telemetry;
mod ticket_seed;
mod tracker;
mod tracker_oauth;
mod transcripts;
mod tx;
mod virtual_teams;

use std::net::SocketAddr;

use anyhow::Context;
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, patch, post, put},
};
use serde::{Deserialize, Serialize};
use sqlx::{
    PgPool,
    postgres::{PgConnectOptions, PgDatabaseError, PgPoolOptions},
};
use tokio::signal::unix::{SignalKind, signal};
use tracing::Instrument;

/// List row: no body, so a list of a thousand tickets stays light.
#[derive(Serialize, sqlx::FromRow)]
struct TicketRow {
    seq: i64,
    project: String,
    code: String,
    summary: String,
    status: String,
    priority: Option<String>,
    tags: Vec<String>,
    created_at: chrono::DateTime<chrono::Utc>,
    updated_at: chrono::DateTime<chrono::Utc>,
}

#[derive(Serialize, sqlx::FromRow)]
struct Ticket {
    seq: i64,
    project: String,
    code: String,
    summary: String,
    status: String,
    priority: Option<String>,
    tags: Vec<String>,
    body: String,
    transcript_ref: Option<String>,
    created_at: chrono::DateTime<chrono::Utc>,
    updated_at: chrono::DateTime<chrono::Utc>,
    due_on: Option<String>,
    waiting_for: Option<String>,
    repeat_every: Option<String>,
}

const TICKET_COLUMNS: &str = "seq, project, code, summary, status, priority, tags, body, transcript_ref, created_at, updated_at, \
     due_on::text, waiting_for, repeat_every";

/// Who took a ticket into work (view ticket_holder).
#[derive(Serialize, sqlx::FromRow)]
struct Holder {
    holder: String,
    session: Option<String>,
    since: chrono::DateTime<chrono::Utc>,
}

#[derive(Serialize, sqlx::FromRow)]
struct DocumentRef {
    repo: String,
    path: String,
    role: String,
    title: String,
    rel: String,
}

#[derive(Serialize)]
struct TicketDetail {
    #[serde(flatten)]
    ticket: Ticket,
    documents: Vec<DocumentRef>,
    holder: Option<Holder>,
    /// Assignee and components from graph edges.
    #[serde(flatten)]
    fields: people::TicketFields,
}

/// Create and update response: the ticket with its assignee and components. MCP tells the new hub from the old one
/// by the components field: the old one silently skips assignee and components.
#[derive(Serialize)]
struct TicketOut {
    #[serde(flatten)]
    ticket: Ticket,
    #[serde(flatten)]
    fields: people::TicketFields,
}

#[derive(Deserialize)]
struct NewTicket {
    // Option: a missing field or null gives 400 with a clear message, not 422 from JSON parsing.
    #[serde(default)]
    project: Option<String>,
    /// Without a code the hub assigns one from the ticket number (like the old Roadmap: 1, 2, ..., z, 10, ...).
    #[serde(default)]
    code: Option<String>,
    summary: String,
    #[serde(default)]
    body: String,
    #[serde(default)]
    priority: Option<String>,
    #[serde(default)]
    tags: Vec<String>,
    /// Assignee handle; missing or null: no assignee.
    #[serde(default)]
    assignee: Option<String>,
    /// Component slugs.
    #[serde(default)]
    components: Option<Vec<String>>,
    properties: Option<serde_json::Value>,
}

/// Ticket update: only the given fields change. priority: null clears the priority.
#[derive(Deserialize, Default)]
struct TicketPatch {
    project: Option<String>,
    summary: Option<String>,
    status: Option<String>,
    body: Option<String>,
    #[serde(default, deserialize_with = "some_or_null")]
    priority: Option<Option<String>>,
    tags: Option<Vec<String>>,
    /// Assignee: no field (leave as is), null (clear) or a handle.
    #[serde(default, deserialize_with = "some_or_null")]
    assignee: Option<Option<String>>,
    /// The full set of components: extra ones are removed, missing ones are added.
    components: Option<Vec<String>>,
    properties: Option<serde_json::Value>,
    /// The day the ticket is due, YYYY-MM-DD: no field (leave as is) or null (clear).
    #[serde(default, deserialize_with = "some_or_null")]
    due_on: Option<Option<String>>,
    /// The next ticket after this one is done, P7D, P2W, P1M or P1Y: no field (leave as is) or null (clear).
    #[serde(default, deserialize_with = "some_or_null")]
    repeat_every: Option<Option<String>>,
    /// Handle of the person whose answer the ticket waits for: no field (leave as is) or null (clear).
    #[serde(default, deserialize_with = "some_or_null")]
    waiting_for: Option<Option<String>>,
    /// Atomically record the initial remaining duration when starting scheduled work.
    remaining_hd: Option<i64>,
    /// Refuse with ticket_changed when the ticket changed after this updated_at, so an edit loses no parallel write.
    if_updated_at: Option<chrono::DateTime<chrono::Utc>>,
}

// Distinguishes "no field" (None) from "priority: null" (Some(None)).
fn some_or_null<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<Option<String>>, D::Error> {
    Option::<String>::deserialize(d).map(Some)
}

const REPEAT_RULE: &str = "repeat: P and a number of D, W, M or Y, such as P2W";

fn valid_repeat(every: &str) -> bool {
    every
        .strip_prefix('P')
        .and_then(|r| r.strip_suffix(['D', 'W', 'M', 'Y']))
        .is_some_and(|n| {
            (1..=3).contains(&n.len())
                && !n.starts_with('0')
                && n.bytes().all(|b| b.is_ascii_digit())
        })
}

const DUE_RULE: &str = "due date: a day as YYYY-MM-DD";

/// One spelling per day, so that the same day is the same fact.
fn valid_day(day: &str) -> bool {
    use chrono::Datelike;
    chrono::NaiveDate::parse_from_str(day, "%Y-%m-%d")
        .is_ok_and(|d| (1..=9999).contains(&d.year()) && d.to_string() == day)
}

#[derive(Debug)]
enum AppError {
    Client(StatusCode, &'static str),
    /// Error with a JSON body (`{"error": ...}`): for graph responses parsed by MCP and the pages.
    Json(StatusCode, serde_json::Value),
    Internal(anyhow::Error),
}

impl<E: Into<anyhow::Error>> From<E> for AppError {
    fn from(err: E) -> Self {
        Self::Internal(err.into())
    }
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        match self {
            Self::Client(status, msg) => (status, msg).into_response(),
            Self::Json(status, body) => (status, Json(body)).into_response(),
            Self::Internal(err) => {
                if let Some(sqlx::Error::Database(cause)) = err.downcast_ref::<sqlx::Error>() {
                    match cause.code().as_deref() {
                        Some("P0R01") => {
                            let missing: Vec<String> = cause.try_downcast_ref::<PgDatabaseError>()
                                .and_then(PgDatabaseError::detail)
                                .and_then(|detail| serde_json::from_str(detail).ok())
                                .unwrap_or_default();
                            return (StatusCode::CONFLICT, Json(serde_json::json!({
                                "error":"ticket_not_ready", "message":cause.message(), "missing":missing
                            }))).into_response();
                        }
                        Some("PLADM") => {
                            let tickets: Vec<serde_json::Value> = cause.try_downcast_ref::<PgDatabaseError>()
                                .and_then(PgDatabaseError::detail)
                                .and_then(|detail| serde_json::from_str(detail).ok())
                                .unwrap_or_default();
                            return (StatusCode::CONFLICT, Json(serde_json::json!({
                                "error":"scope_not_ready", "tickets":tickets
                            }))).into_response();
                        }
                        Some("GPRVL") => return (
                            StatusCode::UNPROCESSABLE_ENTITY,
                            Json(serde_json::json!({"error":"ontology_validation", "message":cause.message()})),
                        ).into_response(),
                        // 42501: a row security policy refused the write.
                        Some("GRCIR") | Some("GRDEN") | Some("42501") => return (
                            StatusCode::FORBIDDEN, "graph write not authorized",
                        ).into_response(),
                        _ => (),
                    }
                }
                // {:#} on anyhow prints the whole chain of causes on one line.
                tracing::error!(error = format!("{err:#}"), "request failed");
                (StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response()
            }
        }
    }
}

fn bad(msg: &'static str) -> AppError {
    AppError::Client(StatusCode::BAD_REQUEST, msg)
}

#[derive(Deserialize)]
struct TicketFilter {
    project: Option<String>,
    status: Option<String>,
}

#[derive(Serialize, sqlx::FromRow)]
struct ProjectCount {
    project: String,
    tickets: i64,
}

/// Project name: lowercase Latin letters, digits and hyphens, up to 40 characters (same as the database check).
fn valid_project(p: &str) -> bool {
    let b = p.as_bytes();
    !b.is_empty()
        && b.len() <= 40
        && (b[0].is_ascii_lowercase() || b[0].is_ascii_digit())
        && b.iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
}

fn valid_status(s: &str) -> bool {
    matches!(s, "open" | "doing" | "done" | "cancelled")
}

fn valid_priority(p: &str) -> bool {
    matches!(p, "p0" | "p1" | "p2" | "p3")
}

/// Ticket code from its number: the number in base 32 with an alphabet without i, l, o, u (like the old Roadmap).
const CODE_ALPHABET: &[u8; 32] = b"0123456789abcdefghjkmnpqrstvwxyz";

fn code_for(seq: i64) -> String {
    let mut n = seq.max(0) as u64;
    let mut out = Vec::new();
    loop {
        out.push(CODE_ALPHABET[(n % 32) as usize]);
        n /= 32;
        if n == 0 {
            break;
        }
    }
    out.reverse();
    String::from_utf8(out).expect("ascii")
}

fn valid_tags(tags: &[String]) -> bool {
    tags.len() <= 30 && tags.iter().all(|t| !t.trim().is_empty() && t.len() <= 60)
}

fn non_empty(v: Option<&str>) -> Option<&str> {
    v.map(str::trim).filter(|p| !p.is_empty())
}

async fn list_tickets(
    State(db): State<PgPool>,
    actor: tx::Actor,
    Query(filter): Query<TicketFilter>,
) -> Result<Json<Vec<TicketRow>>, AppError> {
    let project = non_empty(filter.project.as_deref());
    if project.is_some_and(|p| !valid_project(p)) {
        return Err(bad("bad project name"));
    }
    let status = non_empty(filter.status.as_deref());
    if status.is_some_and(|s| !valid_status(s)) {
        return Err(bad("status: open, doing, done or cancelled"));
    }
    let mut tx = tx::begin_graph(&db, &actor).await?;
    let rows = sqlx::query_as(
        "select seq, project, code, summary, status, priority, tags, created_at, updated_at from tickets \
         where ($1::text is null or project = $1) and ($2::text is null or status = $2) order by seq desc",
    )
    .bind(project)
    .bind(status)
    .fetch_all(&mut *tx)
    .instrument(telemetry::db_span("select tickets"))
    .await
    .context("select tickets")?;
    Ok(Json(rows))
}

async fn get_ticket(
    State(db): State<PgPool>,
    actor: tx::Actor,
    Path(code): Path<String>,
) -> Result<Json<TicketDetail>, AppError> {
    let mut tx = tx::begin_graph(&db, &actor).await?;
    let ticket: Option<Ticket> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "select {TICKET_COLUMNS} from tickets where code = $1"
    )))
    .bind(&code)
    .fetch_optional(&mut *tx)
    .instrument(telemetry::db_span("select ticket"))
    .await
    .context("select ticket")?;
    let Some(ticket) = ticket else {
        return Err(AppError::Client(StatusCode::NOT_FOUND, "no such ticket"));
    };
    let documents = sqlx::query_as(
        "select d.repo, d.path, d.role, d.title, l.rel from ticket_documents l \
         join documents d on d.repo = l.repo and d.path = l.path \
         where l.ticket_seq = $1 and l.valid_to is null order by d.path",
    )
    .bind(ticket.seq)
    .fetch_all(&mut *tx)
    .instrument(telemetry::db_span("select ticket documents"))
    .await
    .context("select ticket documents")?;
    let holder =
        sqlx::query_as("select holder, session, since from ticket_holder where ticket_seq = $1")
            .bind(ticket.seq)
            .fetch_optional(&mut *tx)
            .instrument(telemetry::db_span("select ticket holder"))
            .await
            .context("select ticket holder")?;
    let fields = people::ticket_fields(&mut *tx, ticket.seq).await?;
    Ok(Json(TicketDetail {
        ticket,
        documents,
        holder,
        fields,
    }))
}

/// Write history of a ticket, newest first, at most 200 rows: the `ticket_change` journal (fields, creation, links
/// as `edge:<rel>`) and the estimate and WSJF versions (`estimate`, `wsjf`, `new` is the version), each with its
/// actor and the provenance `meta` of its transaction (tx.rs). `version` names a change of the text whose previous text
/// is kept (`/history/{id}`).
async fn ticket_history(
    State(db): State<PgPool>,
    actor: tx::Actor,
    Path(code): Path<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    let mut tx = tx::begin_graph(&db, &actor).await?;
    let version = |table: &str, field: &str| {
        format!(
            "select valid_from, '{field}', null::jsonb, to_jsonb(v) - 'id' - 'account' - 'ticket_seq' - 'valid_from' \
             - 'valid_to' - 'actor' - 'actor_kind' - 'closed_by' - 'meta', actor, actor_kind, meta, null::bigint \
             from {table} v where v.ticket_seq = t.seq"
        )
    };
    let rows: Option<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "select coalesce((select json_agg(h order by h.at desc) from ( \
           select * from ( \
             select c.at, c.field, c.old, c.new, c.actor, c.actor_kind, c.meta, \
                    case when c.body_before is not null then c.id end as version from ticket_change c where c.ticket_seq = t.seq \
             union all {} union all {}) h(at, field, old, new, actor, actor_kind, meta, version) \
           order by h.at desc limit 200) h), '[]')::text \
         from tickets t where t.code = $1",
        version("plan.ticket_estimate", "estimate"),
        version("plan.ticket_wsjf", "wsjf"),
    )))
    .bind(&code)
    .fetch_optional(&mut *tx)
    .instrument(telemetry::db_span("select ticket history"))
    .await
    .context("select ticket history")?;
    let Some(rows) = rows else {
        return Err(AppError::Client(StatusCode::NOT_FOUND, "no such ticket"));
    };
    Ok(Json(
        serde_json::from_str(&rows).context("parse ticket history")?,
    ))
}

async fn list_projects(
    State(db): State<PgPool>,
    actor: tx::Actor,
) -> Result<Json<Vec<ProjectCount>>, AppError> {
    let mut tx = tx::begin_graph(&db, &actor).await?;
    let rows = sqlx::query_as(
        "select project, count(*) as tickets from tickets group by project order by project",
    )
    .fetch_all(&mut *tx)
    .instrument(telemetry::db_span("select projects"))
    .await
    .context("select projects")?;
    Ok(Json(rows))
}

async fn create_ticket(
    State(db): State<PgPool>,
    actor: tx::Actor,
    Json(new): Json<NewTicket>,
) -> Result<(StatusCode, Json<TicketOut>), AppError> {
    graph::check_properties(new.properties.as_ref())?;
    let project = new.project.as_deref().unwrap_or("").trim();
    let summary = new.summary.trim();
    if project.is_empty() || summary.is_empty() {
        return Err(bad("project and summary are required"));
    }
    if !valid_project(project) {
        return Err(bad(
            "project: lowercase latin letters, digits and dashes, up to 40",
        ));
    }
    let priority = non_empty(new.priority.as_deref());
    if priority.is_some_and(|p| !valid_priority(p)) {
        return Err(bad("priority: p0, p1, p2 or p3"));
    }
    if !valid_tags(&new.tags) {
        return Err(bad("tags: up to 30, each 1 to 60 bytes"));
    }
    let tags: Vec<&str> = new.tags.iter().map(|t| t.trim()).collect();
    let mut fields = people::Fields {
        assignee: new.assignee.clone().map(Some),
        components: new.components.clone(),
    };
    fields.check()?;
    // An explicit code (the field is present but empty) is an error; without the field the hub assigns the code.
    let manual = match new.code.as_deref().map(str::trim) {
        Some("") => return Err(bad("code is empty; omit it to get one by number")),
        other => other,
    };
    // The number is taken up front so that the code derived from it goes into the same insert. If the assigned code is
    // already taken by a code set by hand, the next number is taken. Each attempt runs in its own transaction with an
    // actor: an insert error aborts the transaction.
    for _ in 0..5 {
        let mut tx = tx::begin_graph(&db, &actor).await?;
        let (seq,): (i64,) =
            sqlx::query_as("select nextval(pg_get_serial_sequence('tickets', 'seq'))")
                .fetch_one(&mut *tx)
                .instrument(telemetry::db_span("next ticket seq"))
                .await
                .context("next ticket seq")?;
        let code = manual.map_or_else(|| code_for(seq), str::to_owned);
        // No RETURNING: the read policy needs the ticket projection, which an AFTER trigger creates.
        let row = sqlx::query(
            "insert into tickets (seq, project, code, summary, body, priority, tags) overriding system value \
             values ($1, $2, $3, $4, $5, $6, $7)",
        )
        .bind(seq)
        .bind(project)
        .bind(&code)
        .bind(summary)
        .bind(new.body.trim())
        .bind(priority)
        .bind(&tags)
        .execute(&mut *tx)
        .instrument(telemetry::db_span("insert ticket"))
        .await;
        match row {
            Ok(_) => {
                let ticket: Ticket = sqlx::query_as(sqlx::AssertSqlSafe(format!(
                    "select {TICKET_COLUMNS} from tickets where seq = $1"
                )))
                .bind(seq)
                .fetch_one(&mut *tx)
                .await
                .context("select new ticket")?;
                set_ticket_properties(&mut tx, ticket.seq, new.properties.as_ref()).await?;
                // Assignee and components in the same transaction: an unknown person cancels the creation too.
                people::apply(&mut tx, ticket.seq, &fields).await?;
                let fields = people::ticket_fields(&mut *tx, ticket.seq).await?;
                tx.commit().await.context("commit ticket")?;
                return Ok((StatusCode::CREATED, Json(TicketOut { ticket, fields })));
            }
            Err(sqlx::Error::Database(e)) if e.is_unique_violation() && manual.is_none() => {
                continue;
            }
            Err(sqlx::Error::Database(e)) if e.is_unique_violation() => {
                return Err(AppError::Client(
                    StatusCode::CONFLICT,
                    "code already exists",
                ));
            }
            Err(e) => return Err(anyhow::Error::new(e).context("insert ticket").into()),
        }
    }
    Err(anyhow::anyhow!("no free ticket code after 5 tries").into())
}

async fn update_ticket(
    State(db): State<PgPool>,
    actor: tx::Actor,
    Path(code): Path<String>,
    Json(patch): Json<TicketPatch>,
) -> Result<Json<TicketOut>, AppError> {
    graph::check_properties(patch.properties.as_ref())?;
    let project = patch.project.as_deref().map(str::trim);
    if project.is_some_and(|p| !valid_project(p)) {
        return Err(bad(
            "project: lowercase latin letters, digits and dashes, up to 40",
        ));
    }
    let summary = patch.summary.as_deref().map(str::trim);
    if summary == Some("") {
        return Err(bad("summary is empty"));
    }
    let status = patch.status.as_deref().map(str::trim);
    if status.is_some_and(|s| !valid_status(s)) {
        return Err(bad("status: open, doing, done or cancelled"));
    }
    if patch
        .remaining_hd
        .is_some_and(|hd| status != Some("doing") || !(1..=1000).contains(&hd))
    {
        return Err(bad(
            "remaining_hd: 1 to 1000 working half-days with status doing",
        ));
    }
    let priority = patch.priority.as_ref().map(|p| non_empty(p.as_deref()));
    if priority.flatten().is_some_and(|p| !valid_priority(p)) {
        return Err(bad("priority: p0, p1, p2 or p3"));
    }
    if patch.tags.as_deref().is_some_and(|t| !valid_tags(t)) {
        return Err(bad("tags: up to 30, each 1 to 60 bytes"));
    }
    let due = patch.due_on.as_ref().map(|d| non_empty(d.as_deref()));
    if due.flatten().is_some_and(|d| !valid_day(d)) {
        return Err(bad(DUE_RULE));
    }
    let repeat = patch.repeat_every.as_ref().map(|r| non_empty(r.as_deref()));
    if repeat.flatten().is_some_and(|r| !valid_repeat(r)) {
        return Err(bad(REPEAT_RULE));
    }
    let waiting = patch.waiting_for.as_ref().map(|w| non_empty(w.as_deref()));
    let tags: Option<Vec<&str>> = patch
        .tags
        .as_ref()
        .map(|t| t.iter().map(|x| x.trim()).collect());
    let mut fields = people::Fields {
        assignee: patch.assignee.clone(),
        components: patch.components.clone(),
    };
    fields.check()?;
    let mut tx = tx::begin_graph(&db, &actor).await?;
    if waiting.flatten().is_some() {
        // The same person again is fine, even one who left since: the other fields must stay editable.
        let same: Option<(bool,)> = sqlx::query_as(
            "select waiting_for is not distinct from $2 from tickets where code = $1",
        )
        .bind(&code)
        .bind(waiting.flatten())
        .fetch_optional(&mut *tx)
        .instrument(telemetry::db_span("select waiting person"))
        .await
        .context("select waiting person")?;
        if same == Some((false,)) {
            people::check_waiting(&mut tx, waiting.flatten()).await?;
        }
    }
    let row: Option<Ticket> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "update tickets set \
            project = coalesce($2, project), summary = coalesce($3, summary), status = coalesce($4, status), \
            body = coalesce($5, body), priority = case when $6 then $7 else priority end, \
            tags = coalesce($8, tags), updated_at = now(), \
            due_on = case when $10 then $11::date else due_on end, \
            waiting_for = case when $12 then $13 else waiting_for end, \
            repeat_every = case when $14 then $15 else repeat_every end \
         where code = $1 and ($9::timestamptz is null or updated_at = $9) returning {TICKET_COLUMNS}"
    )))
    .bind(&code)
    .bind(project)
    .bind(summary)
    .bind(status)
    .bind(patch.body.as_deref().map(str::trim))
    .bind(priority.is_some())
    .bind(priority.flatten())
    .bind(tags)
    .bind(patch.if_updated_at)
    .bind(due.is_some())
    .bind(due.flatten())
    .bind(waiting.is_some())
    .bind(waiting.flatten())
    .bind(repeat.is_some())
    .bind(repeat.flatten())
    .fetch_optional(&mut *tx)
    .instrument(telemetry::db_span("update ticket"))
    .await
    .context("update ticket")?;
    let Some(ticket) = row else {
        // Row security skips a visible ticket that the actor may not write: that is a refusal, not a missing ticket.
        let updated_at: Option<chrono::DateTime<chrono::Utc>> =
            sqlx::query_scalar("select updated_at from tickets where code = $1")
                .bind(&code)
                .fetch_optional(&mut *tx)
                .await
                .context("select ticket")?;
        return Err(match updated_at {
            None => AppError::Client(StatusCode::NOT_FOUND, "no such ticket"),
            Some(at) if patch.if_updated_at.is_some_and(|expected| expected != at) => {
                AppError::Json(
                    StatusCode::CONFLICT,
                    serde_json::json!({"error": "ticket_changed"}),
                )
            }
            Some(_) => AppError::Client(StatusCode::FORBIDDEN, "graph write not authorized"),
        });
    };
    set_ticket_properties(&mut tx, ticket.seq, patch.properties.as_ref()).await?;
    people::apply(&mut tx, ticket.seq, &fields).await?;
    if let Some(remaining_hd) = patch.remaining_hd {
        plan::record_start_duration(&mut tx, ticket.seq, remaining_hd).await?;
    }
    let fields = people::ticket_fields(&mut *tx, ticket.seq).await?;
    tx.commit().await.context("commit ticket")?;
    Ok(Json(TicketOut { ticket, fields }))
}

async fn set_ticket_properties(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    seq: i64,
    properties: Option<&serde_json::Value>,
) -> Result<(), AppError> {
    if let Some(properties) = properties {
        sqlx::query(
            "update graph.node n set properties = n.properties || $2 \
             from graph.ticket t where t.account = public.instance_account() and t.ticket_seq = $1 and n.id = t.node_id",
        )
        .bind(seq)
        .bind(properties)
        .execute(&mut **tx)
        .await
        .context("save ticket graph properties")?;
    }
    Ok(())
}

#[derive(Serialize, sqlx::FromRow)]
struct DocumentRow {
    repo: String,
    path: String,
    role: String,
    title: String,
    created_at: chrono::DateTime<chrono::Utc>,
    retired_at: Option<chrono::DateTime<chrono::Utc>>,
    tickets: i64,
}

async fn list_documents(
    State(db): State<PgPool>,
    actor: tx::Actor,
) -> Result<Json<Vec<DocumentRow>>, AppError> {
    let mut tx = tx::begin_graph(&db, &actor).await?;
    let rows = sqlx::query_as(
        "select d.repo, d.path, d.role, d.title, d.created_at, d.retired_at, \
                (select count(*) from ticket_documents l \
                  where l.repo = d.repo and l.path = d.path and l.valid_to is null) as tickets \
         from documents d order by d.created_at desc, d.path",
    )
    .fetch_all(&mut *tx)
    .instrument(telemetry::db_span("select documents"))
    .await
    .context("select documents")?;
    Ok(Json(rows))
}

/// `/health` is open for probes; the other routes are only for known callers (callers.rs).
fn app(db: PgPool, callers: callers::Callers) -> Router {
    let legacy = legacy_api().route_layer(axum::middleware::from_fn_with_state(
        db.clone(),
        scoped_legacy,
    ));
    build_app(db, callers, legacy)
}

/// The domain routes under circle authorization. hub-web calls them for a human or an agent, the circle policy is
/// valid, and the actor sees a circle; every handler repeats the scope check in its own transaction, and row
/// security decides what it reads and writes. Two routes carry their own identity: document sync (the database binds
/// the `docs-<repo>` caller to its registered repository) and the mailbox exchange by curl key. The tracker and the
/// delivery import stay closed.
async fn scoped_legacy(
    State(db): State<PgPool>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Result<Response, AppError> {
    let path = request.uri().path();
    if path.starts_with("/api/jira/") || path == delivery_graph::IMPORT_PATH {
        return Err(AppError::Client(
            StatusCode::FORBIDDEN,
            "use the scoped graph API",
        ));
    }
    if path == "/api/documents/sync" || path == "/api/mailbox/exchange" {
        return Ok(next.run(request).await);
    }
    let (mut parts, body) = request.into_parts();
    let hub_web = parts
        .extensions
        .get::<callers::Caller>()
        .is_some_and(|c| c.0 == "hub-web");
    let actor =
        <tx::Actor as axum::extract::FromRequestParts<()>>::from_request_parts(&mut parts, &())
            .await?;
    if !hub_web || !matches!(actor.kind.as_str(), "human" | "agent") {
        return Err(AppError::Client(
            StatusCode::FORBIDDEN,
            "graph access is not authorized",
        ));
    }
    tx::begin_graph(&db, &actor).await?.commit().await?;
    Ok(next
        .run(axum::extract::Request::from_parts(parts, body))
        .await)
}

fn legacy_api() -> Router<PgPool> {
    Router::new()
        .route("/api/tickets", get(list_tickets).post(create_ticket))
        .route("/api/tickets/{code}", get(get_ticket).patch(update_ticket))
        .route("/api/tickets/{code}/links", get(graph::ticket_links))
        .route("/api/tickets/{code}/history", get(ticket_history))
        .route(
            "/api/tickets/{code}/history/{id}",
            get(comments::text_change),
        )
        .route(
            "/api/tickets/{code}/comments",
            get(comments::list).post(comments::create),
        )
        .route(
            "/api/tickets/{code}/comments/{id}",
            axum::routing::delete(comments::withdraw),
        )
        .route("/api/notifications", get(comments::inbox))
        .route("/api/notifications/read", post(comments::mark_read))
        .route("/api/tickets/{code}/fields", post(people::set_fields))
        .route("/api/tickets/{code}/estimate", put(plan::put_estimate))
        .route("/api/tickets/{code}/wsjf", put(plan::put_wsjf))
        .route("/api/tickets/{code}/plan", get(plan::get_ticket_plan))
        .route(
            "/api/scopes",
            get(plan::list_scopes).post(plan::create_scope),
        )
        .route("/api/scopes/{root}", put(plan::update_scope))
        .route("/api/plan/{root}", get(plan::get_plan))
        .route("/api/plan/{root}/baseline", post(plan::approve))
        .route("/api/plan/{root}/fever", get(plan::get_fever))
        .route("/api/next", get(plan::next))
        .route("/api/backlog", get(plan::backlog))
        .route(
            "/api/people",
            get(people::list_people).post(people::create_person),
        )
        .route(
            "/api/people/logins",
            get(logins::list_logins).post(logins::bind_login),
        )
        .route(
            "/api/people/logins/{handle}/retire",
            post(logins::retire_login),
        )
        .route(
            "/api/components",
            get(people::list_components).post(people::create_component),
        )
        .route(
            meetings::SERIES_PATH,
            get(meetings::bound_series).put(meetings::put_series_manifest),
        )
        .route("/api/meeting-series/{series}", put(meetings::put_series))
        .route("/api/meetings", get(meetings::list))
        .route(meetings::VISIBLE_SERIES_PATH, get(meetings::visible_series))
        .route(meetings::TICKETS_PATH, get(meetings::tickets))
        .route(
            "/api/meetings/{series}/{occurrence}",
            get(meetings::detail)
                .merge(put(meetings::put).layer(DefaultBodyLimit::max(meetings::BODY_LIMIT))),
        )
        .route(
            "/api/meetings/{series}/{occurrence}/private-transcripts",
            post(transcripts::import_private_transcript)
                .layer(DefaultBodyLimit::max(meetings::BODY_LIMIT)),
        )
        .route(
            transcripts::EMBEDDING_PATH,
            patch(transcripts::set_private_embedding),
        )
        .route("/api/graph", get(graph_view::get_graph))
        .route("/api/delivery-graph", get(delivery_graph::get))
        .route(
            delivery_graph::IMPORT_PATH,
            post(delivery_graph::import).layer(DefaultBodyLimit::max(delivery_graph::IMPORT_LIMIT)),
        )
        .route("/api/edges", post(graph::create_edge))
        .route("/api/edges/{id}/confirm", post(graph::confirm_edge))
        .route("/api/edges/{id}/close", post(graph::close_edge))
        .route("/api/projects", get(list_projects))
        .route("/api/ticket-page", get(query::get_ticket_page))
        .route("/api/ticket-stats", get(query::get_ticket_stats))
        .route("/api/ticket-weeks", get(query::get_ticket_weeks))
        .route("/api/document-page", get(query::get_document_page))
        .route("/api/document-check", post(documents::check_document))
        .route("/api/documents", get(list_documents))
        // The static sync path takes precedence over the {*path} template: documents live under docs/, no sync path among them.
        .route(
            "/api/documents/sync",
            post(documents::sync).layer(DefaultBodyLimit::max(documents::SYNC_LIMIT)),
        )
        .route("/api/documents/{*path}", get(documents::get_document))
        .route("/api/mailbox/exchange", post(mailbox::exchange))
        .route("/api/mailbox/exchange-user", post(mailbox::exchange_user))
        .route("/api/mailbox/keys", get(mailbox::list_keys))
        .route("/api/mailbox/keys/{id}", patch(mailbox::set_key_status))
        .route("/api/mailbox/feed", get(mailbox::feed))
        // Forge calls through hub-web (tracker.rs): 404 without tracker.toml, 401 without a valid invocation token.
        .route("/api/jira/events", post(tracker::events))
        .route("/api/jira/tick", post(tracker::tick))
}

fn build_app(db: PgPool, callers: callers::Callers, legacy: Router<PgPool>) -> Router {
    let api = Router::new()
        .route(
            ontology::PATH,
            get(ontology::get).merge(
                post(ontology::apply).layer(DefaultBodyLimit::max(ontology::EDIT_BODY_LIMIT)),
            ),
        )
        .route(
            ontology::CIRCLE_POLICY_PATH,
            post(ontology::apply_circle_policy)
                .layer(DefaultBodyLimit::max(ontology::EDIT_BODY_LIMIT)),
        )
        .route(graph_events::PATH, get(graph_events::get))
        .route(logins::SIGN_IN_PATH, post(logins::sign_in))
        .route(datalog::READ_PATH, post(datalog::read))
        .route(datalog::WRITE_PATH, post(datalog::write))
        .route(
            datalog::PATH,
            post(datalog::execute).layer(DefaultBodyLimit::max(2 * 1024 * 1024)),
        )
        .route(property_graph::PATH, get(property_graph::get))
        .route(graph_records::NODES_PATH, post(graph_records::create_node))
        .route(graph_records::NODE_PATH, patch(graph_records::patch_node))
        .route(graph_records::WRITE_PATH, post(graph_records::write_graph))
        .route(graph::EDGE_BY_ID_PATH, post(graph::create_edge_by_id))
        .route(graph::EDGE_PATH, patch(graph::close_edge_by_id))
        .route(meeting_grants::PATH, post(meeting_grants::set))
        .merge(legacy)
        .route_layer(axum::middleware::from_fn_with_state(
            callers,
            callers::require,
        ));
    Router::new()
        .route("/health", get(|| async { "ok" }))
        .merge(api)
        .with_state(db)
        .layer(axum::middleware::from_fn(telemetry::observe))
}

async fn shutdown() {
    let mut term = signal(SignalKind::terminate()).expect("SIGTERM handler");
    tokio::select! {
        _ = term.recv() => {}
        _ = tokio::signal::ctrl_c() => {}
    }
}

#[expect(
    dead_code,
    reason = "Legacy domain dependencies are retained for their scoped migrations."
)]
async fn start_legacy(
    db: &PgPool,
    account: &str,
) -> anyhow::Result<Option<std::sync::Arc<tracker::Tracker>>> {
    // Seeds from the HUB_SEED_DIR directory (seed.rs) are read before the database: a missing required directory or an
    // unreadable file makes hub fail right away. So does an invalid default documents repository.
    let seeds = seed::Seeds::from_env()?;
    let default_repo = documents::default_repo()?;
    if default_repo.is_none() {
        tracing::warn!(
            "HUB_DEFAULT_DOCS_REPO is not set: GET /api/documents/<path> without ?repo= answers 400"
        );
    }

    // Registry of document repositories (repositories.toml): first, before accepting syncs.
    documents::seed(db, seeds.repositories.as_deref())
        .await
        .context("seed repositories")?;
    // Tickets by external key: before components, so that a new component picks up the seeded tickets by tag.
    ticket_seed::seed(db, &seeds.tickets)
        .await
        .context("seed tickets")?;
    // People and components: ticket tags yield components.
    people::seed(db, &seeds)
        .await
        .context("seed people and components")?;
    // Links from ticket text: after the seeds. A cycle or a database error does not
    // fail the start (ERROR log and hub.seed.links.* metrics); only an unparsable file does.
    graph_view::seed(db, &seeds.links)
        .await
        .context("seed links")?;
    delivery_graph::seed(db, seeds.delivery.as_deref())
        .await
        .context("seed delivery graph")?;
    seed::sync_ticket_readiness(db, seeds.ticket_readiness.as_deref())
        .await
        .context("seed ticket readiness policy")?;
    capacity::seed(db, seeds.project_schedule.as_deref()).await?;
    seed::sync_project_flow(db, seeds.project_flow.as_deref()).await?;
    // Initial plan scopes: after links, so that children are already linked; does not create the database.
    plan_seed::seed(db, seeds.scopes.as_deref())
        .await
        .context("seed scopes")?;
    // Scope plans are recomputed every 5 s from the plan.dirty queue and at 00:05 installation local time.
    plan::spawn(db.clone());
    // Tracker sync, only with tracker.toml in the seed directory.
    tracker::start(db, seeds.tracker.as_deref(), account)
        .await
        .context("tracker sync")
}

async fn run() -> anyhow::Result<()> {
    // Installation settings (step 2.3): without HUB_ACCOUNT or HUB_TIMEZONE the service does not start, before connecting to the database.
    let config = config::Config::from_env()?;
    let uri = std::env::var("HUBDB_URI").context("HUBDB_URI is not set")?;
    let port: u16 = std::env::var("PORT")
        .context("PORT is not set")?
        .parse()
        .context("PORT is not a port number")?;

    // Caller secrets (callers.rs): the directory is re-read every 30 s.
    let dir = std::env::var_os("HUB_CALLERS_DIR").map(std::path::PathBuf::from);
    let set = match &dir {
        Some(dir) => callers::CallerSet::load(dir).context("load hub callers")?,
        None => callers::CallerSet::default(),
    };
    anyhow::ensure!(
        set.names().contains(&"hub-web"),
        "graph access requires a verified hub-web caller"
    );
    tracing::info!(callers = ?set.names(), "hub callers required on /api");
    let callers = callers::Callers::from_set(set);
    if let Some(dir) = dir {
        callers.spawn_reload(dir);
    }
    let db = PgPoolOptions::new()
        .max_connections(5)
        // JIT compiles the long access policies for seconds to save milliseconds: every query here is short.
        .connect_with(uri.parse::<PgConnectOptions>()?.options([("jit", "off")]))
        .await
        .context("connect to hub database")?;
    // Migrations run only in `hub migrate` (Job hub-db-migrate as the app owner); the service as role hub
    // only checks the journal and does not start if the database is behind the image (the old pod lives on with maxUnavailable 0).
    migrations::verify(&db, &migrations::migrator()?)
        .await
        .context("check database schema")?;
    // The instance row is seeded by `hub migrate`; the service does not start with a different account or without the row.
    config
        .check_instance(&db)
        .await
        .context("check public.instance")?;
    let (scope_ready, policy_bootstrap, restricted_role): (bool, bool, bool) = sqlx::query_as(
        "select graph.scope_ready(), graph.circle_policy_bootstrap_available(), \
         current_user = 'hub' and not rolsuper and not rolbypassrls \
         and current_setting('row_security') = 'on' from pg_catalog.pg_roles where rolname = current_user",
    )
        .fetch_one(&db)
        .await
        .context("check graph circle policy")?;
    anyhow::ensure!(
        restricted_role,
        "graph access requires the restricted hub database role"
    );
    anyhow::ensure!(
        scope_ready || policy_bootstrap,
        "graph circle policy is missing or invalid"
    );
    if scope_ready {
        seed::sync_scoped_ticket_readiness(&db).await?;
        // Scope plans are recomputed every 5 s from the plan.dirty queue and at 00:05 installation local time, as the
        // plan service actor (migration 1038).
        plan::spawn(db.clone());
    }

    let addr = SocketAddr::from(([0, 0, 0, 0], port));
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .with_context(|| format!("bind {addr}"))?;
    tracing::info!(%addr, version = env!("CARGO_PKG_VERSION"), "hub listening");
    let restate = jira_sprint_sync::serve(&db).await?;
    let hub = axum::serve(listener, app(db, callers)).with_graceful_shutdown(shutdown());
    if let Some((listener, restate)) = restate {
        tokio::try_join!(async { hub.await.context("serve Hub") }, async {
            restate.serve_with_cancel(listener, shutdown()).await;
            Ok::<_, anyhow::Error>(())
        })?;
        Ok(())
    } else {
        hub.await.context("serve Hub")
    }
}

// The runtime is built by hand: telemetry starts before it and flushes the rest after it.
fn main() {
    let telemetry = telemetry::init(telemetry::export_enabled());
    let result = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime")
        .block_on(async {
            // `hub migrate`: migrations only, without a port or caller secrets; otherwise the service.
            // `hub migrate --adopt` (steps 2.12c, 2.15): adopt the baseline first (HUB_MIGRATIONS=baseline only).
            let args: Vec<String> = std::env::args().skip(1).collect();
            match args
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>()
                .as_slice()
            {
                [] => run().await,
                ["migrate"] => migrations::run(migrations::Action::Apply).await,
                ["migrate", "--adopt"] => migrations::run(migrations::Action::Adopt).await,
                ["migrate", "--local-demo"] => migrations::run(migrations::Action::LocalDemo).await,
                other => Err(anyhow::anyhow!(
                    "unknown command {other:?}: expected none, `migrate`, `migrate --adopt`, or `migrate --local-demo`"
                )),
            }
        });
    if let Err(err) = &result {
        tracing::error!(error = format!("{err:#}"), "hub failed");
    }
    telemetry.shutdown();
    if result.is_err() {
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::Body, http::Request};
    use tower::ServiceExt;

    // A lazy pool opens no connection, so the tests run without Postgres.
    // Port 1 is closed: a database query fails after 100 ms, not after 30 s.
    fn lazy_db() -> PgPool {
        PgPoolOptions::new()
            .acquire_timeout(std::time::Duration::from_millis(100))
            .connect_lazy("postgres://nobody@127.0.0.1:1/none")
            .unwrap()
    }

    // The fixture exercises legacy routes without a verified caller.
    fn test_app() -> Router {
        build_app(lazy_db(), callers::Callers::default(), legacy_api())
    }

    const WEB_SECRET: &str = "0123456789abcdef0123456789abcdef-web";
    const DOCS_SECRET: &str = "0123456789abcdef0123456789abcdef-docs";
    const DELIVERY_SECRET: &str = "0123456789abcdef0123456789abcdef-delivery";

    fn guarded_app() -> Router {
        build_app(
            lazy_db(),
            callers::Callers::from_set(
                callers::CallerSet::new([
                    ("hub-web", WEB_SECRET),
                    ("hub-ingest", "0123456789abcdef0123456789abcdef-ingest"),
                    ("docs-demo", DOCS_SECRET),
                    ("hub-delivery", DELIVERY_SECRET),
                ])
                .unwrap(),
            ),
            legacy_api(),
        )
    }

    #[tokio::test]
    async fn ontology_edits_require_a_verified_caller_and_user() {
        let request = |caller: &str, secret: &str, actor: bool| {
            let mut request = Request::post(ontology::PATH)
                .header("x-hub-caller", caller)
                .header("authorization", format!("Bearer {secret}"))
                .header("content-type", "application/json");
            if actor {
                request = request
                    .header("x-hub-actor", "user:editor")
                    .header("x-hub-actor-kind", "agent");
            }
            request
                .body(Body::from(r#"{"expected_revision":0,"definitions":{}}"#))
                .unwrap()
        };
        let response = test_app()
            .oneshot(request("hub-web", WEB_SECRET, true))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        let response = guarded_app()
            .oneshot(request("docs-demo", DOCS_SECRET, true))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let response = guarded_app()
            .oneshot(request("hub-web", WEB_SECRET, false))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn delivery_import_is_open_only_to_the_verified_delivery_caller() {
        let import = "/api/delivery-graph/import";
        let request = |method: &str, uri: &str, caller: &str, secret: &str, body: String| {
            Request::builder()
                .method(method)
                .uri(uri)
                .header("x-hub-caller", caller)
                .header("authorization", format!("Bearer {secret}"))
                .header("content-type", "application/json")
                .body(Body::from(body))
                .unwrap()
        };
        let post = |caller, secret| request("POST", import, caller, secret, "{}".into());
        let r = test_app()
            .oneshot(post("hub-delivery", DELIVERY_SECRET))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
        let r = guarded_app()
            .oneshot(post("hub-delivery", WEB_SECRET))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
        let r = guarded_app()
            .oneshot(post("hub-web", WEB_SECRET))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::FORBIDDEN);
        let r = guarded_app()
            .oneshot(request(
                "GET",
                "/api/tickets",
                "hub-delivery",
                DELIVERY_SECRET,
                String::new(),
            ))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::FORBIDDEN);
        let r = guarded_app()
            .oneshot(post("hub-delivery", DELIVERY_SECRET))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            axum::body::to_bytes(r.into_body(), 100).await.unwrap(),
            "invalid delivery graph"
        );
        let r = guarded_app()
            .oneshot(request(
                "POST",
                import,
                "hub-delivery",
                DELIVERY_SECRET,
                " ".repeat(512 * 1024 + 1),
            ))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::PAYLOAD_TOO_LARGE);
    }

    // A request that passes the caller check and is rejected by the handler before the database: tests have no database,
    // so "let through" means 400 from the handler (invalid status), not 200.
    fn ticket_request(caller: Option<&str>, auth: Option<&str>) -> Request<Body> {
        let mut req = Request::get("/api/tickets?status=closed");
        if let Some(c) = caller {
            req = req.header("x-hub-caller", c);
        }
        if let Some(a) = auth {
            req = req.header("authorization", a);
        }
        req.body(Body::empty()).unwrap()
    }

    #[tokio::test]
    async fn api_needs_a_known_caller_with_its_secret_then_reaches_the_handler_400() {
        let bearer = format!("Bearer {WEB_SECRET}");
        for (caller, auth) in [
            (None, None),
            (Some("hub-web"), None),
            (None, Some(bearer.as_str())),
            (Some("hub-web"), Some("Bearer wrong")),
            (Some("hub-web"), Some(WEB_SECRET)),
            (Some("hub-ingest"), Some(bearer.as_str())),
            (Some("stranger"), Some(bearer.as_str())),
        ] {
            let res = guarded_app()
                .oneshot(ticket_request(caller, auth))
                .await
                .unwrap();
            assert_eq!(
                res.status(),
                StatusCode::UNAUTHORIZED,
                "{caller:?} {auth:?}"
            );
        }
        let res = guarded_app()
            .oneshot(ticket_request(Some("hub-web"), Some(&bearer)))
            .await
            .unwrap();
        assert_eq!(
            res.status(),
            StatusCode::BAD_REQUEST,
            "400 from the handler (no database in tests) means the caller check passed"
        );
        // A POST body is not read without a caller either.
        let res = guarded_app()
            .oneshot(
                Request::post("/api/mailbox/exchange")
                    .header("content-type", "application/json")
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
    }

    // A docs-* caller may only call document sync, and document sync is only for docs-*.
    #[tokio::test]
    async fn document_sync_is_open_only_to_docs_callers() {
        let call = |method: &str, uri: &str, caller: &str, secret: &str| {
            Request::builder()
                .method(method)
                .uri(uri)
                .header("x-hub-caller", caller)
                .header("authorization", format!("Bearer {secret}"))
                .header("content-type", "application/json")
                .body(Body::from("not json"))
                .unwrap()
        };
        for (method, uri, caller, secret) in [
            (
                "GET",
                "/api/tickets?status=closed",
                "docs-demo",
                DOCS_SECRET,
            ),
            (
                "GET",
                "/api/documents/docs/superpowers/specs/a.md",
                "docs-demo",
                DOCS_SECRET,
            ),
            ("POST", "/api/tickets", "docs-demo", DOCS_SECRET),
            ("POST", "/api/documents/sync", "hub-web", WEB_SECRET),
        ] {
            let res = guarded_app()
                .oneshot(call(method, uri, caller, secret))
                .await
                .unwrap();
            assert_eq!(
                res.status(),
                StatusCode::FORBIDDEN,
                "{caller} {method} {uri}"
            );
            let body = axum::body::to_bytes(res.into_body(), 1024).await.unwrap();
            assert_eq!(&body[..], br#"{"error":"caller_not_allowed"}"#);
        }
        // Its own route: 400 from the handler (body is not JSON), before the database.
        let res = guarded_app()
            .oneshot(call(
                "POST",
                "/api/documents/sync",
                "docs-demo",
                DOCS_SECRET,
            ))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    }

    // Snapshot body limit is 32 MiB: exactly 32 MiB reach the handler (400: repo is not a string), 33 MiB give 413.
    #[tokio::test]
    async fn document_sync_takes_32_mib_and_refuses_33() {
        for (size, want) in [
            (documents::SYNC_LIMIT, StatusCode::BAD_REQUEST),
            (33 << 20, StatusCode::PAYLOAD_TOO_LARGE),
        ] {
            let mut body = br#"{"repo":1}"#.to_vec();
            body.resize(size, b' ');
            let res = test_app()
                .oneshot(
                    Request::post("/api/documents/sync")
                        .header("content-type", "application/json")
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(res.status(), want, "{size} bytes");
        }
    }

    // Actor and kind (tx.rs): the kind is checked before the database. Confirmation by an agent is 403 JSON, a human from the loader 403,
    // a human from hub-web reaches the database (the tests have none: 500).
    #[tokio::test]
    async fn actor_kind_is_checked_by_caller_before_the_database() {
        let confirm = |caller: &str, secret: &str, kind: Option<&str>| {
            let mut req = Request::post("/api/edges/1/confirm")
                .header("x-hub-caller", caller)
                .header("authorization", format!("Bearer {secret}"));
            if let Some(k) = kind {
                req = req
                    .header("x-hub-actor-kind", k)
                    .header("x-hub-actor", "user:1");
            }
            req.body(Body::empty()).unwrap()
        };
        let res = guarded_app()
            .oneshot(confirm("hub-web", WEB_SECRET, Some("agent")))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::FORBIDDEN);
        let body = axum::body::to_bytes(res.into_body(), 4096).await.unwrap();
        assert_eq!(&body[..], br#"{"error":"confirm_requires_human"}"#);
        let res = guarded_app()
            .oneshot(confirm(
                "hub-ingest",
                "0123456789abcdef0123456789abcdef-ingest",
                Some("human"),
            ))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::FORBIDDEN, "human from the loader");
        let res = guarded_app()
            .oneshot(confirm("hub-web", WEB_SECRET, None))
            .await
            .unwrap();
        assert_eq!(
            res.status(),
            StatusCode::FORBIDDEN,
            "hub-web without a session is service:hub-web, not human"
        );
        let res = guarded_app()
            .oneshot(confirm("hub-web", WEB_SECRET, Some("human")))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[tokio::test]
    async fn plan_bodies_and_actor_are_checked_before_the_database() {
        // There is no database, so 400 and 403 mean the request was rejected before it.
        let cases = [
            (
                "PUT",
                "/api/tickets/a/estimate",
                "agent",
                r#"{"effort_sp":4}"#,
                400,
            ),
            ("PUT", "/api/tickets/a/estimate", "agent", r#"{}"#, 400),
            (
                "PUT",
                "/api/tickets/a/estimate",
                "agent",
                r#"{"effort_sp":3,"aggressive_hd":4,"safe_hd":2}"#,
                400,
            ),
            (
                "PUT",
                "/api/tickets/a/wsjf",
                "agent",
                r#"{"business_value":4,"time_criticality":1,"risk_opportunity":1}"#,
                400,
            ),
            ("POST", "/api/scopes", "agent", r#"{}"#, 400),
            (
                "POST",
                "/api/scopes",
                "agent",
                r#"{"root":"a","mode":"backward"}"#,
                400,
            ),
            ("PUT", "/api/scopes/a", "agent", r#"{"root":"a"}"#, 400),
            ("POST", "/api/plan/a/baseline", "agent", r#"{}"#, 403),
            ("GET", "/api/next?person=Bad_One", "agent", "", 400),
            ("GET", "/api/next", "agent", "", 400),
            ("GET", "/api/backlog?limit=0", "agent", "", 400),
            ("GET", "/api/backlog?project=Bad", "agent", "", 400),
        ];
        for (method, uri, kind, body, want) in cases {
            let mut req = Request::builder()
                .method(method)
                .uri(uri)
                .header(tx::ACTOR_KIND_HEADER, kind)
                .header(tx::ACTOR_HEADER, "user:1");
            if !body.is_empty() {
                req = req.header("content-type", "application/json");
            }
            let res = test_app()
                .oneshot(req.body(Body::from(body)).unwrap())
                .await
                .unwrap();
            assert_eq!(res.status().as_u16(), want, "{method} {uri} {body}");
        }
    }

    #[tokio::test]
    async fn edge_bodies_are_checked_before_the_database() {
        for (uri, body) in [
            (
                "/api/edges",
                r#"{"src":{"kind":"ticket","key":"a"},"rel":"blocks","dst":{"kind":"ticket","key":"a"}}"#,
            ),
            ("/api/edges/1/close", r#"{"reason":"gone"}"#),
        ] {
            let res = test_app()
                .oneshot(
                    Request::post(uri)
                        .header("content-type", "application/json")
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert!(
                res.status().is_client_error(),
                "{uri} {body}: {}",
                res.status()
            );
        }
    }

    // The domain routes in service: hub-web for a human or an agent, then the scope check in the database (none here:
    // 500). Document sync and the curl mailbox exchange carry their own identity; the tracker and the delivery import stay closed.
    #[tokio::test]
    async fn domain_routes_require_a_scoped_human_or_agent() {
        let hub = app(
            lazy_db(),
            callers::Callers::from_set(
                callers::CallerSet::new([
                    ("hub-web", WEB_SECRET),
                    ("docs-demo", DOCS_SECRET),
                    ("hub-delivery", DELIVERY_SECRET),
                ])
                .unwrap(),
            ),
        );
        let call = |method: &str,
                    uri: &str,
                    caller: &str,
                    secret: &str,
                    kind: Option<&str>,
                    body: &str| {
            let mut req = Request::builder()
                .method(method)
                .uri(uri)
                .header("x-hub-caller", caller)
                .header("authorization", format!("Bearer {secret}"))
                .header("content-type", "application/json");
            if let Some(kind) = kind {
                req = req
                    .header(tx::ACTOR_KIND_HEADER, kind)
                    .header(tx::ACTOR_HEADER, "user:1");
            }
            req.body(Body::from(body.to_owned())).unwrap()
        };
        for (req, want) in [
            (
                call("GET", "/api/tickets", "hub-web", WEB_SECRET, None, ""),
                StatusCode::FORBIDDEN,
            ),
            (
                call(
                    "POST",
                    "/api/jira/tick",
                    "hub-web",
                    WEB_SECRET,
                    Some("human"),
                    "{}",
                ),
                StatusCode::FORBIDDEN,
            ),
            (
                call(
                    "POST",
                    delivery_graph::IMPORT_PATH,
                    "hub-delivery",
                    DELIVERY_SECRET,
                    None,
                    "{}",
                ),
                StatusCode::FORBIDDEN,
            ),
            (
                call(
                    "POST",
                    "/api/documents/sync",
                    "docs-demo",
                    DOCS_SECRET,
                    None,
                    "not json",
                ),
                StatusCode::BAD_REQUEST,
            ),
            (
                call(
                    "POST",
                    "/api/mailbox/exchange",
                    "hub-web",
                    WEB_SECRET,
                    None,
                    "{}",
                ),
                StatusCode::BAD_REQUEST,
            ),
            (
                call(
                    "GET",
                    "/api/tickets",
                    "hub-web",
                    WEB_SECRET,
                    Some("agent"),
                    "",
                ),
                StatusCode::INTERNAL_SERVER_ERROR,
            ),
        ] {
            let what = format!("{} {}", req.method(), req.uri());
            assert_eq!(
                hub.clone().oneshot(req).await.unwrap().status(),
                want,
                "{what}"
            );
        }
    }

    #[tokio::test]
    async fn health_stays_open_and_import_is_gone() {
        let health = guarded_app()
            .oneshot(Request::get("/health").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(health.status(), StatusCode::OK);
        let bearer = format!("Bearer {WEB_SECRET}");
        let import = guarded_app()
            .oneshot(
                Request::post("/api/mailbox/import")
                    .header("x-hub-caller", "hub-web")
                    .header("authorization", &bearer)
                    .header("content-type", "application/json")
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(import.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn without_caller_secrets_the_api_stays_open_and_reaches_the_handler_400() {
        let res = test_app()
            .oneshot(ticket_request(None, None))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn health_is_ok_and_empty_ticket_is_rejected() {
        let health = test_app()
            .oneshot(Request::get("/health").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(health.status(), StatusCode::OK);

        let bad = test_app()
            .oneshot(
                Request::post("/api/tickets")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"project":"acme","code":"  ","summary":"x"}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad.status(), StatusCode::BAD_REQUEST);
    }

    // The project is checked before the database: an invalid name gives 400, not 500 from a Postgres constraint.
    #[tokio::test]
    async fn bad_project_is_rejected_before_the_database() {
        for body in [
            r#"{"project":"","code":"a","summary":"x"}"#,
            r#"{"project":"Demo Project","code":"a","summary":"x"}"#,
            r#"{"code":"a","summary":"x"}"#,
            r#"{"project":null,"code":"a","summary":"x"}"#,
        ] {
            let res = test_app()
                .oneshot(
                    Request::post("/api/tickets")
                        .header("content-type", "application/json")
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::BAD_REQUEST, "{body}");
        }
        let res = test_app()
            .oneshot(
                Request::get("/api/tickets?project=Bad_Name")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    }

    #[test]
    fn codes_follow_the_old_roadmap() {
        for (seq, code) in [
            (0, "0"),
            (1, "1"),
            (10, "a"),
            (18, "j"),
            (31, "z"),
            (32, "10"),
            (1001, "z9"),
        ] {
            assert_eq!(code_for(seq), code, "{seq}");
        }
    }

    // Update and create checks fire before the database.
    #[tokio::test]
    async fn bad_fields_are_rejected_before_the_database() {
        for (method, uri, body) in [
            ("PATCH", "/api/tickets/a", r#"{"status":"closed"}"#),
            ("PATCH", "/api/tickets/a", r#"{"priority":"p9"}"#),
            ("PATCH", "/api/tickets/a", r#"{"summary":"  "}"#),
            ("PATCH", "/api/tickets/a", r#"{"project":"Bad"}"#),
            ("PATCH", "/api/tickets/a", r#"{"tags":[" "]}"#),
            (
                "POST",
                "/api/tickets",
                r#"{"project":"acme","summary":"x","priority":"high"}"#,
            ),
            (
                "POST",
                "/api/tickets",
                r#"{"project":"acme","summary":"x","code":""}"#,
            ),
            ("GET", "/api/tickets?status=closed", ""),
        ] {
            let res = test_app()
                .oneshot(
                    Request::builder()
                        .method(method)
                        .uri(uri)
                        .header("content-type", "application/json")
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                res.status(),
                StatusCode::BAD_REQUEST,
                "{method} {uri} {body}"
            );
        }
    }

    #[test]
    fn patch_tells_missing_assignee_from_null() {
        let p: TicketPatch = serde_json::from_str(r#"{"status":"done"}"#).unwrap();
        assert_eq!((p.assignee, p.components), (None, None));
        let p: TicketPatch = serde_json::from_str(r#"{"assignee":null,"components":[]}"#).unwrap();
        assert_eq!((p.assignee, p.components), (Some(None), Some(vec![])));
        let p: TicketPatch = serde_json::from_str(r#"{"assignee":"alice"}"#).unwrap();
        assert_eq!(p.assignee, Some(Some("alice".into())));
    }

    // Assignee and components are checked before the database: 400, not 500 from a CHECK or 404 from a node lookup.
    #[tokio::test]
    async fn bad_assignee_and_components_are_rejected_before_the_database() {
        for (method, uri, body) in [
            ("PATCH", "/api/tickets/a", r#"{"assignee":"Alice Brown"}"#),
            ("PATCH", "/api/tickets/a", r#"{"components":["bad_slug"]}"#),
            (
                "POST",
                "/api/tickets",
                r#"{"project":"acme","summary":"x","assignee":"1alice"}"#,
            ),
            ("POST", "/api/tickets/a/fields", r#"{"assignee":"-x"}"#),
            ("POST", "/api/tickets/a/fields", "{}"),
            ("POST", "/api/people", r#"{"handle":"Alice","name":"Eve"}"#),
            ("POST", "/api/components", r#"{"slug":"a_b","title":"X"}"#),
            (
                "POST",
                "/api/components",
                r#"{"slug":"ab","title":"X","tags":["x"]}"#,
            ),
            ("GET", "/api/ticket-page?assignee=1ed", ""),
            ("GET", "/api/ticket-page?component=a_b", ""),
        ] {
            let res = test_app()
                .oneshot(
                    Request::builder()
                        .method(method)
                        .uri(uri)
                        .header("content-type", "application/json")
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                res.status(),
                StatusCode::BAD_REQUEST,
                "{method} {uri} {body}"
            );
        }
    }

    #[test]
    fn patch_tells_missing_priority_from_null() {
        let p: TicketPatch = serde_json::from_str(r#"{"status":"done"}"#).unwrap();
        assert!(p.priority.is_none());
        let p: TicketPatch = serde_json::from_str(r#"{"priority":null}"#).unwrap();
        assert_eq!(p.priority, Some(None));
        let p: TicketPatch = serde_json::from_str(r#"{"priority":"p1"}"#).unwrap();
        assert_eq!(p.priority, Some(Some("p1".into())));
    }

    #[test]
    fn statuses() {
        for ok in ["open", "doing", "done", "cancelled"] {
            assert!(valid_status(ok), "{ok}");
        }
        for bad in ["", "closed", "archived", "Done", " open"] {
            assert!(!valid_status(bad), "{bad:?}");
        }
    }

    #[test]
    fn project_names() {
        for ok in ["acme", "demo", "acme-hub", "a1", "0x"] {
            assert!(valid_project(ok), "{ok}");
        }
        for bad in [
            "",
            "-a",
            "Acme",
            "acme hub",
            "acme_hub",
            "项目",
            &"a".repeat(41),
        ] {
            assert!(!valid_project(bad), "{bad}");
        }
    }

    // Without OTEL_EXPORTER_OTLP_ENDPOINT there are no exporters, and a service with the telemetry layer responds as before.
    #[tokio::test]
    async fn without_otlp_endpoint_nothing_is_exported_and_requests_are_served() {
        let telemetry = telemetry::init(false);
        assert!(!telemetry.exporting());
        let health = test_app()
            .oneshot(
                Request::get("/health")
                    .header(
                        "traceparent",
                        "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01",
                    )
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(health.status(), StatusCode::OK);
        telemetry.shutdown();
    }

    // A real handler without a database: the response is 500, and the log has the whole chain of causes on one line.
    #[tokio::test]
    async fn failed_request_logs_the_whole_error_chain() {
        #[derive(Clone, Default)]
        struct Log(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
        impl std::io::Write for Log {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().write(buf)
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let log = Log::default();
        let sink = log.clone();
        let _guard = tracing::subscriber::set_default(
            tracing_subscriber::fmt()
                .json()
                .with_writer(move || sink.clone())
                .finish(),
        );
        let res = test_app()
            .oneshot(Request::get("/api/tickets").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let log = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
        assert!(log.contains(r#""error":"begin: pool timed out"#), "{log}");
    }
}
