//! The installation's graph types, relation rules and property definitions.

use anyhow::Context;
use axum::{Extension, Json, extract::State, http::StatusCode};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{PgPool, Postgres, Transaction, types::Json as DbJson};
use tracing::Instrument;

use crate::{
    AppError, bad,
    callers::Caller,
    meetings, telemetry,
    tx::{self, Actor},
};

pub(crate) const PATH: &str = "/api/ontology";
pub(crate) const CIRCLE_POLICY_PATH: &str = "/api/ontology/circle-policy";
pub(crate) const EDIT_BODY_LIMIT: usize = 64 * 1024;

async fn circle_policy_revisions(
    tx: &mut Transaction<'_, Postgres>,
) -> anyhow::Result<(Option<i32>, Option<i32>)> {
    #[cfg(test)]
    if crate::pg_tests::replaying_history(tx).await? {
        return Ok((None, None));
    }
    sqlx::query_as("select graph.circle_policy_revision(), graph.member_policy_revision()")
        .fetch_one(&mut **tx)
        .instrument(telemetry::db_span("read circle policy revision"))
        .await
        .context("read circle policy revision")
}

/// A single snapshot of the type catalog. It does not read node or edge instances.
pub(crate) async fn get(
    State(db): State<PgPool>,
    Extension(caller): Extension<Caller>,
    actor: Actor,
) -> Result<Json<Value>, AppError> {
    let (mut tx, reader) = meetings::read_scope(&db, &caller, &actor).await?;
    reader.ok_or(AppError::Client(
        StatusCode::FORBIDDEN,
        "a verified sign-in is required",
    ))?;
    let (revision, member_revision) = circle_policy_revisions(&mut tx).await?;
    if let Err(error) = tx::require_graph_scope(&mut tx).await {
        let Some(revision) =
            revision.filter(|_| matches!(&error, AppError::Client(StatusCode::FORBIDDEN, _)))
        else {
            return Err(error);
        };
        tx.commit().await.context("close circle policy snapshot")?;
        return Ok(Json(json!({
            "scoped": true, "control_only": true, "circle_policy_revision": revision,
            "node_kinds": [], "edge_types": []
        })));
    }
    let catalog = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        r#"
        select jsonb_build_object(
            'scoped', graph.scoped(),
            'circle_policy_revision', $1::integer,
            'member_policy_revision', $2::integer,
            'circles', graph.visible_circles(),
            'edit_scopes', graph.ontology_edit_scopes(),
            'node_kinds', (
                select coalesce(jsonb_agg(jsonb_build_object(
                    'name', initcap(replace(n.kind, '_', ' ')),
                    'label', n.kind,
                    'writable', exists (
                        select 1 from graph.node_write_policy w where (w.account, w.kind) = (n.account, n.kind)
                    ) and (
                        graph.writable(n.circle_labels, n.writer_circle) or exists (
                            select 1 from unnest(graph.visible_circles()) c(id)
                            where graph.writable(graph.scope_labels(n.circle_labels) || array[c.id], c.id)
                        )
                    ),
                    'parent_writable', {parent_writable},
                    'properties', coalesce((
                        select jsonb_object_agg(p.key, p.descriptor)
                        from graph.property_definition p
                        where p.account = n.account and p.node_kind = n.kind and graph.visible(p.circle_labels)
                    ), '{{}}'::jsonb)
                ) order by n.kind), '[]'::jsonb)
                from graph.node_kind n
                where n.account = (select public.instance_account()) and graph.visible(n.circle_labels)
            ),
            'edge_types', (
                select coalesce(jsonb_agg(jsonb_build_object(
                    'name', initcap(replace(r.rel, '_', ' ')),
                    'label', r.rel,
                    'from', r.src_kind,
                    'to', r.dst_kind,
                    'single', r.single,
                    'acyclic', r.acyclic,
                    'needs_confirm', r.needs_confirm,
                    'linkable', ({linkable}),
                    'properties', coalesce((
                        select jsonb_object_agg(p.key, p.descriptor)
                        from graph.property_definition p
                        where p.account = r.account and p.rel = r.rel
                          and p.src_kind = r.src_kind and p.dst_kind = r.dst_kind and graph.visible(p.circle_labels)
                    ), '{{}}'::jsonb)
                ) order by r.rel, r.src_kind, r.dst_kind), '[]'::jsonb)
                from graph.rel_shape r
                join graph.node_kind src on (src.account,src.kind) = (r.account,r.src_kind)
                join graph.node_kind dst on (dst.account,dst.kind) = (r.account,r.dst_kind)
                where r.account = (select public.instance_account())
                  and graph.visible(r.circle_labels) and graph.visible(src.circle_labels) and graph.visible(dst.circle_labels)
            )
        )
        "#,
        linkable = crate::graph::edge_linkable_catalog(),
        parent_writable = if crate::migrations::uses_baseline() {
            "graph.node_parent_writable_kind(n.account,n.kind)"
        } else {
            "false"
        },
    )))
    .bind(revision)
    .bind(member_revision)
    .fetch_one(&mut *tx)
    .instrument(telemetry::db_span("select ontology catalog"))
    .await
    .context("select ontology catalog")?;
    tx.commit().await.context("close ontology snapshot")?;
    Ok(Json(catalog))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Edit {
    scope: Option<String>,
    expected_revision: i32,
    definitions: Value,
}

