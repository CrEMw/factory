-- Tickets, links, handoffs, plans and meetings stay in their tables. Each managed predicate is a view over them, with
-- the columns c0, c1, … of its places. Nothing is copied, so nothing has to be compared after a write.
DROP FUNCTION datalog.mark_graph() CASCADE;
DROP TABLE datalog.graph_dirty, datalog.graph_epoch;
DROP FUNCTION datalog.flush_graph(), datalog.reconcile_graph();

ALTER POLICY audience ON datalog.fact USING (
    datalog.visible(circle_labels, private_owner) AND predicate IN (SELECT id FROM datalog.predicate)
    AND datalog.source_visible(source_key, private_owner));

ALTER POLICY read ON datalog.event USING (
    datalog.visible(circle_labels, private_owner) AND predicate IN (SELECT id FROM datalog.predicate)
    AND datalog.source_visible(source_key, private_owner));

DROP VIEW datalog.graph_rows, datalog.plan_rows, datalog.dispatch_rows, datalog.graph_input;
ALTER TABLE datalog.fact DISABLE TRIGGER record_event;
DELETE FROM datalog.fact WHERE starts_with(source_key, 'legacy:graph:');
ALTER TABLE datalog.fact ENABLE TRIGGER record_event;
DELETE FROM datalog.event WHERE starts_with(source_key, 'legacy:graph:');

-- The classified objects that the reader sees. The views below also check everything else they read.
CREATE VIEW datalog.object WITH (security_invoker = true) AS
SELECT n.id, to_jsonb(graph.short_id(n.id)) AS ref, n.kind, n.writer_circle, coalesce(n.work_owner, c.private_owner) AS private_owner
FROM graph.node n LEFT JOIN graph.meeting_capture c ON (c.account, c.node_id) = (n.account, n.id)
WHERE n.account = public.instance_account() AND n.retired_at IS NULL
  AND cardinality(n.circle_labels) > 0 AND n.writer_circle IS NOT NULL
  AND (n.kind <> 'transcript' OR c.node_id IS NOT NULL)
  AND datalog.visible(n.circle_labels || n.writer_circle, coalesce(n.work_owner, c.private_owner));

CREATE VIEW datalog.hub_node WITH (security_invoker = true) AS
SELECT ref AS c0, writer_circle, private_owner FROM datalog.object;
CREATE VIEW datalog.hub_kind WITH (security_invoker = true) AS
SELECT ref AS c0, to_jsonb(kind) AS c1, writer_circle, private_owner FROM datalog.object;

CREATE VIEW datalog.hub_edge WITH (security_invoker = true) AS
WITH o AS MATERIALIZED (TABLE datalog.object)
SELECT a.ref AS c0, to_jsonb(e.rel) AS c1, b.ref AS c2, e.writer_circle, coalesce(a.private_owner, b.private_owner) AS private_owner
FROM graph.edge e JOIN o a ON a.id = e.src JOIN o b ON b.id = e.dst
WHERE e.account = public.instance_account() AND e.state = 'confirmed' AND e.valid_to IS NULL
  AND cardinality(e.circle_labels) > 0 AND e.writer_circle IS NOT NULL
  AND (a.private_owner IS NULL OR b.private_owner IS NULL OR a.private_owner = b.private_owner)
  AND datalog.visible(e.circle_labels || e.writer_circle, NULL);

-- The fields of a ticket.
CREATE VIEW datalog.ticket_object WITH (security_invoker = true) AS
SELECT o.ref AS c0, t.summary, t.project, t.body, t.priority, t.status, t.tags, o.writer_circle, o.private_owner
FROM datalog.object o JOIN graph.ticket g ON g.node_id = o.id JOIN public.tickets t ON t.seq = g.ticket_seq
WHERE o.kind = 'ticket';
CREATE VIEW datalog.hub_title WITH (security_invoker = true) AS
SELECT c0, to_jsonb(summary) AS c1, writer_circle, private_owner FROM datalog.ticket_object;
CREATE VIEW datalog.hub_project WITH (security_invoker = true) AS
SELECT c0, to_jsonb(project) AS c1, writer_circle, private_owner FROM datalog.ticket_object;
CREATE VIEW datalog.hub_body WITH (security_invoker = true) AS
SELECT c0, to_jsonb(body) AS c1, writer_circle, private_owner FROM datalog.ticket_object WHERE body <> '';
CREATE VIEW datalog.hub_priority WITH (security_invoker = true) AS
SELECT c0, to_jsonb(priority) AS c1, writer_circle, private_owner FROM datalog.ticket_object WHERE priority IS NOT NULL;
CREATE VIEW datalog.hub_status WITH (security_invoker = true) AS
SELECT c0, to_jsonb(status) AS c1, writer_circle, private_owner FROM datalog.ticket_object;
CREATE VIEW datalog.hub_tag WITH (security_invoker = true) AS
SELECT DISTINCT c0, to_jsonb(tag) AS c1, writer_circle, private_owner FROM datalog.ticket_object, unnest(tags) tag;
CREATE VIEW datalog.hub_ticket_circle WITH (security_invoker = true) AS
SELECT c0, to_jsonb(writer_circle) AS c1, writer_circle, private_owner FROM datalog.ticket_object;

CREATE VIEW datalog.hub_effort WITH (security_invoker = true) AS
SELECT o.ref AS c0, to_jsonb(e.effort_sp) AS c1, o.writer_circle, o.private_owner
FROM plan.ticket_estimate e JOIN graph.ticket g ON (g.account, g.ticket_seq) = (e.account, e.ticket_seq)
JOIN datalog.object o ON o.id = g.node_id WHERE e.valid_to IS NULL;
CREATE VIEW datalog.hub_delay WITH (security_invoker = true) AS
SELECT o.ref AS c0, to_jsonb(w.business_value) AS c1, to_jsonb(w.time_criticality) AS c2, to_jsonb(w.risk_opportunity) AS c3,
       o.writer_circle, o.private_owner
