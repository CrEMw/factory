//! Native predicates, facts and rules. Each operation runs as the authenticated Hub actor.
//! The catalog, all fields and each atomic program use the same transaction.
mod events;
#[cfg(test)]
mod meeting_pg_tests;
mod objects;
#[cfg(test)]
mod pg_tests;
mod program;
pub(crate) use program::declare_graph;
#[cfg(test)]
mod graph_pg_tests;
mod schema;
pub(crate) mod tickets;

use std::{sync::Arc, time::Duration};

use async_graphql::{
    Request, Response as GraphResponse, ServerError, dynamic::ResolverContext,
    parser::types::OperationType,
};
use axum::{
    Extension, Json,
    body::Body,
    extract::State,
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use dl::{Lit, Pos, Term, Val, Vocab};
use futures_util::StreamExt;
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{PgPool, Postgres, Transaction};
use tokio::sync::Mutex;
use tracing::Instrument;

use crate::{
    AppError,
    callers::Caller,
    graph_records, meetings, telemetry,
    tx::{self, Actor},
};
use events::subscription;
use program::Error;

pub(crate) const PATH: &str = "/api/datalog/graphql";
pub(crate) const READ_PATH: &str = "/api/datalog/read";
pub(crate) const WRITE_PATH: &str = "/api/datalog/write";
const DEFAULT_LIMIT: i64 = 100;
const MAX_LIMIT: i64 = 1000;
type Tx = Transaction<'static, Postgres>;
type SharedTx = Arc<Mutex<Option<Tx>>>;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Operation {
    operation: String,
    request: Request,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Program {
    program: String,
}

impl From<Error> for AppError {
    fn from(Error(status, message): Error) -> Self {
        Self::Json(status, json!({"error":message}))
    }
}

pub(crate) async fn read(
    State(db): State<PgPool>,
    Extension(caller): Extension<Caller>,
    actor: Actor,
    Json(Program { program }): Json<Program>,
) -> Result<Json<Value>, AppError> {
    let mut tx = begin(&db, &caller, &actor, false).await?;
    let vocab = program::catalog(&mut tx).await?;
    let result = program::ask(&mut tx, &vocab, &program, DEFAULT_LIMIT).await?;
    tx.commit().await?;
    Ok(Json(result))
}

pub(crate) async fn write(
    State(db): State<PgPool>,
    Extension(caller): Extension<Caller>,
    actor: Actor,
    Json(Program { program }): Json<Program>,
) -> Result<Json<Value>, AppError> {
    let mut tx = begin(&db, &caller, &actor, true).await?;
    let (result, _) = program::apply_program(&mut tx, &actor, &program).await?;
    tx.commit().await?;
    Ok(Json(result))
}

pub(crate) const APPEND_PATH: &str = "/api/datalog/append_progress";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Append {
    ticket: String,
    circle: String,
    operation_id: String,
    text: String,
}

/// The body trigger writes the receipt in the same transaction. Read the entire
/// ticket journal by key, independent of the history page's display limit.
#[tracing::instrument(name = "ticket.append_progress", skip_all)]
pub(crate) async fn append_progress(
    State(db): State<PgPool>,
    Extension(caller): Extension<Caller>,
    mut actor: Actor,
    Json(input): Json<Append>,
) -> Result<Json<Value>, AppError> {
    use sha2::{Digest, Sha256};
    let Append {
        ticket,
        circle,
        operation_id,
        text,
    } = input;
    let node = objects::object(&ticket).ok_or_else(|| Error::new("Invalid ticket ID"))?;
    if !(1..=128).contains(&operation_id.len())
        || !operation_id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-_.:".contains(&c))
        || circle.is_empty()
        || circle.len() > 256
        || circle.contains('\0')
        || text.trim().is_empty()
        || text.len() > 32_000
        || text.contains('\0')
    {
        return Err(Error::new("Invalid operation ID, circle or progress text").into());
    }
    let key = format!("{:x}", Sha256::digest(operation_id.as_bytes()));
    let digest = format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(&(&circle, &text))?)
    );
    let meta = actor.meta.get_or_insert_with(|| json!({}));
    meta["append_progress"] = json!({"key": key, "digest": digest});
    if !tx::meta_fits(meta) {
        return Err(Error::new("Progress metadata too large").into());
    }
    let mut tx = begin(&db, &caller, &actor, true).await?;
    // Lock before checking for a replay. Under READ COMMITTED the next statement
    // sees a receipt committed by a writer we waited for. RLS applies on retries too.
    let seq: i64 = sqlx::query_scalar(
        "select t.seq from public.tickets t
         join graph.ticket g on g.ticket_seq=t.seq
         join graph.node n on (n.account,n.id)=(g.account,g.node_id)
         where n.account=public.instance_account() and n.id=$1 and n.kind='ticket'
           and n.retired_at is null and n.writer_circle=$2 and n.circle_labels=array[$2]
           and exists (select from datalog.predicate where name='hub_body' and managed)
         for update of t for share of n",
    )
    .bind(node)
    .bind(&circle)
    .fetch_optional(&mut *tx)
    .await
    .map_err(db_error)?
    .ok_or_else(|| {
        Error(
            StatusCode::FORBIDDEN,
            "Ticket not writable in this circle".into(),
        )
    })?;

    let mut replayed = true;
    let (change, bytes) = loop {
        let prior: Option<(String, String, i32)> = sqlx::query_as(
            "select graph.short_id(id),meta->'append_progress'->>'digest',(new->>'bytes')::int
             from public.ticket_change where account=public.instance_account() and ticket_seq=$1
               and field='body' and actor=$2 and actor_kind=$3 and meta->'append_progress'->>'key'=$4",
        )
        .bind(seq).bind(&actor.id).bind(&actor.kind).bind(&key)
        .fetch_optional(&mut *tx).await.map_err(db_error)?;
        if let Some((id, saved, bytes)) = prior {
            if saved != digest {
                return Err(Error(
                    StatusCode::CONFLICT,
                    "Operation ID already used with different input".into(),
                )
                .into());
            }
            break (id, bytes);
        }
        if !replayed {
            return Err(Error::new("Missing progress receipt").into());
        }
        sqlx::query(
            "update public.tickets set body=case when body='' then $2 else body||chr(10)||$2 end,
             updated_at=now() where seq=$1 returning seq",
        )
        .bind(seq)
        .bind(&text)
        .fetch_one(&mut *tx)
        .await
        .map_err(db_error)?;
        replayed = false;
    };
    tx.commit().await?;
    Ok(Json(
        json!({"ticket":ticket, "change":change, "body_bytes":bytes, "replayed":replayed}),
    ))
}

