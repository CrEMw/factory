//! Virtual team registration at the circle policy boundary.

use axum::http::StatusCode;
use sqlx::{Postgres, Transaction};
use tracing::Instrument;

use crate::{AppError, bad, graph, graph_records::NodeRecord, telemetry};

pub(crate) const KIND: &str = "virtual_team";

#[derive(sqlx::FromRow)]
struct Registration {
    created: bool,
    #[sqlx(flatten)]
    node: NodeRecord,
}

pub(crate) async fn register(
    tx: &mut Transaction<'_, Postgres>,
    key: &str,
    name: &str,
    circle: &str,
) -> Result<(bool, NodeRecord), AppError> {
    let result: Registration =
        sqlx::query_as("select * from graph.register_virtual_team($1, $2, $3)")
            .bind(key)
            .bind(name)
            .bind(circle)
            .fetch_one(&mut **tx)
            .instrument(telemetry::db_span("register virtual team"))
            .await
            .map_err(registration_error)?;
    Ok((result.created, result.node))
}

fn registration_error(error: sqlx::Error) -> AppError {
    if let sqlx::Error::Database(cause) = &error {
        match cause.code().as_deref() {
            Some("GRDEN") => {
                return AppError::Client(
                    StatusCode::FORBIDDEN,
                    "virtual team registration is not authorized",
                );
            }
            Some("GRCFL") => {
                return AppError::Client(StatusCode::CONFLICT, "virtual team key already exists");
            }
            Some("22023") => return bad("invalid virtual team registration"),
            _ => (),
        }
    }
    graph::write_error(error, "register virtual team")
}
