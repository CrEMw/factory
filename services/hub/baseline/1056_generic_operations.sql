-- Row security computes what the actor may see once per statement: an uncorrelated subquery is an InitPlan or
-- a hashed subplan. The functions of these policies ran for every row, so each read of the graph cost about
-- 0.15 ms per object and 0.3 ms per link. The conditions stay the same.

-- node_kind has its own policy: its visible rows are the kinds of this account that the actor sees.
ALTER POLICY node_read ON graph.node USING (
    account = (SELECT public.instance_account())
    AND cardinality(circle_labels) > 0 AND circle_labels <@ (SELECT graph.visible_circles())
    AND kind IN (SELECT k.kind FROM graph.node_kind k)
    AND CASE WHEN kind IN ('meeting_series', 'meeting', 'transcript')
             THEN graph.node_readable(account, kind, id, key, circle_labels) ELSE true END);

-- rel_shape has its own policy too, and every policy of graph.node applies to both ends of a link.
ALTER POLICY edge_read ON graph.edge USING (
    account = (SELECT public.instance_account())
    AND cardinality(circle_labels) > 0 AND circle_labels <@ (SELECT graph.visible_circles())
    AND (rel, src_kind, dst_kind) IN (SELECT r.rel, r.src_kind, r.dst_kind FROM graph.rel_shape r)
    AND EXISTS (SELECT FROM graph.node n WHERE n.account = edge.account AND n.id = edge.src AND n.kind = edge.src_kind)
    AND EXISTS (SELECT FROM graph.node n WHERE n.account = edge.account AND n.id = edge.dst AND n.kind = edge.dst_kind));

ALTER POLICY ticket_scope ON public.tickets USING (
    EXISTS (SELECT FROM graph.ticket g WHERE g.account = (SELECT public.instance_account()) AND g.ticket_seq = tickets.seq));
ALTER POLICY ticket_estimate_scope ON plan.ticket_estimate USING (
    account = (SELECT public.instance_account())
    AND EXISTS (SELECT FROM graph.ticket g WHERE g.account = ticket_estimate.account AND g.ticket_seq = ticket_estimate.ticket_seq));
ALTER POLICY ticket_wsjf_scope ON plan.ticket_wsjf USING (
    account = (SELECT public.instance_account())
    AND EXISTS (SELECT FROM graph.ticket g WHERE g.account = ticket_wsjf.account AND g.ticket_seq = ticket_wsjf.ticket_seq));

-- The same for the read views. A private object belongs to the actor.
CREATE OR REPLACE VIEW datalog.object WITH (security_invoker = true) AS
SELECT n.id, to_jsonb(graph.short_id(n.id)) AS ref, n.kind, n.key, n.name, n.writer_circle, coalesce(n.work_owner, c.private_owner) AS private_owner
FROM graph.node n LEFT JOIN graph.meeting_capture c ON (c.account, c.node_id) = (n.account, n.id)
WHERE n.account = (SELECT public.instance_account()) AND n.retired_at IS NULL
  AND cardinality(n.circle_labels) > 0 AND n.writer_circle IS NOT NULL
  AND (n.kind <> 'transcript' OR c.node_id IS NOT NULL)
  AND n.circle_labels || n.writer_circle <@ (SELECT graph.visible_circles())
  AND CASE WHEN coalesce(n.work_owner, c.private_owner) IS NULL THEN true
           ELSE datalog.owned(coalesce(n.work_owner, c.private_owner)) END;

CREATE OR REPLACE VIEW datalog.hub_edge WITH (security_invoker = true) AS
WITH o AS MATERIALIZED (TABLE datalog.object)
SELECT a.ref AS c0, to_jsonb(e.rel) AS c1, b.ref AS c2, e.writer_circle, coalesce(a.private_owner, b.private_owner) AS private_owner
FROM graph.edge e JOIN o a ON a.id = e.src JOIN o b ON b.id = e.dst
WHERE e.account = (SELECT public.instance_account()) AND e.state = 'confirmed' AND e.valid_to IS NULL
  AND cardinality(e.circle_labels) > 0 AND e.writer_circle IS NOT NULL
  AND (a.private_owner IS NULL OR b.private_owner IS NULL OR a.private_owner = b.private_owner)
  AND e.circle_labels || e.writer_circle <@ (SELECT graph.visible_circles());

-- includes(Text, Part): a literal part of a text in any letter case. NULL, so no match, unless both are strings.
CREATE FUNCTION datalog.datalog_includes(a jsonb, b jsonb) returns boolean language sql immutable parallel safe
  as $$ select case when jsonb_typeof(a) = 'string' and jsonb_typeof(b) = 'string' then
    strpos(lower((a #>> '{}') collate pg_unicode_fast), lower((b #>> '{}') collate pg_unicode_fast)) > 0 end $$;

-- The result of a write with an operation ID, saved in the same transaction. A retry reads it instead of writing again.
-- shortcut: receipts are kept forever, delete old ones when the table outgrows the journal.
CREATE TABLE datalog.receipt (
    actor text NOT NULL, actor_kind text NOT NULL, operation_id text NOT NULL CHECK (operation_id ~ '^[A-Za-z0-9_.:-]{1,128}$'),
    digest text NOT NULL, result jsonb NOT NULL, at timestamptz NOT NULL DEFAULT transaction_timestamp(),
    PRIMARY KEY (actor, actor_kind, operation_id)
);
ALTER TABLE datalog.receipt ENABLE ROW LEVEL SECURITY;
CREATE POLICY own ON datalog.receipt TO hub
    USING ((actor, actor_kind) = (current_setting('hub.actor', true), current_setting('hub.actor_kind', true)));
GRANT SELECT, INSERT ON datalog.receipt TO hub;