fn select(request: &mut Request, expected: &str) -> Result<OperationType, ServerError> {
    if request.query.is_empty() || request.query.len() > 32_000 {
        return Err(ServerError::new("Invalid GraphQL query length", None));
    }
    let name = request.operation_name.clone();
    let mut operations = request.parsed_query()?.operations.iter();
    let selected = match name {
        Some(name) => operations.find(|(n, _)| n.is_some_and(|n| n.as_str() == name)),
        None if operations.len() == 1 => operations.next(),
        _ => None,
    };
    let (_, operation) =
        selected.ok_or_else(|| ServerError::new("Select a GraphQL operation", None))?;
    let ty = operation.node.ty;
    if ty.to_string() != expected {
        return Err(ServerError::new("GraphQL operation mismatch", None));
    }
    if ty == OperationType::Mutation {
        return Err(ServerError::new("Use write_datalog for writes", None));
    }
    Ok(ty)
}

fn failed(message: &'static str) -> Response {
    Json(GraphResponse::from_errors(vec![ServerError::new(
        message, None,
    )]))
    .into_response()
}

async fn begin(db: &PgPool, caller: &Caller, actor: &Actor, write: bool) -> Result<Tx, AppError> {
    let mut transaction = if write {
        graph_records::check_writer(caller, actor)?;
        if actor.kind == "agent"
            && actor
                .meta
                .as_ref()
                .and_then(|m| m.pointer("/claim/why"))
                .and_then(Value::as_str)
                .is_none_or(|why| why.trim().is_empty())
        {
            return Err(AppError::Client(
                StatusCode::FORBIDDEN,
                "a write claim is required",
            ));
        }
        tx::begin(db, actor).await?
    } else {
        let (tx, reader) = meetings::read_scope(db, caller, actor).await?;
        reader.ok_or(AppError::Client(
            StatusCode::FORBIDDEN,
            "a verified sign-in is required",
        ))?;
        tx
    };
    // A person without a circle still has their private facts. Row security hides the rest.
    tx::require_policy(&mut transaction).await?;
    sqlx::query(
        "select set_config('search_path','pg_catalog,datalog,pg_temp',true),
        set_config('jit','off',true), set_config('statement_timeout','5s',true), set_config('transaction_timeout','30s',true)",
    )
    .execute(&mut *transaction)
    .await?;
    Ok(transaction)
}

