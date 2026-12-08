//! The installation's graph types, relation rules and property definitions.

use anyhow::Context;
use axum::{Extension, Json, extract::State, http::StatusCode};
use serde_json::Value;
use sqlx::PgPool;
use tracing::Instrument;

use crate::{AppError, callers::Caller, meetings, telemetry, tx::Actor};

/// A single snapshot of the type catalog. It does not read node or edge instances.
pub(crate) async fn get(
    State(db): State<PgPool>,
    Extension(caller): Extension<Caller>,
    actor: Actor,
) -> Result<Json<Value>, AppError> {
    let (mut tx, reader) = meetings::read_scope(&db, &caller, &actor).await?;
    if reader.is_none() {
        return Err(AppError::Client(
            StatusCode::FORBIDDEN,
            "a verified sign-in is required",
        ));
    }
    let catalog = sqlx::query_scalar(
        r#"
        select jsonb_build_object(
            'scoped', graph.scoped(),
            'circles', graph.visible_circles(),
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
                    'properties', coalesce((
                        select jsonb_object_agg(p.key, p.descriptor)
                        from graph.property_definition p
                        where p.account = n.account and p.node_kind = n.kind and graph.visible(p.circle_labels)
                    ), '{}'::jsonb)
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
                    'properties', coalesce((
                        select jsonb_object_agg(p.key, p.descriptor)
                        from graph.property_definition p
                        where p.account = r.account and p.rel = r.rel
                          and p.src_kind = r.src_kind and p.dst_kind = r.dst_kind and graph.visible(p.circle_labels)
                    ), '{}'::jsonb)
                ) order by r.rel, r.src_kind, r.dst_kind), '[]'::jsonb)
                from graph.rel_shape r
                join graph.node_kind src on (src.account,src.kind) = (r.account,r.src_kind)
                join graph.node_kind dst on (dst.account,dst.kind) = (r.account,r.dst_kind)
                where r.account = (select public.instance_account())
                  and graph.visible(r.circle_labels) and graph.visible(src.circle_labels) and graph.visible(dst.circle_labels)
            )
        )
        "#,
    )
    .fetch_one(&mut *tx)
    .instrument(telemetry::db_span("select ontology catalog"))
    .await
    .context("select ontology catalog")?;
    tx.commit().await.context("close ontology snapshot")?;
    Ok(Json(catalog))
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
        assert!(!catalog.to_string().contains("foreign_catalog_only"));

        let edges = catalog["edge_types"].as_array().unwrap();
        let blocks = edges.iter().find(|row| row["label"] == "blocks").unwrap();
        assert_eq!(blocks["from"], "ticket");
        assert_eq!(blocks["to"], "ticket");
        assert_eq!(blocks["acyclic"], true);
        assert!(blocks["properties"].is_object());
    }
}
