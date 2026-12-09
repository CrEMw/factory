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

use crate::{AppError, bad, callers::Caller, meetings, property_graph::visible_nodes, tx::Actor};

pub(crate) const PATH: &str = "/api/graph-events";
const CURSOR_PREFIX: &str = "v2.";

#[derive(Deserialize)]
pub(crate) struct Filter {
    after: Option<String>,
    limit: Option<i64>,
}

struct Position {
    delivered: i64,
    legacy: Option<LegacyPosition>,
}

struct LegacyPosition {
    xid: u64,
    id: i64,
    initial_snapshot: String,
}

fn invalid_cursor() -> AppError {
    bad("invalid graph event cursor")
}

impl LegacyPosition {
    fn decode(plain: &[u8]) -> Result<Self, AppError> {
        let (position, snapshot) = plain.split_at_checked(16).ok_or_else(invalid_cursor)?;
        Ok(Self {
            xid: u64::from_be_bytes(position[..8].try_into().map_err(|_| invalid_cursor())?),
            id: i64::from_be_bytes(position[8..].try_into().map_err(|_| invalid_cursor())?),
            initial_snapshot: std::str::from_utf8(snapshot)
                .map_err(|_| invalid_cursor())?
                .trim_end_matches('\0')
                .to_owned(),
        })
    }

    fn append_bytes(&self, bytes: &mut Vec<u8>) {
        bytes.extend(self.xid.to_be_bytes());
        bytes.extend(self.id.to_be_bytes());
        bytes.extend(self.initial_snapshot.as_bytes());
    }
}

fn decode(key: &LessSafeKey, reader: &str, cursor: &str) -> Result<Position, AppError> {
    let versioned = cursor.strip_prefix(CURSOR_PREFIX);
    let mut bytes = URL_SAFE_NO_PAD
        .decode(versioned.unwrap_or(cursor))
        .map_err(|_| invalid_cursor())?;
    let (nonce, data) = bytes
        .split_at_mut_checked(NONCE_LEN)
        .ok_or_else(invalid_cursor)?;
    let nonce = Nonce::try_assume_unique_for_key(nonce).map_err(|_| invalid_cursor())?;
    let aad = match versioned {
        Some(_) => format!("graph-events-v2\0{reader}"),
        None => reader.to_owned(),
    };
    let plain = key
        .open_in_place(nonce, Aad::from(aad.as_bytes()), data)
        .map_err(|_| invalid_cursor())?;

    if versioned.is_none() {
        return Ok(Position {
            delivered: 0,
            legacy: Some(LegacyPosition::decode(plain)?),
        });
    }
    let (delivered, legacy) = plain.split_at_checked(8).ok_or_else(invalid_cursor)?;
    Ok(Position {
        delivered: i64::from_be_bytes(delivered.try_into().map_err(|_| invalid_cursor())?),
        legacy: legacy
            .iter()
            .any(|byte| *byte != 0)
            .then(|| LegacyPosition::decode(legacy))
            .transpose()?,
    })
}

fn encode(
    key: &LessSafeKey,
    reader: &str,
    position: &Position,
    scoped: bool,
) -> anyhow::Result<String> {
    let mut data = position.delivered.to_be_bytes().to_vec();
    if let Some(legacy) = &position.legacy {
        legacy.append_bytes(&mut data);
    }
    // Keep scoped cursors fixed-size, including those resumed from an old snapshot.
    if scoped {
        anyhow::ensure!(data.len() <= 3080, "graph event snapshot is too large");
        data.resize(3080, 0);
    }
    let aad = format!("graph-events-v2\0{reader}");
    Ok(format!("{CURSOR_PREFIX}{}", seal(key, &aad, data)?))
}

