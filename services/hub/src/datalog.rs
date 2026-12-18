//! Native predicates, facts and rules. Each operation runs as the authenticated Hub actor.
//! The catalog, all fields and each atomic program use the same transaction.
mod events;
#[cfg(test)]
mod meeting_pg_tests;
#[cfg(test)]
mod pg_tests;
mod program;
pub(crate) use program::refresh_graph;
#[cfg(test)]
mod rehearsal_pg_tests;
mod schema;

use std::{sync::Arc, time::Duration};

use async_graphql::{
    Request, Response as GraphResponse, ServerError, dynamic::ResolverContext,
    parser::types::OperationType,
};
use axum::{
    Extension, Json,
    body::Body,
    extract::State,
    http::{HeaderMap, StatusCode, header},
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
pub(crate) struct Read {
    program: String,
    limit: Option<i64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Write {
    program: String,
    circle: Option<String>,
    source_key: Option<String>,
    #[serde(default)]
    private: bool,
}

impl From<Error> for AppError {
    fn from(Error(status, message): Error) -> Self {
        Self::Json(status, json!({"error":message}))
    }
}

// Keep JSON clients on Axum's normal extractor. Plain programs carry routing
// metadata separately, never inferred from caller-supplied Datalog terms.
async fn input<T: serde::de::DeserializeOwned>(
    request: axum::extract::Request,
    plain: impl FnOnce(String, &HeaderMap) -> Result<T, AppError>,
) -> Result<T, AppError> {
    use axum::extract::FromRequest;
    let headers = request.headers();
    if headers.get_all(header::CONTENT_TYPE).iter().count() != 1 {
        return Err(crate::bad("Expected one Content-Type"));
    }
    if headers[header::CONTENT_TYPE]
        .to_str()
        .unwrap_or_default()
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .eq_ignore_ascii_case("text/plain")
    {
        let headers = headers.clone();
        let program = String::from_request(request, &())
            .await
            .map_err(|e| AppError::Client(e.status(), "Expected a UTF-8 program"))?;
        return plain(program, &headers);
    }
    Json::<T>::from_request(request, &())
        .await
        .map(|Json(value)| value)
        .map_err(|e| AppError::Json(e.status(), json!({"error": e.body_text()})))
}

fn write_text(program: String, headers: &HeaderMap) -> Result<Write, AppError> {
    let required = |key: &'static str| {
        let mut values = headers.get_all(key).iter();
        let value = values
            .next()
            .and_then(|v| v.to_str().ok())
            .filter(|v| !v.trim().is_empty());
        value
            .filter(|_| values.next().is_none())
            .ok_or_else(|| crate::bad(key))
    };
    Ok(Write {
        program,
        circle: Some(required("x-hub-circle")?.into()),
        source_key: Some(required("x-hub-source-key")?.into()),
        private: required("x-hub-private")?
            .parse()
            .map_err(|_| crate::bad("Expected true or false"))?,
    })
}

pub(crate) async fn read(
    State(db): State<PgPool>,
    Extension(caller): Extension<Caller>,
    actor: Actor,
    request: axum::extract::Request,
) -> Result<Json<Value>, AppError> {
    let input = input(request, |program, _| {
        Ok(Read {
            program,
            limit: None,
        })
    })
    .await?;
    let mut tx = begin(&db, &caller, &actor, false).await?;
    let vocab = program::catalog(&mut tx).await?;
    let result = program::ask(
        &mut tx,
        &vocab,
        &input.program,
        input.limit.unwrap_or(DEFAULT_LIMIT),
    )
    .await?;
    tx.commit().await?;
    Ok(Json(result))
}

pub(crate) async fn write(
    State(db): State<PgPool>,
    Extension(caller): Extension<Caller>,
    actor: Actor,
    request: axum::extract::Request,
) -> Result<Json<Value>, AppError> {
    let input = input(request, write_text).await?;
    let mut tx = begin(&db, &caller, &actor, true).await?;
    let result = program::apply_program(
        &mut tx,
        &actor,
        &input.program,
        input.circle.as_deref(),
        input.private,
        input.source_key.as_deref(),
    )
    .await?;
    tx.commit().await?;
    Ok(Json(result))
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
        tx::begin_graph(db, actor).await?
    } else {
        meetings::read_graph_scope(db, caller, actor).await?.0
    };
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
    let sql = dl::sql::compile(&vocab.rules_map(), body, vocab, limit).map_err(Error::new)?;
    run(tx, sql).await
}

async fn run(tx: &mut Tx, sql: dl::Sql) -> Result<(Vec<String>, Vec<Vec<Value>>), Error> {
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
