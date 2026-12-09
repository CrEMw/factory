//! Account-scoped property graph. Imported meeting evidence keeps the reader scope of its series.

use anyhow::Context;
use axum::{
    Extension, Json,
    extract::{Query, State},
    http::StatusCode,
};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::PgPool;
use tracing::Instrument;

use crate::{
    AppError, bad, callers::Caller, graph, meetings, plan, telemetry,
    transcripts::graph as transcript_graph, tx::Actor,
};

pub(crate) const PATH: &str = "/api/property-graph";

#[derive(Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Kind {
    #[default]
    Node,
    Edge,
}

#[derive(Deserialize)]
pub(crate) struct Filter {
    #[serde(default)]
    kind: Kind,
    label: Option<String>,
    id: Option<String>,
    node: Option<String>,
    limit: Option<i64>,
    offset: Option<i64>,
}

// Match the existing series reader by its immutable sign-in ID. Keep the same scope on both ends of each edge.
pub(crate) fn visible_nodes() -> String {
    format!(
        "with visible as materialized (
    select n.*, case when graph.scoped() then n.scope_id::text else n.id::text end as public_id,
        case when graph.scoped() then to_jsonb(n.scope_id) else to_jsonb(n.id) end as link_id
    from graph.node n join graph.node_kind k using (account,kind)
    where n.account = public.instance_account() and n.retired_at is null
      and graph.visible(n.circle_labels) and graph.visible(k.circle_labels) and case n.kind
        when 'meeting_series' then exists (
            select 1 from graph.meeting_series s where s.node_id = n.id and $1::text = any(s.readers)
        )
        when 'meeting' then exists (
            select 1 from graph.meeting_occurrence o join graph.meeting_series s using (account, series)
            where o.node_id = n.id and $1::text = any(s.readers)
        )
        {visibility}
        else true end
){aliases}",
        visibility = transcript_graph::VISIBILITY_CASE,
        aliases = transcript_graph::aliases(),
    )
}

const PROJECTED: &str = "
, projected as (
    select v.* from visible v left join node_aliases a on a.source_id = v.id
    where a.canonical_id is null or a.canonical_id = v.id
), node_filter as (
    select coalesce((
        select canonical.public_id from visible source join node_aliases a on a.source_id = source.id
        join visible canonical on canonical.id = a.canonical_id where source.public_id = $5
    ), $5::text) as id
)";

const NODES: &str = "
, filtered as (
    select n.* from projected n cross join node_filter f
    where ($2::text is null or n.kind = $2) and (f.id is null or n.public_id = f.id)
)
, page as (select * from filtered order by case when graph.scoped() then public_id end, id limit $3 offset $4)
select (select count(*) from filtered), coalesce(jsonb_agg(jsonb_build_object(
    'id', n.public_id, 'label', n.kind,
    'name', coalesce(n.name, t.summary, s.title, o.title, d.title, c.title, p.name, transcript.name, n.key),
    'properties', graph.project_properties(n.kind, null, null, n.circle_labels,
    coalesce((select jsonb_object_agg(value->>'key', value->'value')
        from jsonb_array_elements(coalesce(o.properties, s.properties, transcript.properties, '[]'::jsonb))), '{}'::jsonb)
    || n.properties || (case when n.meeting_parent_id is not null and n.properties ? 'source_cue_sha256' then
        jsonb_build_object('source_evidence_current',
            graph.meeting_knowledge_evidence_current(n.account,n.meeting_parent_id,n.properties))
        else '{}'::jsonb end) || (case
        when t.seq is not null then jsonb_build_object('code', t.code, 'summary', t.summary, 'legacy_id', t.legacy_id,
            'project', t.project, 'status', t.status, 'priority', t.priority, 'tags', t.tags)
            || coalesce(planning.fields, '{}'::jsonb)
        when o.node_id is not null then jsonb_build_object(
            'series', o.series, 'occurrence', o.occurrence, 'starts_at', o.starts_at, 'ends_at', o.ends_at)
        when s.node_id is not null then jsonb_build_object('series', s.series)
        when transcript.node_id is not null then transcript.fields
        when d.path is not null then jsonb_build_object('repo', d.repo, 'path', d.path, 'role', d.role)
        else '{}'::jsonb end))
) order by case when graph.scoped() then n.public_id end, n.id), '[]'::jsonb)
from page n
left join graph.ticket gt on (gt.account, gt.node_id) = (n.account, n.id)
left join public.tickets t on t.seq = gt.ticket_seq
left join graph.meeting_series s on s.node_id = n.id
left join graph.meeting_occurrence o on o.node_id = n.id
left join graph.component c on c.node_id = n.id
left join graph.person p on p.node_id = n.id
left join graph.document gd on gd.node_id = n.id
left join public.documents d on (d.repo, d.path) = (gd.repo, gd.path)";

