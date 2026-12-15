-- Read through the source RLS. A capture's UUID and a zero-based index resolve
-- its original evidence, text and vectors without copying those payloads.
with captures as materialized (
    select datalog.public_id(m.scope_id) as meeting, datalog.public_id(t.scope_id) as part,
           c.series, c.occurrence, c.external_id, c.source, c.segments,
           graph.canonical_edge_labels(s.circle_labels || m.circle_labels || t.circle_labels || t.writer_circle) as labels,
           t.writer_circle, c.private_owner, 'legacy:capture:' || t.scope_id as source_key
    from graph.meeting_capture c
    join graph.meeting_occurrence o using (account,series,occurrence)
    join graph.meeting_series r using (account,series)
    join graph.node s on (s.account,s.id)=(r.account,r.node_id)
    join graph.node m on (m.account,m.id)=(o.account,o.node_id)
    join graph.node t on (t.account,t.id)=(c.account,c.node_id)
    where c.account=public.instance_account()
      and s.retired_at is null and m.retired_at is null and t.retired_at is null
      and s.circle_labels is not null and m.circle_labels is not null
      and t.circle_labels is not null and t.writer_circle is not null
)
select 'factory_capture' as name, jsonb_build_array(meeting,series,occurrence,part,external_id,source) as args,
       labels,writer_circle,private_owner,source_key
from captures
union all
select 'factory_segment', jsonb_build_array(part,idx-1,cue->'start_ms',cue->'end_ms'),
       labels,writer_circle,private_owner,source_key
from captures cross join lateral jsonb_array_elements(segments) with ordinality as segment(cue,idx)
