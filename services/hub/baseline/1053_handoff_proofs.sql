-- The proof of each delivery step is a fact with the audience of the handoff, as it was written.
CREATE VIEW datalog.handoff_proof_rows WITH (security_invoker = true) AS
SELECT p.id AS predicate, jsonb_build_array(r.args->0, r.args->2, proof) AS args,
       r.circle_labels, r.writer_circle, r.private_owner, r.source_key || ':' || e.event_key AS source_key
FROM graph.handoff_event e
JOIN datalog.dispatch_rows r ON r.source_key = 'legacy:graph:dispatch:' || e.node_id
JOIN datalog.predicate p ON p.name = 'hub_' || e.kind AND p.managed
CROSS JOIN LATERAL (
    SELECT e.input->>'receipt' AS proof WHERE e.kind = 'accepted'
    UNION ALL
    SELECT v->>'source_ref' FROM jsonb_array_elements(e.input->'evidence') v
    WHERE (e.kind, v->>'kind') IN (('delivered', 'delivery'), ('acknowledged', 'acknowledgement'))
) proofs
WHERE proof IS NOT NULL;
REVOKE ALL ON datalog.handoff_proof_rows FROM PUBLIC, hub_web;
GRANT SELECT ON datalog.handoff_proof_rows TO hub;

CREATE OR REPLACE VIEW datalog.graph_rows WITH (security_invoker = true) AS
SELECT p.id AS predicate,v.args,i.labels AS circle_labels,i.writer_circle,i.private_owner,i.source_key
FROM datalog.graph_input i CROSS JOIN LATERAL (
    SELECT i.name,i.args
    UNION ALL SELECT 'hub_ticket_circle',jsonb_build_array(i.args->0,i.writer_circle) WHERE i.name='hub_status'
) v JOIN datalog.predicate p ON p.name=v.name AND p.managed
UNION ALL TABLE datalog.dispatch_rows
UNION ALL TABLE datalog.handoff_proof_rows
UNION ALL TABLE datalog.plan_rows;

CREATE TRIGGER mark_handoff_proof AFTER INSERT ON graph.handoff_event
FOR EACH STATEMENT EXECUTE FUNCTION datalog.mark_graph();
