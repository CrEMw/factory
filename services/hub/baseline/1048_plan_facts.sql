-- Only the current planning inputs are materialized. Keep the score derived.
CREATE VIEW datalog.plan_rows WITH (security_invoker=true) AS
WITH inputs AS MATERIALIZED (
    SELECT account,ticket_seq,'hub_effort' AS name,jsonb_build_array(effort_sp) AS terms
    FROM plan.ticket_estimate WHERE valid_to IS NULL
    UNION ALL
    SELECT account,ticket_seq,'hub_delay',jsonb_build_array(business_value,time_criticality,risk_opportunity)
    FROM plan.ticket_wsjf WHERE valid_to IS NULL
)
SELECT p.id AS predicate,jsonb_build_array(datalog.public_id(n.scope_id))||i.terms AS args,
       graph.canonical_edge_labels(n.circle_labels||n.writer_circle) AS circle_labels,
       n.writer_circle,n.work_owner AS private_owner,'legacy:graph:plan:'||n.scope_id AS source_key
FROM inputs i CROSS JOIN LATERAL (SELECT * FROM graph.ticket WHERE (account,ticket_seq)=(i.account,i.ticket_seq) OFFSET 0) t
CROSS JOIN LATERAL (SELECT * FROM graph.node WHERE (account,id)=(t.account,t.node_id) OFFSET 0) n
JOIN datalog.predicate p ON p.name=i.name AND p.managed
WHERE n.account=public.instance_account() AND n.retired_at IS NULL
    AND cardinality(n.circle_labels)>0 AND n.writer_circle IS NOT NULL;
REVOKE ALL ON datalog.plan_rows FROM PUBLIC,hub_web;
GRANT SELECT ON datalog.plan_rows TO hub;

CREATE OR REPLACE VIEW datalog.graph_rows WITH (security_invoker=true) AS
SELECT p.id AS predicate,i.args,i.labels AS circle_labels,i.writer_circle,i.private_owner,i.source_key
FROM datalog.graph_input i JOIN datalog.predicate p ON p.name=i.name AND p.managed
UNION ALL TABLE datalog.dispatch_rows
UNION ALL TABLE datalog.plan_rows;

CREATE TRIGGER mark_estimate AFTER INSERT OR UPDATE OR DELETE ON plan.ticket_estimate
FOR EACH STATEMENT EXECUTE FUNCTION datalog.mark_graph();
CREATE TRIGGER mark_delay AFTER INSERT OR UPDATE OR DELETE ON plan.ticket_wsjf
FOR EACH STATEMENT EXECUTE FUNCTION datalog.mark_graph();
