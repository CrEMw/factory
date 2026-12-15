with tickets as (
    select n.id, n.scope_id, n.circle_labels, n.writer_circle, t.status
    from graph.node n join graph.ticket g on (g.account,g.node_id)=(n.account,n.id)
    join public.tickets t on t.seq=g.ticket_seq
    where n.account=public.instance_account() and n.retired_at is null
      and n.circle_labels is not null and n.writer_circle is not null
)
select p.name, p.args, graph.canonical_edge_labels(t.circle_labels || t.writer_circle) as labels,
       t.writer_circle, null::text as private_owner, 'legacy:ticket:' || t.scope_id as source_key
from tickets t cross join lateral (values
    ('factory_ticket',jsonb_build_array(datalog.public_id(t.scope_id))),
    ('factory_status',jsonb_build_array(datalog.public_id(t.scope_id),t.status))
) p(name,args)
union all
select 'factory_blocks', jsonb_build_array(datalog.public_id(a.scope_id),datalog.public_id(b.scope_id)),
       graph.canonical_edge_labels(e.circle_labels || e.writer_circle),
       e.writer_circle, null, 'legacy:blocks:' || e.scope_id
from graph.edge e join tickets a on a.id=e.src join tickets b on b.id=e.dst
where e.account=public.instance_account() and e.rel='blocks' and e.state='confirmed'
  and e.valid_to is null and e.circle_labels is not null and e.writer_circle is not null
