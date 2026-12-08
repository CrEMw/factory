//! Durable graph invalidations for a verified reader.

use anyhow::Context;
use aws_lc_rs::{
    aead::{AES_256_GCM, Aad, LessSafeKey, NONCE_LEN, Nonce, UnboundKey},
    rand,
};
use axum::{
    Extension, Json,
    extract::{Query, State},
    http::StatusCode,
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::PgPool;

use crate::{AppError, bad, callers::Caller, meetings, property_graph::VISIBLE, tx::Actor};

pub(crate) const PATH: &str = "/api/graph-events";

#[derive(Deserialize)]
pub(crate) struct Filter {
    after: Option<String>,
    limit: Option<i64>,
}

struct Position {
    xid: u64,
    id: i64,
    initial_snapshot: String,
}

fn decode(key: &LessSafeKey, reader: &str, cursor: &str) -> Result<Position, AppError> {
    let invalid = || bad("invalid graph event cursor");
    let mut bytes = URL_SAFE_NO_PAD.decode(cursor).map_err(|_| invalid())?;
    let (nonce, data) = bytes.split_at_mut_checked(NONCE_LEN).ok_or_else(invalid)?;
    let nonce = Nonce::try_assume_unique_for_key(nonce).map_err(|_| invalid())?;
    let plain = key
        .open_in_place(nonce, Aad::from(reader.as_bytes()), data)
        .map_err(|_| invalid())?;
    let (position, initial_snapshot) = plain.split_at_checked(16).ok_or_else(invalid)?;
    let xid = u64::from_be_bytes(position[..8].try_into().map_err(|_| invalid())?);
    let id = i64::from_be_bytes(position[8..].try_into().map_err(|_| invalid())?);
    let initial_snapshot = std::str::from_utf8(initial_snapshot)
        .map_err(|_| invalid())?
        .trim_end_matches('\0')
        .to_owned();
    Ok(Position {
        xid,
        id,
        initial_snapshot,
    })
}

fn encode(
    key: &LessSafeKey,
    reader: &str,
    position: &Position,
    scoped: bool,
) -> anyhow::Result<String> {
    let mut nonce = [0; NONCE_LEN];
    rand::fill(&mut nonce).map_err(|_| anyhow::anyhow!("generate graph event cursor nonce"))?;
    // Pad the snapshot as well as positions in scoped mode so cursor length reveals no other actors' writes.
    let mut data = position.xid.to_be_bytes().to_vec();
    data.extend(position.id.to_be_bytes());
    data.extend(position.initial_snapshot.as_bytes());
    if scoped {
        anyhow::ensure!(data.len() <= 3072, "graph event snapshot is too large");
        data.resize(3072, 0);
    }
    key.seal_in_place_append_tag(
        Nonce::assume_unique_for_key(nonce),
        Aad::from(reader.as_bytes()),
        &mut data,
    )
    .map_err(|_| anyhow::anyhow!("seal graph event cursor"))?;
    let mut bytes = nonce.to_vec();
    bytes.extend(data);
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

// Limit to a finalized transaction prefix. A later commit cannot appear behind a cursor already sent to a reader.
// The initial snapshot removes previously committed events stranded behind the first active transaction at start.
const EVENTS: &str = "
select e.xid::text, e.id, e.kind, src.public_id
from graph.event e
join visible src on src.id = e.node_id
left join visible dst on dst.id = e.other_node_id
where e.account = public.instance_account()
  and graph.visible(e.circle_labels)
  and (e.other_node_id is null or dst.id is not null)
  and (e.xid, e.id) > ($2::text::xid8, $3)
  and e.xid < $4::text::xid8
  and not pg_visible_in_snapshot(e.xid, $5::text::pg_snapshot)
order by e.xid, e.id limit $6";

pub(crate) async fn get(
    State(db): State<PgPool>,
    Extension(caller): Extension<Caller>,
    actor: Actor,
    Query(filter): Query<Filter>,
) -> Result<Json<Value>, AppError> {
    let (_, limit) = meetings::bounds(None, filter.limit, 50, 100)?;
    let (mut tx, reader) = meetings::read_scope(&db, &caller, &actor).await?;
    let reader = reader.ok_or(AppError::Client(
        StatusCode::FORBIDDEN,
        "a verified sign-in is required",
    ))?;
    let (secret, snapshot, safe, scoped): (Vec<u8>, String, String, bool) = sqlx::query_as(
        "select secret, s::text, pg_snapshot_xmin(s)::text, graph.scoped() from graph.event_cursor_key \
         cross join (select pg_current_snapshot() as s) snapshot",
    )
    .fetch_one(&mut *tx)
    .await
    .context("read graph event snapshot")?;
    let safe_xid = safe.parse().context("read graph event watermark")?;
    let cursor_reader = if scoped {
        format!("{reader}/{}", actor.kind)
    } else {
        reader.clone()
    };
    let key = LessSafeKey::new(
        UnboundKey::new(&AES_256_GCM, &secret)
            .map_err(|_| anyhow::anyhow!("read graph event cursor key"))?,
    );
    let Some(after) = filter.after.as_deref() else {
        let start = Position {
            xid: safe_xid,
            id: 0,
            initial_snapshot: snapshot,
        };
        tx.commit().await.context("close graph event snapshot")?;
        return Ok(Json(
            json!({"cursor":encode(&key, &cursor_reader, &start, scoped)?, "items":[]}),
        ));
    };
    let mut position = decode(&key, &cursor_reader, after)?;
    let events: Vec<(String, i64, String, String)> = sqlx::query_as(&format!("{VISIBLE}{EVENTS}"))
        .bind(&reader)
        .bind(position.xid.to_string())
        .bind(position.id)
        .bind(&safe)
        .bind(&position.initial_snapshot)
        .bind(limit)
        .fetch_all(&mut *tx)
        .await
        .context("read visible graph events")?;
    tx.commit().await.context("close graph event snapshot")?;
    let mut items = Vec::with_capacity(events.len());
    for (xid, id, kind, node_id) in events {
        position.xid = xid.parse().context("read graph event transaction ID")?;
        position.id = id;
        let cursor = encode(&key, &cursor_reader, &position, scoped)?;
        items.push(json!({"cursor":cursor, "kind":kind, "nodeId":node_id}));
    }
    if items.len() < limit as usize {
        // A short page scanned the whole finalized prefix. This bound reveals no hidden event positions.
        position.xid = safe_xid;
        position.id = 0;
    }
    let cursor = encode(&key, &cursor_reader, &position, scoped)?;
    Ok(Json(json!({"cursor":cursor, "items":items})))
}

#[cfg(test)]
mod pg_tests {
    use sqlx::postgres::PgPoolOptions;

    use super::*;
    use crate::{migrations, tx};

    async fn poll(db: &PgPool, reader: &str, after: Option<&Value>, limit: i64) -> Value {
        get(
            State(db.clone()),
            Extension(Caller("hub-web".into())),
            Actor {
                id: format!("user:{reader}"),
                kind: "human".into(),
                meta: None,
            },
            Query(Filter {
                after: after.map(|value| value.as_str().unwrap().to_owned()),
                limit: Some(limit),
            }),
        )
        .await
        .unwrap()
        .0
    }

    #[tokio::test]
    #[ignore = "needs HUB_TEST_DB_URI: sh tools/test-graph-pg.sh"]
    async fn events_hold_transaction_order_and_check_both_edge_ends() {
        let uri = std::env::var("HUB_TEST_DB_URI").unwrap();
        let admin = PgPool::connect(&uri).await.unwrap();
        let name = format!("hub_graph_events_{}", std::process::id());
        sqlx::query(&format!("create database {name}"))
            .execute(&admin)
            .await
            .unwrap();
        let (base, _) = uri.rsplit_once('/').unwrap();
        let scoped_uri = format!("{base}/{name}");
        let owner = PgPool::connect(&scoped_uri).await.unwrap();
        migrations::baseline().run(&owner).await.unwrap();
        sqlx::query("select public.seed_instance('demo', 'Etc/UTC', 20, null, '{}')")
            .execute(&owner)
            .await
            .unwrap();
        owner.close().await;
        let db = PgPoolOptions::new()
            .after_connect(|conn, _| {
                Box::pin(async move {
                    sqlx::query("set role hub").execute(conn).await?;
                    Ok(())
                })
            })
            .connect(&scoped_uri)
            .await
            .unwrap();

        let mut slow = db.begin().await.unwrap();
        let late_id: String = sqlx::query_scalar(
            "insert into graph.node (kind, key) values ('project', 'slow') returning id::text",
        )
        .fetch_one(&mut *slow)
        .await
        .unwrap();
        sqlx::query("insert into graph.node (kind, key) values ('project', 'history')")
            .execute(&db)
            .await
            .unwrap();
        let start = poll(&db, "reader", None, 100).await;
        let outside = poll(&db, "outside", None, 100).await;
        assert_eq!(start["items"], json!([]));

        let fast_id: String = sqlx::query_scalar(
            "insert into graph.node (kind, key) values ('project', 'fast') returning id::text",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        let blocked = poll(&db, "reader", Some(&start["cursor"]), 100).await;
        assert_eq!(blocked["items"], json!([]));
        slow.commit().await.unwrap();
        let page = poll(&db, "reader", Some(&blocked["cursor"]), 1).await;
        assert_eq!(page["items"][0]["nodeId"], late_id);
        let next = poll(&db, "reader", Some(&page["cursor"]), 100).await;
        assert_eq!(next["items"].as_array().unwrap().len(), 1);
        assert_eq!(next["items"][0]["nodeId"], fast_id);

        let mut writer = tx::begin(&db, &Actor::seed("seed:graph-events"))
            .await
            .unwrap();
        sqlx::raw_sql(
            "insert into public.tickets (project, code, summary) values ('sample', 'edge-source', 'Task'); \
             with n as (insert into graph.node (kind, key) values ('meeting_series','private') returning id) \
             insert into graph.meeting_series (series, node_id, title, readers, properties) \
             select 'private', id, 'Private', array['reader'], '[]' from n; \
             with n as (insert into graph.node (kind, key) values ('meeting','private:first') returning id) \
             insert into graph.meeting_occurrence (series, occurrence, node_id, title, starts_at, properties) \
             select 'private', 'first', id, 'Private', now(), '[]' from n; \
             insert into graph.edge (src, src_kind, rel, dst, dst_kind) \
             select gt.node_id, 'ticket', 'discussed_in', mo.node_id, 'meeting' from graph.ticket gt \
             join public.tickets t on gt.ticket_seq = t.seq cross join graph.meeting_occurrence mo \
             where t.code = 'edge-source' and mo.series = 'private';",
        ).execute(&mut *writer).await.unwrap();
        writer.commit().await.unwrap();
        let allowed = poll(&db, "reader", Some(&next["cursor"]), 100).await;
        assert!(
            allowed["items"]
                .as_array()
                .unwrap()
                .iter()
                .any(|e| e["kind"] == "edge")
        );
        let denied = poll(&db, "outside", Some(&outside["cursor"]), 100).await;
        assert!(
            denied["items"]
                .as_array()
                .unwrap()
                .iter()
                .all(|e| e["kind"] == "node")
        );
        // The ticket also creates its project node. The series, meeting and edge stay hidden.
        assert_eq!(denied["items"].as_array().unwrap().len(), 4);

        sqlx::raw_sql(
            "select public.import_document_repositories('[{\"repo\":\"acme/widget\",\"project\":\"sample\",\"caller\":\"docs-widget\"}]'); \
             insert into public.documents (repo,path,role,title,body,sha256,created_at,synced_at) \
             values ('acme/widget','docs/spec.md','spec','Before','x','digest',now(),now());",
        )
        .execute(&db)
        .await
        .unwrap();
        let document_id: String = sqlx::query_scalar(
            "select node_id::text from graph.document where repo = 'acme/widget' and path = 'docs/spec.md'",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        let before_edit = poll(&db, "reader", None, 100).await;
        sqlx::query("update public.documents set title = 'After' where repo = 'acme/widget' and path = 'docs/spec.md'")
            .execute(&db)
            .await
            .unwrap();
        let edited = poll(&db, "reader", Some(&before_edit["cursor"]), 100).await;
        assert_eq!(edited["items"].as_array().unwrap().len(), 1);
        assert_eq!(edited["items"][0]["nodeId"], document_id);

        db.close().await;
        sqlx::query(&format!("drop database {name}"))
            .execute(&admin)
            .await
            .unwrap();
    }
}
