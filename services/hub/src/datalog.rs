//! Native predicates, facts and rules. Each operation runs as the authenticated Hub actor.
//! The catalog, all fields and each atomic program use the same transaction.
mod events;
#[cfg(test)]
mod meeting_pg_tests;
#[cfg(test)]
mod pg_tests;
mod program;
#[cfg(test)]
mod rehearsal_pg_tests;
mod schema;

use std::{sync::Arc, time::Duration};

use async_graphql::{
    Error, Request, Response as GraphResponse, ServerError, dynamic::ResolverContext,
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
use serde_json::Value;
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
use program::apply_program;

pub(crate) const PATH: &str = "/api/datalog/graphql";
type Tx = Transaction<'static, Postgres>;
type SharedTx = Arc<Mutex<Option<Tx>>>;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Operation {
    operation: String,
    request: Request,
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
    Ok(ty)
}

fn failed(message: &'static str) -> Response {
    Json(GraphResponse::from_errors(vec![ServerError::new(
        message, None,
    )]))
    .into_response()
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
    let mut transaction = if kind == OperationType::Mutation {
        graph_records::check_writer(&caller, &actor)?;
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
        tx::begin_graph(&db, &actor).await?
    } else {
        meetings::read_graph_scope(&db, &caller, &actor).await?.0
    };
    sqlx::query(
        "select set_config('search_path','pg_catalog,datalog,pg_temp',true),
        set_config('statement_timeout','5s',true), set_config('transaction_timeout','30s',true)",
    )
    .execute(&mut *transaction)
    .await?;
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
    let mut result = schema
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
        if kind == OperationType::Mutation {
            result.data = async_graphql::Value::Null;
        }
    }
    Ok(Json(result).into_response())
}

fn db_error(error: sqlx::Error) -> Error {
    let code = error.as_database_error().and_then(|e| e.code());
    let message = match code.as_deref() {
        Some("GRDEN" | "42501" | "GRCIR") => "Datalog operation not authorized",
        Some("23505") => "Conflicting Datalog assertion",
        Some("22023" | "23514") => "Invalid Datalog declaration or fact",
        Some("57014" | "54000" | "25P04") => "Datalog query exceeded its resource limit",
        _ => {
            tracing::error!(?code, "Datalog database error");
            "Datalog operation failed"
        }
    };
    Error::new(message)
}

async fn evaluate(
    tx: &mut Tx,
    vocab: &Vocab,
    body: &[Lit],
    limit: usize,
) -> async_graphql::Result<(Vec<String>, Vec<Vec<Value>>)> {
    let sql = dl::sql::compile(&vocab.rules_map(), body, vocab, limit).map_err(Error::new)?;
    let mut query = sqlx::query_scalar::<_, sqlx::types::Json<Vec<Vec<Value>>>>(&sql.text);
    for bind in sql.binds {
        query = query.bind(bind);
    }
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
