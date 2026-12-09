//! Transcript views used by property graph queries and event delivery.

pub(crate) const VISIBILITY_CASE: &str = "when 'transcript' then exists (
    select 1 from graph.meeting_capture c join graph.meeting_series s using (account, series)
    where c.node_id = n.id and $1::text = any(s.readers)
)";

// Every grouped part keeps its graph ID. The lowest visible ID represents the capture group.
pub(crate) fn aliases() -> String {
    format!(
        "
, node_aliases as materialized (
    select id as source_id,
        min(id) over (partition by account, series, occurrence, grouping_key) as canonical_id
    from (
        select v.id, c.account, c.series, c.occurrence, ({grouping_key}) as grouping_key
        from visible v join graph.meeting_capture c on (c.account, c.node_id) = (v.account, v.id)
    ) captures
    where grouping_key is not null
)",
        grouping_key = super::group_key(),
    )
}

pub(crate) const NODE_JOIN: &str = "
left join lateral (
    select c.node_id, c.source as name, c.properties, jsonb_build_object('source', c.source,
        'series', c.series, 'occurrence', c.occurrence, 'capture_id', c.external_id)
        || coalesce(parts.properties, '{}'::jsonb) as fields
    from graph.meeting_capture c
    left join lateral (
        select jsonb_build_object('capture_ids', jsonb_agg(p.external_id order by a.source_id),
            'segment_count', sum(jsonb_array_length(p.segments))) as properties
        from node_aliases a join graph.meeting_capture p on (p.account, p.node_id) = (c.account, a.source_id)
        where a.canonical_id = c.node_id having count(*) > 0
    ) parts on true
    where (c.account, c.node_id) = (n.account, n.id)
) transcript on true";

pub(crate) const EDGES: &str = "
    union all
    select jsonb_build_array('has_transcript', src.link_id, dst.link_id)::text,
        'has_transcript', 'has_transcript', src.public_id, dst.public_id, 'meeting', 'transcript', '{}'::jsonb
    from graph.meeting_capture tr join graph.meeting_occurrence o using (account, series, occurrence)
    join visible src on src.id = o.node_id join projected dst on dst.id = tr.node_id
    where $2::text is null or $2 = 'has_transcript'";
