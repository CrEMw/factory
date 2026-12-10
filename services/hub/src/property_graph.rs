//! Account-scoped property graph.

use anyhow::Context;
use axum::{
    Extension, Json,
    extract::{Query, State},
};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::PgPool;
use tracing::Instrument;

use crate::{
    AppError, bad,
    callers::Caller,
    graph, meeting_knowledge,
    meetings::{self, graph as meeting_graph},
    plan, telemetry,
    tracker::sprints,
    transcripts::graph as transcript_graph,
    tx::Actor,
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
    reference: Option<String>,
    node: Option<String>,
    limit: Option<i64>,
    offset: Option<i64>,
}

// Keep the same scope on both ends of each edge.
pub(crate) fn visible_nodes() -> String {
    format!(
        "with visible as materialized (
    select n.*, case when graph.scoped() then n.scope_id::text else n.id::text end as public_id,
        case when graph.scoped() then to_jsonb(n.scope_id) else to_jsonb(n.id) end as link_id
    from graph.node n join graph.node_kind k using (account,kind)
    where n.account = public.instance_account() and n.retired_at is null
      and graph.visible(n.circle_labels) and graph.visible(k.circle_labels) and case n.kind
        {meeting_visibility}
        {transcript_visibility}
        when 'plan_resource' then not graph.scoped()
        else true end
){aliases}",
        meeting_visibility = meeting_graph::VISIBILITY_CASE,
        transcript_visibility = transcript_graph::VISIBILITY_CASE,
        aliases = transcript_graph::aliases(),
    )
}

const PROJECTED: &str = "
, projected as (
    select v.* from visible v left join node_aliases a on a.source_id = v.id
    where a.canonical_id is null or a.canonical_id = v.id
), node_filter as (
    select coalesce((
        select coalesce(canonical.public_id, source.public_id)
        from visible source left join node_aliases a on a.source_id = source.id
        left join visible canonical on canonical.id = a.canonical_id
        where source.public_id = $5 or source.id::text = $5
    ), $5::text) as id
)";

fn nodes() -> String {
    let (schedule_fields, flow_fields) = if crate::migrations::uses_baseline() {
        ("|| case when exists (
             select from graph.property_definition d
             where (d.account,d.node_kind,d.key) = (gt.account,'ticket','readiness')
               and d.descriptor->>'storage' = 'native'
         ) then jsonb_build_object('readiness', plan.schedule_readiness(gt.account,gt.ticket_seq))
           else '{}'::jsonb end
         || case when not graph.scoped() then jsonb_build_object('flow_stages', plan.ticket_flow(gt.account,gt.ticket_seq))
            || coalesce((select jsonb_build_object('plan_anchor',p.anchor,'plan_finish',c.result->'end')
                from plan.scope s join plan.project_schedule p on p.account=s.account and p.project=t.project
                left join plan.current c on (c.account,c.root_seq)=(s.account,s.root_seq)
                where (s.account,s.root_seq)=(gt.account,gt.ticket_seq) and s.valid_to is null), '{}'::jsonb)
            else '{}'::jsonb end",
         "when n.kind='project' and not graph.scoped() then jsonb_build_object('flow_streams', plan.project_flow(n.account,n.key))")
    } else {
        ("", "")
    };
    format!(
        "
, filtered as (
    select n.* from projected n cross join node_filter f
    where ($2::text is null or n.kind = $2) and (f.id is null or n.public_id = f.id)
      and ($6::text is null or case when n.kind='ticket' then
        graph.node_label(n.id) = lower($6) or exists (
            select from graph.ticket gt join public.tickets t on t.seq=gt.ticket_seq
            where (gt.account,gt.node_id)=(n.account,n.id) and t.legacy_id=upper($6)
        )
      else n.key = $6 end)
)
, page as (select * from filtered order by case when graph.scoped() then public_id end, id limit $3 offset $4)
select (select count(*) from filtered), coalesce(jsonb_agg(jsonb_build_object(
    'id', n.public_id, 'label', n.kind,
    'name', coalesce(n.name, t.summary, {meeting_titles}, d.title, c.title, p.name, transcript.name, n.key),
    'properties', graph.project_properties(n.kind, null, null, n.circle_labels,
    coalesce((select jsonb_object_agg(value->>'key', value->'value')
        from jsonb_array_elements(coalesce({meeting_properties}, transcript.properties, '[]'::jsonb))), '{{}}'::jsonb)
    || n.properties || ({evidence_properties}) || (case
        when t.seq is not null then jsonb_build_object('code', t.code, 'summary', t.summary, 'legacy_id', t.legacy_id,
            'project', t.project, 'status', t.status, 'priority', t.priority, 'tags', t.tags)
            || coalesce(planning.fields, '{{}}'::jsonb)
            {schedule_fields}
        {meeting_fields_case}
        when transcript.node_id is not null then transcript.fields
        {flow_fields}
        when d.path is not null then jsonb_build_object('repo', d.repo, 'path', d.path, 'role', d.role)
        else '{{}}'::jsonb end))
) order by case when graph.scoped() then n.public_id end, n.id), '[]'::jsonb)
from page n
left join graph.ticket gt on (gt.account, gt.node_id) = (n.account, n.id)
left join public.tickets t on t.seq = gt.ticket_seq
{meeting_joins}
left join graph.component c on c.node_id = n.id
left join graph.person p on p.node_id = n.id
left join graph.document gd on gd.node_id = n.id
left join public.documents d on (d.repo, d.path) = (gd.repo, gd.path)",
        meeting_titles = meeting_graph::NODE_TITLES,
        meeting_properties = meeting_graph::NODE_PROPERTIES,
        evidence_properties = meeting_knowledge::GRAPH_EVIDENCE_PROPERTIES,
        meeting_fields_case = meeting_graph::NODE_FIELDS_CASE,
        meeting_joins = meeting_graph::NODE_JOINS,
    )
}