FROM plan.ticket_wsjf w JOIN graph.ticket g ON (g.account, g.ticket_seq) = (w.account, w.ticket_seq)
JOIN datalog.object o ON o.id = g.node_id WHERE w.valid_to IS NULL;

CREATE VIEW datalog.hub_dispatch WITH (security_invoker = true) AS
SELECT h.ref AS c0, to_jsonb(q.state) AS c1, d.properties->'source_ref' AS c2, to_jsonb(h.writer_circle) AS c3,
       h.writer_circle, h.private_owner
FROM graph.handoff_outbox q JOIN datalog.object h ON h.id = q.node_id AND h.kind = 'handoff'
JOIN graph.node n ON n.id = h.id
JOIN graph.edge e ON e.src = n.id AND e.account = n.account AND e.rel = 'handoff_destination'
JOIN graph.node d ON d.id = e.dst AND d.account = n.account
WHERE d.kind = 'work_session' AND d.retired_at IS NULL AND d.work_owner = n.work_owner AND d.work_ticket = n.work_ticket
  AND d.properties->>'source_ref' IS NOT NULL AND e.state = 'confirmed' AND e.valid_to IS NULL
  AND cardinality(e.circle_labels) > 0 AND cardinality(d.circle_labels) > 0
  AND e.writer_circle IS NOT NULL AND d.writer_circle IS NOT NULL
  AND datalog.visible(d.circle_labels || e.circle_labels || d.writer_circle || e.writer_circle, NULL);
-- The proof of each delivery step, as it was written.
CREATE VIEW datalog.handoff_proof WITH (security_invoker = true) AS
SELECT DISTINCT e.kind, r.c0, r.c2 AS c1, proof AS c2, r.writer_circle, r.private_owner
FROM graph.handoff_event e JOIN datalog.hub_dispatch r ON r.c0 = to_jsonb(graph.short_id(e.node_id))
CROSS JOIN LATERAL (
    SELECT e.input->'receipt' AS proof WHERE e.kind = 'accepted'
    UNION ALL
    SELECT v->'source_ref' FROM jsonb_array_elements(e.input->'evidence') v
    WHERE (e.kind, v->>'kind') IN (('delivered', 'delivery'), ('acknowledged', 'acknowledgement'))
) proofs
WHERE jsonb_typeof(proof) = 'string';
CREATE VIEW datalog.hub_accepted WITH (security_invoker = true) AS
SELECT c0, c1, c2, writer_circle, private_owner FROM datalog.handoff_proof WHERE kind = 'accepted';
CREATE VIEW datalog.hub_delivered WITH (security_invoker = true) AS
SELECT c0, c1, c2, writer_circle, private_owner FROM datalog.handoff_proof WHERE kind = 'delivered';
CREATE VIEW datalog.hub_acknowledged WITH (security_invoker = true) AS
SELECT c0, c1, c2, writer_circle, private_owner FROM datalog.handoff_proof WHERE kind = 'acknowledged';

-- A part of a meeting is visible with its meeting and its series.
CREATE VIEW datalog.capture WITH (security_invoker = true) AS
WITH o AS MATERIALIZED (TABLE datalog.object)
SELECT m.ref AS meeting, t.ref AS part, c.series, c.occurrence, c.external_id, c.source, c.segments, t.writer_circle, t.private_owner
FROM graph.meeting_capture c JOIN graph.meeting_occurrence mo USING (account, series, occurrence)
JOIN graph.meeting_series ms USING (account, series)
JOIN o s ON s.id = ms.node_id JOIN o m ON m.id = mo.node_id JOIN o t ON t.id = c.node_id
WHERE c.account = public.instance_account();
CREATE VIEW datalog.hub_capture WITH (security_invoker = true) AS
SELECT meeting AS c0, part AS c1, to_jsonb(source) AS c2, to_jsonb(external_id) AS c3, writer_circle, private_owner FROM datalog.capture;
CREATE VIEW datalog.hub_segment WITH (security_invoker = true) AS
SELECT part AS c0, to_jsonb(idx - 1) AS c1, cue->'start_ms' AS c2, cue->'end_ms' AS c3, writer_circle, private_owner
FROM datalog.capture CROSS JOIN LATERAL jsonb_array_elements(segments) WITH ORDINALITY AS segment(cue, idx);
CREATE VIEW datalog.hub_evidence WITH (security_invoker = true) AS
SELECT o.ref AS c0, c.part AS c1, to_jsonb(e.segment_index) AS c2, to_jsonb(e.relation) AS c3, c.writer_circle, c.private_owner
FROM datalog.capture c JOIN graph.meeting_ticket e ON (e.series, e.occurrence, e.capture_id) = (c.series, c.occurrence, c.external_id)
JOIN graph.ticket g ON (g.account, g.ticket_seq) = (e.account, e.ticket_seq) JOIN datalog.object o ON o.id = g.node_id
WHERE e.account = public.instance_account() AND e.segment_index >= 0 AND e.segment_index < jsonb_array_length(c.segments);

REVOKE ALL ON ALL TABLES IN SCHEMA datalog FROM PUBLIC, hub_web;
DO $$
DECLARE
    v record;
BEGIN
    FOR v IN SELECT viewname FROM pg_views WHERE schemaname = 'datalog' LOOP
        EXECUTE format('GRANT SELECT ON datalog.%I TO hub', v.viewname);
    END LOOP;
END
$$;