fn edit_error(error: sqlx::Error) -> AppError {
    if let Some(cause) = error.as_database_error() {
        match cause.code().as_deref() {
            Some("GRDEN" | "42501") => {
                return AppError::Client(StatusCode::FORBIDDEN, "ontology edit not authorized");
            }
            Some("GRCFL" | "23505") => {
                return AppError::Client(
                    StatusCode::CONFLICT,
                    "ontology revision or definition conflict",
                );
            }
            Some("22023" | "GPRVL") => return bad("invalid ontology definitions"),
            _ => (),
        }
    }
    anyhow::Error::new(error)
        .context("apply ontology definitions")
        .into()
}

pub(crate) async fn apply(
    State(db): State<PgPool>,
    Extension(caller): Extension<Caller>,
    actor: Actor,
    Json(input): Json<Edit>,
) -> Result<Json<Value>, AppError> {
    meetings::graph_reader(&caller, &actor)?.ok_or(AppError::Client(
        StatusCode::FORBIDDEN,
        "a verified sign-in is required",
    ))?;
    let mut tx = tx::begin_graph(&db, &actor).await?;
    let result = sqlx::query_scalar("select graph.apply_ontology($1, $2, $3)")
        .bind(input.scope)
        .bind(input.expected_revision)
        .bind(DbJson(input.definitions))
        .fetch_one(&mut *tx)
        .await
        .map_err(edit_error)?;
    tx.commit().await.map_err(edit_error)?;
    Ok(Json(result))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CirclePolicyEdit {
    expected_revision: i32,
    request_key: String,
    policy: Value,
}

fn policy_error(error: sqlx::Error) -> AppError {
    if let Some(cause) = error.as_database_error() {
        match cause.code().as_deref() {
            Some("GRDEN" | "42501") => {
                return AppError::Client(
                    StatusCode::FORBIDDEN,
                    "circle policy change not authorized",
                );
            }
            Some("GRCFL" | "23505") => {
                return AppError::Client(
                    StatusCode::CONFLICT,
                    "circle policy revision or request conflict",
                );
            }
            Some("22023" | "GRCIR") => return bad("invalid circle policy"),
            _ => (),
        }
    }
    anyhow::Error::new(error)
        .context("apply circle policy")
        .into()
}

pub(crate) async fn apply_circle_policy(
    State(db): State<PgPool>,
    Extension(caller): Extension<Caller>,
    actor: Actor,
    Json(input): Json<CirclePolicyEdit>,
) -> Result<Json<Value>, AppError> {
    crate::graph_records::check_writer(&caller, &actor)?;
    let mut tx = tx::begin(&db, &actor).await?;
    let result = sqlx::query_scalar("select graph.apply_circle_policy($1, $2, $3)")
        .bind(input.expected_revision)
        .bind(input.request_key)
        .bind(DbJson(input.policy))
        .fetch_one(&mut *tx)
        .instrument(telemetry::db_span("apply circle policy"))
        .await
        .map_err(policy_error)?;
    tx.commit().await.map_err(policy_error)?;
    Ok(Json(result))
}

#[cfg(test)]
mod pg_tests {
    use axum::{Extension, Json, extract::State};
    use sqlx::PgPool;

    use super::get;

    #[tokio::test]
    #[ignore = "needs HUB_TEST_DB_URI: sh tools/test-graph-pg.sh"]
    async fn ontology_reads_only_installed_type_metadata() {
        if crate::migrations::Source::from_env().unwrap() != crate::migrations::Source::Baseline {
            return;
        }
        let db = crate::pg_tests::db().await;
        let owner = PgPool::connect(&std::env::var("HUB_TEST_DB_URI").unwrap())
            .await
            .unwrap();
        sqlx::query(
            "insert into graph.node_kind (account, kind) \
             values ('ontology-test-other', 'foreign_catalog_only'), ('ontology-test-other', 'ticket') \
             on conflict do nothing",
        )
        .execute(&owner)
        .await
        .unwrap();
        sqlx::query(
            "insert into graph.property_definition (account, node_kind, key, descriptor) \
             values ('ontology-test-other', 'ticket', 'foreign_catalog_only', '{\"type\":\"string\"}') \
             on conflict do nothing",
        )
        .execute(&owner)
        .await
        .unwrap();

        let Ok(Json(catalog)) = get(
            State(db),
            Extension(crate::callers::Caller("hub-web".into())),
            crate::tx::Actor {
                id: "user:ontology-test".into(),
                kind: "human".into(),
                meta: None,
            },
        )
        .await
        else {
            panic!("expected the installation ontology");
        };
        let kinds = catalog["node_kinds"].as_array().unwrap();
        assert_eq!(catalog["scoped"], false);
        let ticket = kinds.iter().find(|row| row["label"] == "ticket").unwrap();
        assert_eq!(ticket["name"], "Ticket");
        assert_eq!(ticket["properties"]["summary"]["type"], "string");
        assert_eq!(ticket["properties"]["wsjf"]["type"], "integer");
        assert_eq!(ticket["properties"]["wsjf"]["storage"], "native");
        assert_eq!(ticket["properties"]["wsjf"]["required"], false);
        assert!(!catalog.to_string().contains("foreign_catalog_only"));

        let edges = catalog["edge_types"].as_array().unwrap();
        let blocks = edges.iter().find(|row| row["label"] == "blocks").unwrap();
        assert_eq!(blocks["from"], "ticket");
        assert_eq!(blocks["to"], "ticket");
        assert_eq!(blocks["acyclic"], true);
        assert_eq!(blocks["linkable"], true);
        assert!(blocks["properties"].is_object());
        for label in ["contains", "has_transcript", "in_repository", "tracks"] {
            let shape = edges.iter().find(|row| row["label"] == label).unwrap();
            assert_eq!(shape["linkable"], false, "{label}");
        }
        let evidence = edges
            .iter()
            .find(|row| row["label"] == "discussed_in")
            .unwrap();
        assert_eq!(evidence["linkable"], true);
    }
}