fn edges() -> String {
    format!(
        "
, links as (
    select case when graph.scoped() then e.scope_id::text else e.id::text end as id,
        e.rel as label, coalesce(e.name, e.rel) as name, src.public_id as src, dst.public_id as dst,
        e.src_kind as from_label, e.dst_kind as to_label,
        {properties} as properties
    from graph.edge e join visible src on src.id = e.src join visible dst on dst.id = e.dst
    join graph.rel_shape shape on (shape.account,shape.rel,shape.src_kind,shape.dst_kind) =
        (e.account,e.rel,e.src_kind,e.dst_kind)
    where (e.valid_to is null or e.rel = 'in_sprint' and e.src_kind = 'ticket' and e.dst_kind = 'jira_sprint')
      and graph.visible(e.circle_labels) and graph.visible(shape.circle_labels)
      and ($2::text is null or e.rel = $2)",
        properties = graph::EDGE_PROPERTIES,
    )
}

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
    if let Some(reference) = &filter.reference
        && (!matches!(filter.kind, Kind::Node)
            || filter.label.is_none()
            || filter.id.is_some()
            || reference.trim().is_empty()
            || reference.len() > 1024
            || reference.chars().any(char::is_control))
    {
        return Err(bad(
            "reference lookup requires one node label and reference",
        ));
    }
    let (offset, limit) = meetings::bounds(filter.offset, filter.limit, 50, 100)?;
    let (mut tx, reader) = meetings::read_graph_scope(&db, &caller, &actor).await?;
    let mut query = visible_nodes();
    query.push_str(PROJECTED);
    let (kind, node_filter) = match filter.kind {
        Kind::Node if filter.node.is_none() => {
            query.push_str(&nodes());
            query.push_str(transcript_graph::NODE_JOIN);
            query.push_str(&plan::ticket_graph_join());
            ("node", filter.id)
        }
        Kind::Edge if filter.id.is_none() => {
            query.push_str(&edges());
            query.push_str(meeting_graph::EDGES);
            query.push_str(transcript_graph::EDGES);
            if filter.label.as_deref().is_none_or(sprints::edge_label)
                && sqlx::query_scalar("select not graph.scoped() and to_regclass('sync.jira_board_sprint') is not null")
                    .fetch_one(&mut *tx)
                    .await
                    .context("check Jira sprint graph availability")?
            {
                query.push_str(sprints::EDGES);
            }
            query.push_str(EDGE_PAGE);
            ("edge", filter.node)
        }
        _ => return Err(bad("id filters nodes and node filters edges by endpoint")),
    };
    if node_filter.as_deref().is_some_and(|id| !valid_id(id)) {
        return Err(bad("invalid node id"));
    }
    let mut statement = sqlx::query_as(&query)
        .bind(reader)
        .bind(filter.label)
        .bind(limit)
        .bind(offset)
        .bind(node_filter);
    if matches!(filter.kind, Kind::Node) {
        statement = statement.bind(filter.reference);
    }
    let (total, items): (i64, Value) = statement
        .fetch_one(&mut *tx)
        .instrument(telemetry::db_span("select property graph"))
        .await
        .context("select property graph")?;
    tx.commit().await.context("close property graph snapshot")?;
    Ok(Json(json!({"kind":kind,"items":items,"total":total})))
}