const EDGES: &str = "
, links as (
    select case when graph.scoped() then e.scope_id::text else e.id::text end as id,
        e.rel as label, coalesce(e.name, e.rel) as name, src.public_id as src, dst.public_id as dst,
        e.src_kind as from_label, e.dst_kind as to_label,
        graph.project_properties(e.rel, e.src_kind, e.dst_kind, e.circle_labels,
            e.properties || jsonb_build_object('state', e.state)) as properties
    from graph.edge e join visible src on src.id = e.src join visible dst on dst.id = e.dst
    join graph.rel_shape shape on (shape.account,shape.rel,shape.src_kind,shape.dst_kind) =
        (e.account,e.rel,e.src_kind,e.dst_kind)
    where e.valid_to is null and graph.visible(e.circle_labels) and graph.visible(shape.circle_labels)
      and ($2::text is null or e.rel = $2)
    union all
    select jsonb_build_array('meeting', src.link_id, dst.link_id, l.relation, l.capture_id, l.segment_index)::text,
        l.relation, coalesce(l.name, l.relation), src.public_id, dst.public_id, l.src_kind, l.dst_kind,
        graph.project_properties(l.relation, l.src_kind, l.dst_kind, null,
            l.properties || jsonb_build_object('capture_id', l.capture_id, 'segment_index', l.segment_index))
    from graph.meeting_ticket l join graph.meeting_occurrence o using (account, series, occurrence)
    join graph.ticket t using (account, ticket_seq)
    join visible src on src.id = t.node_id join visible dst on dst.id = o.node_id
    where $2::text is null or l.relation = $2
    union all
    select jsonb_build_array('contains', src.link_id, dst.link_id)::text,
        'contains', 'contains', src.public_id, dst.public_id, 'meeting_series', 'meeting', '{}'::jsonb
    from graph.meeting_occurrence o join graph.meeting_series s using (account, series)
    join visible src on src.id = s.node_id join visible dst on dst.id = o.node_id
    where $2::text is null or $2 = 'contains'";

const EDGE_PAGE: &str = "
), filtered as (
    select links.* from links cross join node_filter f where f.id is null or src = f.id or dst = f.id
)
, page as (select * from filtered order by id limit $3 offset $4)
select (select count(*) from filtered), coalesce(jsonb_agg(jsonb_build_object(
    'id', id, 'name', name, 'label', label, 'from', src::text, 'to', dst::text,
    'from_label', from_label, 'to_label', to_label, 'properties', properties
) order by id), '[]'::jsonb) from page";

pub(crate) fn valid_id(id: &str) -> bool {
    id.parse::<i64>()
        .is_ok_and(|value| value > 0 && value.to_string() == id)
        || (id.len() == 36
            && id.bytes().enumerate().all(|(index, byte)| {
                if matches!(index, 8 | 13 | 18 | 23) {
                    byte == b'-'
                } else {
                    byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase()
                }
            }))
}

pub(crate) async fn get(
    State(db): State<PgPool>,
    Extension(caller): Extension<Caller>,
    actor: Actor,
    Query(filter): Query<Filter>,
) -> Result<Json<Value>, AppError> {
    if filter
        .label
        .as_deref()
        .is_some_and(|label| !graph::valid_word(label))
    {
        return Err(bad("invalid graph label"));
    }
    let (offset, limit) = meetings::bounds(filter.offset, filter.limit, 50, 100)?;
    let (mut tx, reader) = meetings::read_scope(&db, &caller, &actor).await?;
    let reader = reader.ok_or(AppError::Client(
        StatusCode::FORBIDDEN,
        "a verified sign-in is required",
    ))?;
    let mut query = visible_nodes();
    query.push_str(PROJECTED);
    let (kind, node_filter) = match filter.kind {
        Kind::Node if filter.node.is_none() => {
            query.push_str(NODES);
            query.push_str(transcript_graph::NODE_JOIN);
            query.push_str(&plan::ticket_graph_join());
            ("node", filter.id)
        }
        Kind::Edge if filter.id.is_none() => {
            query.push_str(EDGES);
            query.push_str(transcript_graph::EDGES);
            query.push_str(EDGE_PAGE);
            ("edge", filter.node)
        }
        _ => return Err(bad("id filters nodes and node filters edges by endpoint")),
    };
    if node_filter.as_deref().is_some_and(|id| !valid_id(id)) {
        return Err(bad("invalid node id"));
    }
    let (total, items): (i64, Value) = sqlx::query_as(&query)
        .bind(reader)
        .bind(filter.label)
        .bind(limit)
        .bind(offset)
        .bind(node_filter)
        .fetch_one(&mut *tx)
        .instrument(telemetry::db_span("select property graph"))
        .await
        .context("select property graph")?;
    tx.commit().await.context("close property graph snapshot")?;
    Ok(Json(json!({"kind":kind,"items":items,"total":total})))
}
