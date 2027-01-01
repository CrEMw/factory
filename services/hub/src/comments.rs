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

/// Notifications on one page of the inbox, newest first.
const INBOX: i64 = 100;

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

/// Adds a comment. Also the write of `hub_comment` in Datalog.
pub(crate) async fn add(
    tx: &mut Transaction<'_, Postgres>,
    seq: i64,
    text: &str,
) -> sqlx::Result<()> {
    sqlx::query("insert into public.ticket_comment (ticket_seq, text) values ($1, $2)")
        .bind(seq)
        .bind(text)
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
    let (seq, writable) = ticket(&mut tx, &code).await?;
    if !writable {
        return Err(AppError::Client(
            StatusCode::FORBIDDEN,
            "graph write not authorized",
        ));
    }
    add(&mut tx, seq, text).await.context("insert comment")?;
    tx.commit().await.context("commit comment")?;
    Ok(StatusCode::NO_CONTENT)
}

pub(crate) async fn withdraw(
    State(db): State<PgPool>,
    actor: tx::Actor,
    Path((code, id)): Path<(String, i64)>,
) -> Result<StatusCode, AppError> {
    let mut tx = tx::begin_graph(&db, &actor).await?;
    let (seq, _) = ticket(&mut tx, &code).await?;
    let gone = sqlx::query("delete from ticket_comment where id = $1 and ticket_seq = $2")
        .bind(id)
        .bind(seq)
        .execute(&mut *tx)
        .await
        .context("delete comment")?
        .rows_affected();
    if gone == 0 {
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
    let inbox: Value = sqlx::query_scalar(
        "with mine as materialized ( \
           select n.id, n.reason, n.read_at is not null as read, c.at, c.new, c.actor_kind as kind, \
                  coalesce(c.meta->>'owner', c.actor) as author, t.code, t.summary \
           from notification n join ticket_change c on c.id = n.change_id join tickets t on t.seq = c.ticket_seq) \
         select jsonb_build_object('unread', (select count(*) from mine where not read), 'items', \
           (select coalesce(jsonb_agg(to_jsonb(m) order by m.id desc), '[]') from (select * from mine order by id desc limit $1) m))",
    )
    .bind(query.limit.unwrap_or(INBOX).clamp(0, INBOX))
    .fetch_one(&mut *tx)
    .await
    .context("select inbox")?;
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