fn seal(key: &LessSafeKey, aad: &str, mut data: Vec<u8>) -> anyhow::Result<String> {
    let mut nonce = [0; NONCE_LEN];
    rand::fill(&mut nonce).map_err(|_| anyhow::anyhow!("generate graph event cursor nonce"))?;
    key.seal_in_place_append_tag(
        Nonce::assume_unique_for_key(nonce),
        Aad::from(aad.as_bytes()),
        &mut data,
    )
    .map_err(|_| anyhow::anyhow!("seal graph event cursor"))?;
    let mut bytes = nonce.to_vec();
    bytes.extend(data);
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

// Old cursors keep their original history cutoff while using the new delivery order.
const EVENTS: &str = "
select e.delivery_position, e.kind, coalesce(canonical.public_id, src.public_id)
from graph.event e
join visible src on src.id = e.node_id
left join visible dst on dst.id = e.other_node_id
left join node_aliases a on a.source_id = src.id
left join visible canonical on canonical.id = a.canonical_id
where e.account = public.instance_account()
  and graph.visible(e.circle_labels)
  and (e.other_node_id is null or dst.id is not null)
  and e.delivery_position > $2 and e.delivery_position <= $3
  and ($4::text is null or ((e.xid, e.id) > ($4::text::xid8, $5)
       and not pg_visible_in_snapshot(e.xid, $6::text::pg_snapshot)))
order by e.delivery_position limit $7";

pub(crate) async fn get(
    State(db): State<PgPool>,
    Extension(caller): Extension<Caller>,
    actor: Actor,
    Query(filter): Query<Filter>,
) -> Result<Json<Value>, AppError> {
    let (_, limit) = meetings::bounds(None, filter.limit, 50, 100)?;
    let reader = meetings::graph_reader(&caller, &actor)?.ok_or(AppError::Client(
        StatusCode::FORBIDDEN,
        "a verified sign-in is required",
    ))?;
    let mut publish = db
        .begin_with("begin isolation level read committed")
        .await
        .context("begin graph event publication")?;
    let tail: i64 = sqlx::query_scalar("select graph.publish_events()")
        .fetch_one(&mut *publish)
        .await
        .context("publish committed graph events")?;
    publish.commit().await.context("commit graph events")?;

    let (mut tx, _) = meetings::read_scope(&db, &caller, &actor).await?;
    let (secret, scoped): (Vec<u8>, bool) =
        sqlx::query_as("select secret, graph.scoped() from graph.event_cursor_key")
            .fetch_one(&mut *tx)
            .await
            .context("read graph event cursor key")?;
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
            delivered: tail,
            legacy: None,
        };
        tx.commit().await.context("close graph event snapshot")?;
        return Ok(Json(
            json!({"cursor":encode(&key, &cursor_reader, &start, scoped)?, "items":[]}),
        ));
    };
    let mut position = decode(&key, &cursor_reader, after)?;
    if position.delivered > tail {
        return Err(invalid_cursor());
    }
    let legacy = position.legacy.as_ref();
    let events: Vec<(i64, String, String)> =
        sqlx::query_as(&format!("{}{EVENTS}", visible_nodes()))
            .bind(&reader)
            .bind(position.delivered)
            .bind(tail)
            .bind(legacy.map(|old| old.xid.to_string()))
            .bind(legacy.map(|old| old.id))
            .bind(legacy.map(|old| old.initial_snapshot.as_str()))
            .bind(limit)
            .fetch_all(&mut *tx)
            .await
            .context("read visible graph events")?;
    tx.commit().await.context("close graph event snapshot")?;
    let mut items = Vec::with_capacity(events.len());
    for (delivered, kind, node_id) in events {
        position.delivered = delivered;
        let cursor = encode(&key, &cursor_reader, &position, scoped)?;
        items.push(json!({"cursor":cursor, "kind":kind, "nodeId":node_id}));
    }
    if items.len() < limit as usize {
        // A short page scanned the published prefix, including positions hidden from this reader.
        position.delivered = tail;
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

    async fn assert_planning_events(db: &PgPool, owner: &PgPool) {
        let reader = Actor {
            id: "user:reader".into(),
            kind: "human".into(),
            meta: None,
        };
        let (seq, node_id, scoped_id): (i64, String, String) = sqlx::query_as(
            "select t.seq, n.id::text, n.scope_id::text from public.tickets t \
             join graph.ticket gt on gt.ticket_seq = t.seq \
             join graph.node n on (n.account, n.id) = (gt.account, gt.node_id) \
             where t.code = 'edge-source'",
        )
        .fetch_one(owner)
        .await
        .unwrap();
        let check_event = |page: &Value, id: &str| {
            let items = page["items"].as_array().unwrap();
            assert_eq!(items.len(), 1, "expected one ticket invalidation: {page}");
            assert_eq!(items[0]["kind"], "ticket");
            assert_eq!(items[0]["nodeId"], id);
        };
        let mut writer = tx::begin(db, &reader).await.unwrap();
        sqlx::query("insert into plan.ticket_estimate (ticket_seq, effort_sp) values ($1, 5)")
            .bind(seq)
            .execute(&mut *writer)
            .await
            .unwrap();
        writer.commit().await.unwrap();

        let before = poll(db, "reader", None, 100).await;
        let mut writer = tx::begin(db, &reader).await.unwrap();
        sqlx::query(
            "insert into plan.ticket_wsjf (ticket_seq, business_value, time_criticality, risk_opportunity) \
             values ($1, 5, 3, 2)",
        )
        .bind(seq)
        .execute(&mut *writer)
        .await
        .unwrap();
        let pending = poll(db, "reader", Some(&before["cursor"]), 100).await;
        assert_eq!(pending["items"], json!([]));
        writer.commit().await.unwrap();
        let changed = poll(db, "reader", Some(&pending["cursor"]), 100).await;
        check_event(&changed, &node_id);

        sqlx::raw_sql(
            "insert into graph.circle (id, home) values ('home', true); \
             insert into graph.circle_member (circle, principal) values ('home','user:reader');",
        )
        .execute(owner)
        .await
        .unwrap();
        let signed_in = poll(db, "reader", None, 100).await;
        let outsider = poll(db, "outside", None, 100).await;
        let mut writer = tx::begin(owner, &reader).await.unwrap();
        // The tickets foreign key alone would also accept this sequence under another account.
        sqlx::query(
            "insert into plan.ticket_estimate (account, ticket_seq, effort_sp) \
             values ('other', $1, 8), (public.instance_account(), $1, 2)",
        )
        .bind(seq)
        .execute(&mut *writer)
        .await
        .unwrap();
        writer.commit().await.unwrap();
        let changed = poll(db, "reader", Some(&signed_in["cursor"]), 100).await;
        check_event(&changed, &scoped_id);
        let denied = poll(db, "outside", Some(&outsider["cursor"]), 100).await;
        assert_eq!(denied["items"], json!([]));

        let mut writer = tx::begin(owner, &reader).await.unwrap();
        sqlx::query(
            "update plan.ticket_estimate set valid_to = now() \
             where account = public.instance_account() and ticket_seq = $1 and valid_to is null",
        )
        .bind(seq)
        .execute(&mut *writer)
        .await
        .unwrap();
        writer.commit().await.unwrap();
        check_event(
            &poll(db, "reader", Some(&changed["cursor"]), 100).await,
            &scoped_id,
        );
    }

    #[tokio::test]
    #[ignore = "needs HUB_TEST_DB_URI: sh tools/test-graph-pg.sh"]
    async fn events_deliver_committed_writes_and_check_both_edge_ends() {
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
        sqlx::query("create table graph.future_table_privilege_fixture (id integer)")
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

        for (relation, reads) in [
            ("graph.event", true),
            ("graph.event_cursor_key", true),
            ("graph.node_kind", true),
            ("graph.rel_shape", true),
            ("graph.property_definition", true),
            ("graph.node_write_policy", true),
            ("graph.circle", false),
            ("graph.circle_parent", false),
            ("graph.circle_member", false),
            ("graph.property_validation_epoch", false),
            ("graph.future_table_privilege_fixture", false),
        ] {
            let actual: (bool, bool) = sqlx::query_as(
                "select has_table_privilege(current_user, $1, 'SELECT'), \
                        has_table_privilege(current_user, $1, 'INSERT, UPDATE, DELETE')",
            )
            .bind(relation)
            .fetch_one(&db)
            .await
            .unwrap();
            assert_eq!(actual, (reads, false), "{relation}");
        }
        let sequence_access: bool = sqlx::query_scalar(
            "select has_sequence_privilege(current_user, 'graph.event_id_seq', 'SELECT, UPDATE, USAGE')",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        assert!(!sequence_access);

        let mut unrelated = admin.begin().await.unwrap();
        sqlx::query("select pg_current_xact_id()")
            .execute(&mut *unrelated)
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
        let (secret, snapshot, xmin): (Vec<u8>, String, String) = sqlx::query_as(
            "select secret, s::text, pg_snapshot_xmin(s)::text from graph.event_cursor_key \
             cross join (select pg_current_snapshot() as s) snapshot",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        let key = LessSafeKey::new(UnboundKey::new(&AES_256_GCM, &secret).unwrap());
        let mut legacy_bytes = Vec::new();
        LegacyPosition {
            xid: xmin.parse().unwrap(),
            id: 0,
            initial_snapshot: snapshot.clone(),
        }
        .append_bytes(&mut legacy_bytes);
        let legacy = json!(seal(&key, "reader", legacy_bytes).unwrap());
        let start = poll(&db, "reader", None, 100).await;
        let outside = poll(&db, "outside", None, 100).await;
        assert_eq!(start["items"], json!([]));

        let fast_id: String = sqlx::query_scalar(
            "insert into graph.node (kind, key) values ('project', 'fast') returning id::text",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        let (page, resumed) = tokio::join!(
            poll(&db, "reader", Some(&start["cursor"]), 1),
            poll(&db, "reader", Some(&legacy), 1)
        );
        assert_eq!(page["items"][0]["nodeId"], fast_id);
        assert_eq!(resumed["items"][0]["nodeId"], fast_id);
        assert!(
            resumed["cursor"]
                .as_str()
                .unwrap()
                .starts_with(CURSOR_PREFIX)
        );

        let mut rolled_back = db.begin().await.unwrap();
        sqlx::query("insert into graph.node (kind, key) values ('project', 'rolled-back')")
            .execute(&mut *rolled_back)
            .await
            .unwrap();
        rolled_back.rollback().await.unwrap();
        slow.commit().await.unwrap();
        let next = poll(&db, "reader", Some(&page["items"][0]["cursor"]), 100).await;
        assert_eq!(next["items"].as_array().unwrap().len(), 1);
        assert_eq!(next["items"][0]["nodeId"], late_id);
        let resumed = poll(&db, "reader", Some(&resumed["cursor"]), 100).await;
        assert_eq!(resumed["items"].as_array().unwrap().len(), 1);
        assert_eq!(resumed["items"][0]["nodeId"], late_id);
        unrelated.rollback().await.unwrap();

        // An older server delivered the slow write first. Its cursor must still find fast.
        let (xid, id): (String, i64) =
            sqlx::query_as("select xid::text, id from graph.event where node_id::text = $1")
                .bind(&late_id)
                .fetch_one(&db)
                .await
                .unwrap();
        let mut legacy_bytes = Vec::new();
        LegacyPosition {
            xid: xid.parse().unwrap(),
            id,
            initial_snapshot: snapshot,
        }
        .append_bytes(&mut legacy_bytes);
        let legacy = json!(seal(&key, "reader", legacy_bytes).unwrap());
        let resumed = poll(&db, "reader", Some(&legacy), 100).await;
        assert_eq!(resumed["items"].as_array().unwrap().len(), 1);
        assert_eq!(resumed["items"][0]["nodeId"], fast_id);

        let fixture = PgPool::connect(&scoped_uri).await.unwrap();
        let mut writer = tx::begin(&fixture, &Actor::seed("seed:graph-events"))
            .await
            .unwrap();
        sqlx::raw_sql(
            "insert into public.tickets (project, code, summary) values ('sample', 'edge-source', 'Task'); \
             with n as (insert into graph.node (kind, key) values ('meeting_series','private') returning id) \
             insert into graph.meeting_series (series, node_id, title, readers, properties) \
             select 'private', id, 'Private', array['reader','colleague'], '[]' from n; \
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
        fixture.close().await;

        let colleague = poll(&db, "colleague", None, 100).await;
        let mut reader = tx::begin(
            &db,
            &Actor {
                id: "user:reader".into(),
                kind: "human".into(),
                meta: None,
            },
        )
        .await
        .unwrap();
        let transcript_id: String = sqlx::query_scalar(
            "insert into graph.meeting_capture (series, occurrence, external_id, source, segments, private_owner)
             values ('private', 'first', 'personal', 'personal',
               '[{\"start_ms\":0,\"end_ms\":1,\"text\":\"personal\"}]', 'user:reader')
             returning node_id::text",
        )
        .fetch_one(&mut *reader)
        .await
        .unwrap();
        sqlx::query(
            "insert into graph.meeting_ticket (series, occurrence, ticket_seq, relation, capture_id, segment_index)
             select 'private', 'first', seq, 'discussed_in', 'personal', 0
             from public.tickets where code = 'edge-source'",
        )
        .execute(&mut *reader)
        .await
        .unwrap();
        reader.commit().await.unwrap();
        let personal = poll(&db, "reader", Some(&allowed["cursor"]), 100).await;
        let personal = personal["items"].as_array().unwrap();
        for kind in ["transcript", "edge"] {
            assert!(
                personal
                    .iter()
                    .any(|e| e["kind"] == kind && e["nodeId"] == transcript_id)
            );
        }
        let teammate = poll(&db, "colleague", Some(&colleague["cursor"]), 100).await;
        assert_eq!(teammate["items"], json!([]));
        let (mut teammate, _) = meetings::read_scope(
            &db,
            &Caller("hub-web".into()),
            &Actor {
                id: "user:colleague".into(),
                kind: "human".into(),
                meta: None,
            },
        )
        .await
        .unwrap();
        let private_event_count: i64 =
            sqlx::query_scalar("select count(*) from graph.event where node_id::text = $1")
                .bind(&transcript_id)
                .fetch_one(&mut *teammate)
                .await
                .unwrap();
        assert_eq!(private_event_count, 0);
        teammate.commit().await.unwrap();

        let before_teams = poll(&db, "colleague", None, 100).await;
        let mut worker = tx::begin(
            &db,
            &Actor {
                id: "hub-meetings".into(),
                kind: "service:hub-meetings".into(),
                meta: None,
            },
        )
        .await
        .unwrap();
        let teams_parts: Vec<i64> = sqlx::query_scalar(
            "insert into graph.meeting_capture (series, occurrence, external_id, source, segments)
             values ('private', 'first', 'part-a', 'teams', '[]'),
                    ('private', 'first', 'part-b', 'teams', '[]') returning node_id",
        )
        .fetch_all(&mut *worker)
        .await
        .unwrap();
        worker.commit().await.unwrap();
        let canonical = teams_parts.iter().min().unwrap().to_string();
        let teams_events = poll(&db, "colleague", Some(&before_teams["cursor"]), 100).await;
        let transcript_events: Vec<_> = teams_events["items"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|event| event["kind"] == "transcript")
            .map(|event| &event["nodeId"])
            .collect();
        assert_eq!(transcript_events, [&json!(canonical), &json!(canonical)]);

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

        let owner = PgPool::connect(&scoped_uri).await.unwrap();
        assert_planning_events(&db, &owner).await;
        owner.close().await;
        db.close().await;
        sqlx::query(&format!("drop database {name}"))
            .execute(&admin)
            .await
            .unwrap();
    }
}
