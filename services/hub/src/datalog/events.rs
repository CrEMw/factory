//! Commit-ordered invalidations. Only send the predicate and operation, never a private tuple.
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
    pub start: (Vec<u8>, i64),
}

pub(super) async fn position(tx: &mut Tx) -> sqlx::Result<(Vec<u8>, i64)> {
    sqlx::query_as(
        "select secret,coalesce((select max(id) from datalog.event),0) from graph.event_cursor_key",
    )
    .fetch_one(&mut **tx)
    .await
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
                TypeRef::named_nn(TypeRef::STRING),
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
    last: i64,
) -> async_graphql::Result<(i64, String, String, String)> {
    loop {
        let mut tx = tx::begin_graph_snapshot(db, actor)
            .await
            .map_err(|_| Error::new("Subscription access unavailable"))?;
        let next = sqlx::query_as(
            "select e.id,p.name,e.kind,e.op from datalog.event e
             join datalog.predicate p on p.id=e.predicate
             where e.id > $1 and ($2::bigint[] is null or e.predicate=any($2))
             order by e.id limit 1",
        )
        .bind(last)
        .bind(ids)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db_error)?;
        tx.commit().await.map_err(db_error)?;
        if let Some(change) = next {
            return Ok(change);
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
                Some(a) => cursor.decode(a.string()?).map_err(|_| Error::new("Invalid change cursor"))?,
                None => feed.start.1,
            };
            let ids = match ctx.args.get("predicate").filter(|a| !a.is_null()) {
                Some(p) => {
                    let ids = feed.vocab.needs(p.string()?);
                    if ids.is_empty() { return Err(Error::new("Unknown predicate")); }
                    Some(ids)
                }
                None => None,
            };
            let state = (feed.db.clone(), feed.actor.clone(), cursor, ids, last);
            Ok(futures_util::stream::try_unfold(state, |(db, actor, cursor, ids, last)| async move {
                let (id, predicate, kind, op) = next_change(&db, &actor, ids.as_deref(), last).await?;
                let change = json!({"predicate": predicate, "kind": kind, "op": op, "cursor": cursor.encode(id)?});
                Ok(Some((FieldValue::owned_any(change), (db, actor, cursor, ids, id))))
            }))
        })
    })
    .argument(InputValue::new("predicate", TypeRef::named(TypeRef::STRING)))
    .argument(InputValue::new("after", TypeRef::named(TypeRef::STRING)));
    Subscription::new("Subscription").field(changes)
}
