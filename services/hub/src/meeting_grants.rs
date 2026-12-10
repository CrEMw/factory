//! Audited write delegation for one imported meeting occurrence.

use anyhow::Context;
use axum::{Extension, Json, extract::State, http::StatusCode};
use serde::Deserialize;
use serde_json::Value;
use sqlx::PgPool;

use crate::{AppError, bad, callers::Caller, graph_records, migrations, tx};

pub(crate) const PATH: &str = "/api/property-graph/meeting-write-grants";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct GrantInput {
    meeting: String,
    person: String,
    enabled: bool,
}

pub(crate) async fn set(
    State(db): State<PgPool>,
    Extension(caller): Extension<Caller>,
    actor: tx::Actor,
    Json(input): Json<GrantInput>,
) -> Result<Json<Value>, AppError> {
    graph_records::check_writer(&caller, &actor)?;
    if !migrations::uses_baseline() {
        return Err(AppError::Client(
            StatusCode::NOT_FOUND,
            "occurrence grants unavailable",
        ));
    }
    let node_id = |id: &str| {
        id.parse::<i64>()
            .ok()
            .filter(|n| *n > 0 && n.to_string() == id)
            .ok_or_else(|| bad("invalid graph node ID"))
    };
    let meeting = node_id(&input.meeting)?;
    let person = node_id(&input.person)?;
    let mut transaction = tx::begin_graph(&db, &actor).await?;
    let result = sqlx::query_scalar("select graph.set_meeting_knowledge_grant($1,$2,$3)")
        .bind(meeting)
        .bind(person)
        .bind(input.enabled)
        .fetch_one(&mut *transaction)
        .await
        .map_err(|error| match &error {
            sqlx::Error::Database(cause) if cause.code().as_deref() == Some("P0002") => {
                AppError::Client(
                    StatusCode::NOT_FOUND,
                    "active registered meeting reader required",
                )
            }
            _ => anyhow::Error::new(error)
                .context("set occurrence write grant")
                .into(),
        })?;
    transaction
        .commit()
        .await
        .context("commit occurrence grant")?;
    Ok(Json(result))
}
