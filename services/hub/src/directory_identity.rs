//! Directory identities are registered explicitly and used to verify a person's self-binding.

use std::convert::Infallible;

use anyhow::Context;
use axum::{
    extract::FromRequestParts,
    http::{StatusCode, request::Parts},
};
use serde::{Deserialize, Deserializer, de::Error};
use sqlx::{Postgres, Transaction};

use crate::{AppError, bad, callers::Caller, graph_records::NodeRecord, migrations};

const TENANT_HEADER: &str = "x-hub-entra-tenant-id";
const OBJECT_HEADER: &str = "x-hub-entra-object-id";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DirectoryIdentity {
    #[serde(deserialize_with = "directory_uuid")]
    tenant_id: String,
    #[serde(deserialize_with = "directory_uuid")]
    object_id: String,
}

fn canonical_uuid(value: &str) -> Option<String> {
    (value.len() == 36
        && value != "00000000-0000-0000-0000-000000000000"
        && value.bytes().enumerate().all(|(index, byte)| {
            if matches!(index, 8 | 13 | 18 | 23) {
                byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        }))
    .then(|| value.to_ascii_lowercase())
}

fn directory_uuid<'de, D: Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    let value = String::deserialize(deserializer)?;
    canonical_uuid(&value).ok_or_else(|| D::Error::custom("expected a nonzero UUID"))
}

/// Hub Web supplies the immutable pair from the current verified identity.
pub(crate) struct VerifiedDirectoryIdentity(pub Option<DirectoryIdentity>);

impl<S: Send + Sync> FromRequestParts<S> for VerifiedDirectoryIdentity {
    type Rejection = Infallible;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Self::Rejection> {
        let pair = || {
            if parts.extensions.get::<Caller>()?.0 != "hub-web" {
                return None;
            }
            let header = |name| {
                let values = parts.headers.get_all(name);
                let mut values = values.iter();
                let value = values.next()?.to_str().ok()?;
                if values.next().is_some() {
                    return None;
                }
                canonical_uuid(value)
            };
            Some(DirectoryIdentity {
                tenant_id: header(TENANT_HEADER)?,
                object_id: header(OBJECT_HEADER)?,
            })
        };
        Ok(Self(pair()))
    }
}

impl DirectoryIdentity {
    pub(crate) async fn set_verified(
        &self,
        tx: &mut Transaction<'_, Postgres>,
    ) -> anyhow::Result<()> {
        sqlx::query("select set_config('hub.entra_tenant_id',$1,true), set_config('hub.entra_object_id',$2,true)")
            .bind(&self.tenant_id)
            .bind(&self.object_id)
            .execute(&mut **tx)
            .await
            .context("set verified directory identity")?;
        Ok(())
    }
}

#[derive(sqlx::FromRow)]
struct Registration {
    created: bool,
    #[sqlx(flatten)]
    node: NodeRecord,
}

pub(crate) async fn register(
    tx: &mut Transaction<'_, Postgres>,
    identity: DirectoryIdentity,
    name: &str,
) -> Result<(bool, NodeRecord), AppError> {
    if !migrations::uses_baseline() {
        return Err(AppError::Client(
            StatusCode::FORBIDDEN,
            "directory registration unavailable",
        ));
    }
    let name = name.trim();
    if !(1..=200).contains(&name.chars().count()) || name.chars().any(char::is_control) {
        return Err(bad(
            "person name must contain 1 to 200 characters without control characters",
        ));
    }
    let Registration { created, node } = sqlx::query_as(
        "select * from graph.register_directory_person($1::text::uuid,$2::text::uuid,$3)",
    )
    .bind(identity.tenant_id)
    .bind(identity.object_id)
    .bind(name)
    .fetch_one(&mut **tx)
    .await
    .map_err(|error| {
        let code = error.as_database_error().and_then(|cause| cause.code());
        match code.as_deref() {
            Some("GRDEN") => AppError::Client(
                StatusCode::FORBIDDEN,
                "directory registration is not authorized",
            ),
            Some("GRCFL" | "23505") => AppError::Client(
                StatusCode::CONFLICT,
                "directory person already registered with different content",
            ),
            _ => anyhow::Error::new(error)
                .context("register directory person")
                .into(),
        }
    })?;
    Ok((created, node))
}
