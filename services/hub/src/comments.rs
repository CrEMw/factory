//! The discussion of a ticket and the inbox of a person (1059_ticket_discussion.sql). Row security decides who reads,
//! writes and withdraws; the database fills the author and the time.
use anyhow::Context;
use axum::{
    Json,
    extract::{Path, Query, State},
    http::StatusCode,
};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{PgPool, Postgres, Transaction};

use crate::{AppError, tx};

/// Notifications in one answer: the unread ones first, then the newest.
const INBOX: i64 = 100;
/// A due date reminds this many days before it. Reading the inbox makes the reminder, so no job has to run.
const REMIND_DAYS_AHEAD: i32 = 1;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct NewComment {
    text: String,
}

/// The ticket behind a code, and whether the actor may write it.
async fn ticket(tx: &mut Transaction<'_, Postgres>, code: &str) -> Result<(i64, bool), AppError> {
    sqlx::query_as("select seq, graph.ticket_writable(seq) from tickets where code = $1")
        .bind(code)
        .fetch_optional(&mut **tx)
        .await
        .context("select ticket")?
        .ok_or(AppError::Client(StatusCode::NOT_FOUND, "no such ticket"))
}

/// The ticket for a write, locked as its other writers lock it: a weaker lock could deadlock with them.
async fn writable_ticket(tx: &mut Transaction<'_, Postgres>, code: &str) -> Result<i64, AppError> {
    let (seq, writable) = ticket(tx, code).await?;
    if !writable {
        return Err(AppError::Client(
            StatusCode::FORBIDDEN,
            "graph write not authorized",
        ));
    }
    sqlx::query("select from tickets where seq = $1 for no key update")
        .bind(seq)
        .execute(&mut **tx)
        .await
        .context("lock ticket")?;
    Ok(seq)
}

/// Adds a comment. `once` is for a fact in Datalog: a repeat of the actor's own comment changes nothing.
pub(crate) async fn add(
    tx: &mut Transaction<'_, Postgres>,
    seq: i64,
    text: &str,
    once: bool,
) -> sqlx::Result<()> {
    sqlx::query("insert into public.ticket_comment (ticket_seq, text) select $1, $2 where not ($3 and exists ( \
           select from public.ticket_comment where ticket_seq = $1 and text = $2 and actor = current_setting('hub.actor')))",
    )
        .bind(seq)
        .bind(text)
        .bind(once)
        .execute(&mut **tx)
        .await
        .map(|_| ())
}

pub(crate) async fn list(
    State(db): State<PgPool>,
    actor: tx::Actor,
    Path(code): Path<String>,
) -> Result<Json<Value>, AppError> {
    let mut tx = tx::begin_graph(&db, &actor).await?;
    let (seq, writable) = ticket(&mut tx, &code).await?;
    let comments: Value = sqlx::query_scalar(
        "select coalesce(jsonb_agg(jsonb_build_object('id', id, 'text', text, 'author', coalesce(meta->>'owner', actor), \
                'kind', actor_kind, 'at', at, 'mine', $2 and public.own_comment(actor, actor_kind)) order by id), '[]') \
         from ticket_comment where ticket_seq = $1",
    )
    .bind(seq)
    .bind(writable)
    .fetch_one(&mut *tx)
    .await
    .context("select comments")?;
    Ok(Json(json!({"writable": writable, "comments": comments})))
}

pub(crate) async fn create(
    State(db): State<PgPool>,
    actor: tx::Actor,
    Path(code): Path<String>,
    Json(comment): Json<NewComment>,
) -> Result<StatusCode, AppError> {
    let text = comment.text.trim();
    if text.is_empty() {
        return Err(AppError::Client(
            StatusCode::BAD_REQUEST,
            "comment is empty",
        ));
    }
    let mut tx = tx::begin_graph(&db, &actor).await?;
    let seq = writable_ticket(&mut tx, &code).await?;
    add(&mut tx, seq, text, false)
        .await
        .context("insert comment")?;
    tx.commit().await.context("commit comment")?;
    Ok(StatusCode::NO_CONTENT)
}

