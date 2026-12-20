//! Commit-ordered invalidations. Only send the predicate and operation, never a private tuple.
//! Facts have their own journal. Tickets, links and other objects are in the journal of the graph.
use async_graphql::{
    Error, Value,
    dynamic::{
        Field, FieldFuture, FieldValue, InputValue, Object, Subscription, SubscriptionField,
        SubscriptionFieldFuture, TypeRef,
    },
};
use serde_json::{Value as Json, json};
use sqlx::PgPool;
use std::time::Duration;

use super::{Actor, SharedTx, Tx, Vocab, db_error};
use crate::{graph_events::DatalogCursor, tx};

pub(super) struct Feed {
    pub db: PgPool,
    pub actor: Actor,
    pub vocab: Vocab,
    pub start: (Vec<u8>, (i64, i64)),
}

pub(super) async fn position(tx: &mut Tx) -> sqlx::Result<(Vec<u8>, (i64, i64))> {
    let (secret, facts, objects) = sqlx::query_as(
        "select secret,coalesce((select max(id) from datalog.event),0),
            coalesce((select max(delivery_position) from graph.event),0) from graph.event_cursor_key",
    )
    .fetch_one(&mut **tx)
    .await?;
    Ok((secret, (facts, objects)))
}

pub(super) fn cursor_field() -> Field {
    Field::new("changeCursor", TypeRef::named_nn(TypeRef::STRING), |ctx| {
        FieldFuture::new(async move {
            let mut guard = ctx.data::<SharedTx>()?.lock().await;
            let (secret, last) = position(guard.as_mut().expect("active graph operation"))
                .await
                .map_err(db_error)?;
            let cursor = DatalogCursor::new(&secret, ctx.data::<Actor>()?)?.encode(last)?;
            Ok(Some(Value::String(cursor)))
        })
    })
}

pub(super) fn change_type() -> Object {
    ["predicate", "kind", "op", "cursor"]
        .into_iter()
        .fold(Object::new("Change"), |obj, name| {
            obj.field(Field::new(
                name,
                // A changed object belongs to many predicates and names none.
                if name == "predicate" {
                    TypeRef::named(TypeRef::STRING)
                } else {
                    TypeRef::named_nn(TypeRef::STRING)
                },
                move |ctx| {
                    FieldFuture::new(async move {
                        Ok(Some(Value::from_json(
                            ctx.parent_value.try_downcast_ref::<Json>()?[name].clone(),
                        )?))
                    })
                },
            ))
        })
}

async fn next_change(
    db: &PgPool,
    actor: &Actor,
    ids: Option<&[i64]>,
    objects: bool,
    last: (i64, i64),
) -> async_graphql::Result<((i64, i64), Json)> {
    loop {
        let denied = |_| Error::new("Subscription access unavailable");
        let mut tx = db.begin().await.map_err(db_error)?;
        tx::set_actor(&mut tx, actor).await.map_err(denied)?;
        tx::require_policy(&mut tx)
            .await
            .map_err(|_| Error::new("Subscription access unavailable"))?;
        let next: Option<(i64, String, String, String)> = sqlx::query_as(
            "select e.id,p.name,e.kind,e.op from datalog.event e
             join datalog.predicate p on p.id=e.predicate
             where e.id > $1 and ($2::bigint[] is null or e.predicate=any($2))
             order by e.id limit 1",
        )
        .bind(last.0)
        .bind(ids)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db_error)?;
        let tail: i64 = if next.is_none() && objects {
            sqlx::query_scalar(
                "select coalesce(max(delivery_position),0) from graph.event where delivery_position > $1",
            )
            .bind(last.1)
            .fetch_one(&mut *tx)
            .await
            .map_err(db_error)?
        } else {
            0
        };
        if next.is_none() && objects && tail == 0 {
            // Number the new changes last: the lock is held until the commit.
            // A reader without a circle has none of them.
            sqlx::query("select graph.publish_event_delivery_positions() where cardinality(graph.visible_circles()) > 0")
                .execute(&mut *tx)
                .await
                .map_err(db_error)?;
        }
        tx.commit().await.map_err(db_error)?;
        if let Some((id, predicate, kind, op)) = next {
            let change = json!({"predicate": predicate, "kind": kind, "op": op});
            return Ok(((id, last.1), change));
        }
        // One read brings every object up to date, so one change stands for all of them.
        if tail > last.1 {
            let change = json!({"predicate": null, "kind": "object", "op": "change"});
            return Ok(((last.0, tail), change));
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

pub(super) fn subscription() -> Subscription {
    let changes = SubscriptionField::new("changes", TypeRef::named_nn("Change"), |ctx| {
        SubscriptionFieldFuture::new(async move {
            let feed = ctx.data::<Feed>()?;
            let cursor = DatalogCursor::new(&feed.start.0, &feed.actor)?;
            let last = match ctx.args.get("after").filter(|a| !a.is_null()) {
                Some(a) => cursor
                    .decode(a.string()?)
                    .map_err(|_| Error::new("Invalid change cursor"))?,
                None => feed.start.1,
            };
            let ids = match ctx.args.get("predicate").filter(|a| !a.is_null()) {
                Some(p) => {
                    let ids = feed.vocab.needs(p.string()?);
                    if ids.is_empty() {
                        return Err(Error::new("Unknown predicate"));
                    }
                    Some(ids)
                }
                None => None,
            };
            let objects = feed
                .vocab
                .0
                .iter()
                .any(|p| p.view && ids.as_ref().is_none_or(|ids| ids.contains(&p.id)));
            let state = (feed.db.clone(), feed.actor.clone(), cursor, ids, last);
            Ok(futures_util::stream::try_unfold(
                state,
                move |(db, actor, cursor, ids, last)| async move {
                    let (last, mut change) =
                        next_change(&db, &actor, ids.as_deref(), objects, last).await?;
                    change["cursor"] = cursor.encode(last)?.into();
                    Ok(Some((
                        FieldValue::owned_any(change),
                        (db, actor, cursor, ids, last),
                    )))
                },
            ))
        })
    })
    .argument(InputValue::new(
        "predicate",
        TypeRef::named(TypeRef::STRING),
    ))
    .argument(InputValue::new("after", TypeRef::named(TypeRef::STRING)));
    Subscription::new("Subscription").field(changes)
}
