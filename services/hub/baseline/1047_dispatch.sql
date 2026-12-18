-- A destination is dispatchable only through the same owner and ticket as the handoff.
CREATE VIEW datalog.dispatch_rows WITH (security_invoker=true) AS
SELECT p.id AS predicate,
       jsonb_build_array(datalog.public_id(n.scope_id),o.state,d.properties->>'source_ref',n.writer_circle) AS args,
       graph.canonical_edge_labels(n.circle_labels || d.circle_labels || e.circle_labels ||
                                   ARRAY[n.writer_circle,d.writer_circle,e.writer_circle]) AS circle_labels,
       n.writer_circle,n.work_owner AS private_owner,'legacy:graph:dispatch:'||n.scope_id AS source_key
FROM graph.handoff_outbox o JOIN graph.node n ON n.id=o.node_id
JOIN graph.edge e ON e.src=n.id AND e.account=n.account AND e.rel='handoff_destination'
JOIN graph.node d ON d.id=e.dst AND d.account=n.account
JOIN datalog.predicate p ON p.name='hub_dispatch' AND p.managed
WHERE n.account=public.instance_account() AND n.kind='handoff' AND n.retired_at IS NULL
  AND d.kind='work_session' AND d.retired_at IS NULL AND d.work_owner=n.work_owner
  AND d.work_ticket=n.work_ticket AND d.properties->>'source_ref' IS NOT NULL
  AND e.state='confirmed' AND e.valid_to IS NULL
  AND cardinality(n.circle_labels)>0 AND cardinality(e.circle_labels)>0 AND cardinality(d.circle_labels)>0
  AND n.writer_circle IS NOT NULL AND e.writer_circle IS NOT NULL AND d.writer_circle IS NOT NULL;
REVOKE ALL ON datalog.dispatch_rows FROM PUBLIC,hub_web;
GRANT SELECT ON datalog.dispatch_rows TO hub;

CREATE OR REPLACE VIEW datalog.graph_rows WITH (security_invoker=true) AS
SELECT p.id AS predicate,i.args,i.labels AS circle_labels,i.writer_circle,i.private_owner,i.source_key
FROM datalog.graph_input i JOIN datalog.predicate p ON p.name=i.name AND p.managed
UNION ALL TABLE datalog.dispatch_rows;

CREATE TRIGGER mark_dispatch AFTER INSERT OR UPDATE OR DELETE ON graph.handoff_outbox
FOR EACH STATEMENT EXECUTE FUNCTION datalog.mark_graph();