pub(crate) async fn withdraw(
    State(db): State<PgPool>,
    actor: tx::Actor,
    Path((code, id)): Path<(String, i64)>,
) -> Result<StatusCode, AppError> {
    let mut tx = tx::begin_graph(&db, &actor).await?;
    let seq = writable_ticket(&mut tx, &code).await?;
    let gone = sqlx::query("delete from ticket_comment where id = $1 and ticket_seq = $2")
        .bind(id)
        .bind(seq)
        .execute(&mut *tx)
        .await
        .context("delete comment")?
        .rows_affected();
    if gone == 0 {
        let exists: bool = sqlx::query_scalar(
            "select exists(select from ticket_comment where id = $1 and ticket_seq = $2)",
        )
        .bind(id)
        .bind(seq)
        .fetch_one(&mut *tx)
        .await
        .context("find comment")?;
        if !exists {
            return Err(AppError::Client(StatusCode::NOT_FOUND, "no such comment"));
        }
        return Err(AppError::Client(
            StatusCode::FORBIDDEN,
            "only your own comment can be withdrawn",
        ));
    }
    tx.commit().await.context("commit comment")?;
    Ok(StatusCode::NO_CONTENT)
}

/// The text of a ticket before and after one change of its journal.
pub(crate) async fn text_change(
    State(db): State<PgPool>,
    actor: tx::Actor,
    Path((code, id)): Path<(String, i64)>,
) -> Result<Json<Value>, AppError> {
    let mut tx = tx::begin_graph(&db, &actor).await?;
    // A later change without its text (written before the texts were kept) leaves `after` unknown, not current.
    let texts: Option<Value> = sqlx::query_scalar(
        "select jsonb_build_object('at', c.at, 'author', coalesce(c.meta->>'owner', c.actor), 'before', c.body_before, 'after', case when n.id is null then t.body else n.body_before end) \
         from tickets t join ticket_change c on c.ticket_seq = t.seq \
         left join lateral (select id, body_before from ticket_change \
           where ticket_seq = t.seq and field = 'body' and id > c.id order by id limit 1) n on true \
         where t.code = $1 and c.id = $2 and c.field = 'body' and c.body_before is not null",
    )
    .bind(&code)
    .bind(id)
    .fetch_optional(&mut *tx)
    .await
    .context("select text change")?;
    texts
        .map(Json)
        .ok_or(AppError::Client(StatusCode::NOT_FOUND, "no such text"))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct InboxQuery {
    limit: Option<i64>,
}

/// The inbox of the actor. The joins run under row security, so a ticket that left the circles of the person leaves
/// the list and the number too.
pub(crate) async fn inbox(
    State(db): State<PgPool>,
    actor: tx::Actor,
    Query(query): Query<InboxQuery>,
) -> Result<Json<Value>, AppError> {
    let mut tx = tx::begin_graph(&db, &actor).await?;
    sqlx::query("select public.remind_due($1)")
        .bind(REMIND_DAYS_AHEAD)
        .execute(&mut *tx)
        .await
        .context("remind of due dates")?;
    let inbox: Value = sqlx::query_scalar(
        "select jsonb_build_object( \
           'unread', (select count(*) from notification n join ticket_change c on c.id = n.change_id \
             join tickets t on t.seq = c.ticket_seq where n.read_at is null), \
           'items', (select coalesce(jsonb_agg(jsonb_build_object('id', n.id, 'reason', n.reason, \
               'read', n.read_at is not null, 'at', n.at, 'new', n.new, 'kind', n.actor_kind, \
               'author', n.author, 'code', n.code, 'summary', n.summary) order by n.read_at is not null, n.id desc), '[]') \
             from (select * from (select * from notification order by read_at is not null, id desc) m \
               cross join lateral (select c.at, c.new, c.actor_kind, coalesce(c.meta->>'owner', c.actor) as author, t.code, t.summary \
                 from ticket_change c join tickets t on t.seq = c.ticket_seq where c.id = m.change_id limit 1) c \
               order by m.read_at is not null, m.id desc limit $1) n))",
    )
    .bind(query.limit.unwrap_or(INBOX).clamp(0, INBOX))
    .fetch_one(&mut *tx)
    .await
    .context("select inbox")?;
    tx.commit().await.context("commit reminders")?;
    Ok(Json(inbox))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Read {
    ids: Vec<i64>,
}

pub(crate) async fn mark_read(
    State(db): State<PgPool>,
    actor: tx::Actor,
    Json(read): Json<Read>,
) -> Result<StatusCode, AppError> {
    if actor.kind != "human" {
        return Err(AppError::Client(
            StatusCode::FORBIDDEN,
            "only the person marks the inbox as read",
        ));
    }
    let mut tx = tx::begin_graph(&db, &actor).await?;
    sqlx::query("update notification set read_at = now() where id = any($1) and read_at is null")
        .bind(&read.ids)
        .execute(&mut *tx)
        .await
        .context("mark notifications")?;
    tx.commit().await.context("commit notifications")?;
    Ok(StatusCode::NO_CONTENT)
}
