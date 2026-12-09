//! Meeting views used by property graph queries and event delivery.

// Match the existing series reader by its immutable sign-in ID.
pub(crate) const VISIBILITY_CASE: &str = "when 'meeting_series' then exists (
            select 1 from graph.meeting_series s where s.node_id = n.id and $1::text = any(s.readers)
        )
        when 'meeting' then exists (
            select 1 from graph.meeting_occurrence o join graph.meeting_series s using (account, series)
            where o.node_id = n.id and $1::text = any(s.readers)
        )";

pub(crate) const NODE_TITLES: &str = "s.title, o.title";
pub(crate) const NODE_PROPERTIES: &str = "o.properties, s.properties";
pub(crate) const NODE_FIELDS_CASE: &str = "when o.node_id is not null then jsonb_build_object(
            'series', o.series, 'occurrence', o.occurrence, 'starts_at', o.starts_at, 'ends_at', o.ends_at)
        when s.node_id is not null then jsonb_build_object('series', s.series)";
pub(crate) const NODE_JOINS: &str = "left join graph.meeting_series s on s.node_id = n.id
left join graph.meeting_occurrence o on o.node_id = n.id";

pub(crate) const EDGES: &str = "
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