pub(crate) async fn execute(
    State(db): State<PgPool>,
    Extension(caller): Extension<Caller>,
    actor: Actor,
    Json(Operation {
        mut request,
        operation,
    }): Json<Operation>,
) -> Result<Response, AppError> {
    let kind = match select(&mut request, &operation) {
        Ok(kind) => kind,
        Err(error) => return Ok(Json(GraphResponse::from_errors(vec![error])).into_response()),
    };
    let mut transaction = begin(&db, &caller, &actor, false).await?;
    let vocab = program::catalog(&mut transaction).await?;
    let Ok(schema) = schema::build(vocab.clone()) else {
        return Ok(failed("Invalid native catalog"));
    };
    if kind == OperationType::Subscription {
        let start = events::position(&mut transaction).await?;
        transaction.commit().await?;
        let feed = events::Feed {
            db,
            actor,
            vocab,
            start,
        };
        let stream = schema
            .execute_stream(request.data(feed))
            .take_until(tokio::time::sleep(Duration::from_secs(60)))
            .map(|response| {
                serde_json::to_string(&response).map(|mut line| {
                    line.push('\n');
                    line
                })
            });
        return Ok((
            [(header::CONTENT_TYPE, "application/x-ndjson")],
            Body::from_stream(stream),
        )
            .into_response());
    }
    let shared = Arc::new(Mutex::new(Some(transaction)));
    let result = schema
        .execute(request.data(shared.clone()).data(actor))
        .await;
    let transaction = shared
        .lock()
        .await
        .take()
        .expect("active graph transaction");
    if result.is_ok() {
        if transaction.commit().await.is_err() {
            return Ok(failed("Datalog transaction did not commit"));
        }
    } else {
        transaction.rollback().await?;
    }
    Ok(Json(result).into_response())
}

fn db_error(error: sqlx::Error) -> Error {
    let code = error.as_database_error().and_then(|e| e.code());
    let message = match code.as_deref() {
        Some("GRDEN" | "42501" | "GRCIR") => {
            return Error(
                StatusCode::FORBIDDEN,
                "Datalog operation not authorized".into(),
            );
        }
        Some("GRCFL") => return Error(StatusCode::CONFLICT, "Circle policy conflict".into()),
        Some("40P01") => {
            return Error(
                StatusCode::CONFLICT,
                "Another program writes the same objects. Send the program again".into(),
            );
        }
        Some("23505") => {
            return Error(StatusCode::CONFLICT, "Conflicting Datalog assertion".into());
        }
        Some("22023" | "23514") => "Invalid Datalog declaration or fact",
        Some("57014" | "54000" | "25P04") => "Datalog query exceeded its resource limit",
        _ => {
            tracing::error!(?code, "Datalog database error");
            return Error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Datalog operation failed".into(),
            );
        }
    };
    Error::new(message)
}

async fn evaluate(
    tx: &mut Tx,
    vocab: &Vocab,
    body: &[Lit],
    limit: usize,
) -> Result<(Vec<String>, Vec<Vec<Value>>), Error> {
    let sql = compile(&vocab.rules_map(), body, vocab, limit).map_err(Error::new)?;
    run(tx, sql).await
}

