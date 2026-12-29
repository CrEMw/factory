//! Ranked word search over the tickets and documents that the caller's Datalog reads see.

use async_graphql::{
    Error, Value,
    dynamic::{Field, FieldFuture, FieldValue, InputValue, Object, TypeRef},
};
use serde_json::Value as Json;

use super::{DEFAULT_LIMIT, MAX_LIMIT, SharedTx, db_error};
use crate::telemetry;
use tracing::Instrument;

/// A tsvector holds under 1 MiB, and one larger text would fail every search. Hyphenated words of
/// four-byte letters take about 8 bytes per character (compound plus parts), so 10 leaves a margin.
// shortcut: title and body share this many characters and the rest is not found; split long texts
// when that matters.
const TEXT_CHARS: i32 = 1_048_575 / 10;

// Visibility comes only from datalog.object. The joins add text to the objects it returns.
// The 'russian' configuration stems Latin words with the English stemmer.
const SQL: &str = "
with o as materialized (table datalog.object),
item as (
    select o.ref, o.kind, t.code, t.summary as title, t.body from o
    join graph.ticket g on g.node_id = o.id join public.tickets t on t.seq = g.ticket_seq
    where o.kind = 'ticket'
    union all
    select o.ref, o.kind, null, d.title, d.body from o
    join graph.document g on g.node_id = o.id join public.documents d on (d.repo, d.path) = (g.repo, g.path)
    where o.kind = 'document' and d.retired_at is null
),
hit as (
    select ref, kind, code, title, ts_rank(words, query) as rank
    from item
    cross join websearch_to_tsquery('russian', $1) query
    -- offset 0 keeps the planner from computing the vector twice per row.
    cross join lateral (select setweight(to_tsvector('russian', left(title, $4)), 'A')
        || setweight(to_tsvector('russian', left(body, greatest($4 - length(title), 0))), 'D') as words
        offset 0) w
    where ($2::text[] is null or kind = any($2)) and words @@ query
    order by rank desc, ref
    limit $3
)
select jsonb_build_object('id', ref, 'kind', kind, 'code', code, 'title', title, 'rank', rank)
from hit order by rank desc, ref";

pub(super) fn hit_type() -> Object {
    let mut object = Object::new("SearchHit");
    for (key, ty) in [
        ("id", TypeRef::named_nn(TypeRef::STRING)),
        ("kind", TypeRef::named_nn(TypeRef::STRING)),
        ("code", TypeRef::named(TypeRef::STRING)),
        ("title", TypeRef::named_nn(TypeRef::STRING)),
        ("rank", TypeRef::named_nn(TypeRef::FLOAT)),
    ] {
        object = object.field(Field::new(key, ty, move |ctx| {
            FieldFuture::new(async move {
                let hit = ctx.parent_value.try_downcast_ref::<Json>()?;
                Ok(Some(Value::from_json(hit[key].clone())?))
            })
        }));
    }
    object
}

pub(super) fn field() -> Field {
    Field::new("search", TypeRef::named_nn_list_nn("SearchHit"), |ctx| {
        FieldFuture::new(async move {
            let text = ctx.args.try_get("text")?.string()?.to_owned();
            let kinds = ctx
                .args
                .get("kinds")
                .filter(|v| !v.is_null())
                .map(|v| {
                    v.list()?
                        .iter()
                        .map(|kind| kind.string().map(str::to_owned))
                        .collect::<async_graphql::Result<Vec<_>>>()
                })
                .transpose()?;
            let limit = ctx.args.try_get("limit")?.i64()?;
            if !(1..=MAX_LIMIT).contains(&limit) {
                return Err(Error::new(format!(
                    "limit must be between 1 and {MAX_LIMIT}"
                )));
            }
            let mut guard = ctx.data::<SharedTx>()?.lock().await;
            let tx = guard.as_mut().expect("active graph operation");
            // As for a Datalog query: the planner cannot estimate row security.
            sqlx::query("set local enable_nestloop=off")
                .execute(&mut **tx)
                .await
                .map_err(db_error)?;
            let hits = sqlx::query_scalar::<_, sqlx::types::Json<Json>>(SQL)
                .bind(text)
                .bind(kinds)
                .bind(limit)
                .bind(TEXT_CHARS)
                .fetch_all(&mut **tx)
                .instrument(telemetry::db_span("search objects"))
                .await
                .map_err(db_error)?;
            sqlx::query("set local enable_nestloop=on")
                .execute(&mut **tx)
                .await
                .map_err(db_error)?;
            Ok(Some(FieldValue::list(
                hits.into_iter().map(|hit| FieldValue::owned_any(hit.0)),
            )))
        })
    })
    .description(
        "Words in ticket and document titles and bodies, best match first. Web search syntax.",
    )
    .argument(InputValue::new("text", TypeRef::named_nn(TypeRef::STRING)))
    .argument(InputValue::new(
        "kinds",
        TypeRef::named_nn_list(TypeRef::STRING),
    ))
    .argument(
        InputValue::new("limit", TypeRef::named_nn(TypeRef::INT)).default_value(DEFAULT_LIMIT),
    )
}