fn compile(
    rules: &std::collections::HashMap<String, Vec<dl::Clause>>,
    body: &[Lit],
    vocab: &Vocab,
    limit: usize,
) -> Result<dl::Sql, String> {
    if let Some(project) = tickets::project_filter(body, vocab) {
        return tickets::compile_project(rules, body, vocab, limit, project);
    }
    // All uses of a materialized view must refer to the same object, including rule inputs.
    let stored = |l: &Lit| l.pred.starts_with(dl::STORED) || !rules.contains_key(dl::base(&l.pred));
    let Some(key @ Term::Val(Val::Str(code))) = body.first().and_then(|l| l.args.first()) else {
        return dl::sql::compile(rules, body, vocab, limit);
    };
    let point = body.iter().all(|l| {
        l.args.first() == Some(key)
            && l.body.is_empty()
            && (stored(l)
                || rules.get(dl::base(&l.pred)).is_some_and(|clauses| {
                    clauses.iter().all(|c| {
                        c.body.iter().all(|input| {
                            input.body.is_empty()
                                && (dl::is_op(input)
                                    || (stored(input) && input.args.first() == c.head.args.first()))
                        })
                    })
                }))
    });
    let Some(id) = objects::object(code).filter(|_| point) else {
        return dl::sql::compile(rules, body, vocab, limit);
    };
    dl::sql::compile_with_views(rules, body, vocab, limit, &|name, binds| {
        // Match the read views. Keep object visibility and table RLS, but seek by numeric node ID.
        if name == "hub_edge" {
            binds.push(Value::from(id));
            return Some(tickets::edges(&format!(
                "e.src=(${}::jsonb)::bigint",
                binds.len()
            )));
        }
        let (columns, join, condition) = match name {
            "hub_kind" => ("to_jsonb(o.kind) c1", "", ""),
            "hub_effort" => ("to_jsonb(t.effort_sp) c1", "plan.ticket_estimate", ""),
            "hub_delay" => (
                "to_jsonb(t.business_value) c1, to_jsonb(t.time_criticality) c2, to_jsonb(t.risk_opportunity) c3",
                "plan.ticket_wsjf",
                "",
            ),
            "hub_title" => ("to_jsonb(t.summary) c1", "public.tickets", ""),
            "hub_body" => ("to_jsonb(t.body) c1", "public.tickets", " and t.body <> ''"),
            "hub_status" => ("to_jsonb(t.status) c1", "public.tickets", ""),
            "hub_project" => ("to_jsonb(t.project) c1", "public.tickets", ""),
            "hub_priority" => (
                "to_jsonb(t.priority) c1",
                "public.tickets",
                " and t.priority is not null",
            ),
            _ => return None,
        };
        binds.push(Value::from(id));
        let node = format!("(${}::jsonb)::bigint", binds.len());
        // OFFSET 0 keeps the lookup correlated even with nested loops disabled for the outer query.
        let join = match join {
            "" => String::new(),
            "public.tickets" => " join graph.ticket g on g.node_id=o.id cross join lateral (select * from public.tickets where seq=g.ticket_seq and o.kind='ticket' offset 0) t".to_owned(),
            table => format!(" join graph.ticket g on g.node_id=o.id cross join lateral (select * from {table} where (account,ticket_seq)=(g.account,g.ticket_seq) and valid_to is null offset 0) t"),
        };
        Some(format!(
            "select o.ref c0, {columns}, o.writer_circle, o.private_owner from datalog.object o{join} where o.id={node}{condition}"
        ))
    })
}

async fn run(tx: &mut Tx, sql: dl::Sql) -> Result<(Vec<String>, Vec<Vec<Value>>), Error> {
    let mut query = sqlx::query_scalar::<_, sqlx::types::Json<Vec<Vec<Value>>>>(&sql.text);
    for bind in sql.binds {
        query = query.bind(bind);
    }
    // The planner cannot estimate row security: it expects a row or two and would compare every pair of rows.
    sqlx::query("set local enable_nestloop=off")
        .execute(&mut **tx)
        .await
        .map_err(db_error)?;
    let rows = query
        .fetch_one(&mut **tx)
        .instrument(telemetry::db_span("evaluate Datalog"))
        .await
        .map_err(db_error)?
        .0;
    Ok((sql.vars, rows))
}

async fn rows_of(
    ctx: &ResolverContext<'_>,
    vocab: &Vocab,
    name: &str,
    known: &[Option<Value>],
    limit: usize,
) -> async_graphql::Result<Vec<Vec<Value>>> {
    let pos = Pos { line: 1, col: 1 };
    let args = known
        .iter()
        .enumerate()
        .map(|(i, value)| match value {
            Some(value) => Term::Val(Val::from_json(value)),
            None => Term::Var(format!("V{i}")),
        })
        .collect();
    let goal = Lit {
        pred: name.into(),
        args,
        negated: false,
        pos,
        arg_pos: vec![pos; known.len()],
        body: vec![],
    };
    let mut guard = ctx.data::<SharedTx>()?.lock().await;
    let tx = guard.as_mut().expect("active graph operation");
    let (_, rows) = evaluate(tx, vocab, &[goal], limit).await?;
    Ok(rows
        .into_iter()
        .map(|row| {
            let mut values = row.into_iter();
            known
                .iter()
                .map(|k| k.clone().or_else(|| values.next()).unwrap_or_default())
                .collect()
        })
        .collect())
}
