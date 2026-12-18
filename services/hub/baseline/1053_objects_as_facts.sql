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

CREATE TRIGGER mark_handoff_proof AFTER INSERT ON graph.handoff_event
FOR EACH STATEMENT EXECUTE FUNCTION datalog.mark_graph();

-- What a ticket says, with the audience of the ticket.
CREATE VIEW datalog.ticket_rows WITH (security_invoker = true) AS
WITH source AS MATERIALIZED (TABLE public.tickets), links AS MATERIALIZED (TABLE graph.ticket)
SELECT p.id AS predicate, jsonb_build_array(graph.short_id(n.id), f.value) AS args,
       graph.canonical_edge_labels(n.circle_labels || n.writer_circle) AS circle_labels,
       n.writer_circle, n.work_owner AS private_owner, 'legacy:graph:ticket:' || n.id AS source_key
FROM graph.node n JOIN links g ON g.node_id = n.id JOIN source t ON t.seq = g.ticket_seq
CROSS JOIN LATERAL (
    VALUES ('hub_title', t.summary), ('hub_project', t.project), ('hub_body', nullif(t.body, '')), ('hub_priority', t.priority)
    UNION ALL SELECT 'hub_tag', tag FROM (SELECT DISTINCT unnest(t.tags)) tags(tag)
) f(name, value)
JOIN datalog.predicate p ON p.name = f.name AND p.managed
WHERE n.account = public.instance_account() AND n.retired_at IS NULL AND f.value IS NOT NULL
  AND cardinality(n.circle_labels) > 0 AND n.writer_circle IS NOT NULL;
REVOKE ALL ON datalog.ticket_rows FROM PUBLIC, hub_web;
GRANT SELECT ON datalog.ticket_rows TO hub;

CREATE OR REPLACE VIEW datalog.graph_rows WITH (security_invoker = true) AS
SELECT p.id AS predicate,v.args,i.labels AS circle_labels,i.writer_circle,i.private_owner,i.source_key
FROM datalog.graph_input i CROSS JOIN LATERAL (
    SELECT i.name,i.args
    UNION ALL SELECT 'hub_ticket_circle',jsonb_build_array(i.args->0,i.writer_circle) WHERE i.name='hub_status'
) v JOIN datalog.predicate p ON p.name=v.name AND p.managed
UNION ALL TABLE datalog.ticket_rows
UNION ALL TABLE datalog.dispatch_rows
UNION ALL TABLE datalog.handoff_proof_rows
UNION ALL TABLE datalog.plan_rows;

-- A ticket belongs to the circle of its node, which a program creates first. Without one it lands in the home circle.
ALTER POLICY ticket_create ON public.tickets WITH CHECK (graph.ticket_creatable() OR EXISTS (
    SELECT FROM graph.node n WHERE (n.account, n.kind, n.key) = (public.instance_account(), 'ticket', tickets.seq::text)
      AND n.writer_circle IS NOT NULL AND graph.writable(n.circle_labels, n.writer_circle)));

-- A node that is already there needs no right to create it: the writer of a team circle may not write in the home circle.
CREATE OR REPLACE FUNCTION graph.project_node() RETURNS trigger
    LANGUAGE plpgsql SET search_path TO 'pg_catalog', 'pg_temp' AS $$
BEGIN
    INSERT INTO graph.node(kind, key) SELECT 'project', NEW.project
    WHERE NOT EXISTS (SELECT FROM graph.node WHERE (account, kind, key) = (public.instance_account(), 'project', NEW.project))
    ON CONFLICT (account, kind, key) DO NOTHING;
    RETURN NULL;
END;
$$;

-- Every writer may link what they see, also where the whole installation allows no cycle or only one link. The check
-- reads every link, so a hidden one can refuse a new link. The refusal names its path only to a person who sees every circle.
DO $$
DECLARE
    edits constant text[][] := ARRAY[
        ['graph.check_fact_scope()', E'        -- Account-wide cycle and cardinality checks can reveal hidden facts. Only an actor who sees every circle,\n'
            '        -- or the document sync of a registered repository, may write such a relation.\n'
            '        IF app_write AND (global_edge OR NEW.rel IN (''assigned_to'', ''part_of'', ''duplicates'', ''component_of''))\n'
            '            AND NOT (graph.sees_every_circle() OR public.document_sync_writer()) THEN\n'
            '            RAISE EXCEPTION ''fact is not writable'' USING ERRCODE = ''GRDEN'';\n        END IF;\n', ''],
        ['graph.check_fact_scope()', 'SELECT s.acyclic OR s.single, s.circle_labels, s.writer_circle INTO global_edge, labels, writer',
            'SELECT s.circle_labels, s.writer_circle INTO labels, writer'],
        ['graph.check_fact_scope()', E'    global_edge boolean;\n', ''],
        ['graph.ticket_node()', 'VALUES (NEW.seq, ''ticket'', NEW.seq::text)', E'SELECT NEW.seq, ''ticket'', NEW.seq::text\n'
            '    WHERE NOT EXISTS (SELECT FROM graph.node WHERE (account, kind, key) = (public.instance_account(), ''ticket'', NEW.seq::text))'],
        ['graph.edge_check()', 'DETAIL = (SELECT jsonb_agg(graph.node_label(p.id) ORDER BY p.ord)::text',
            'DETAIL = (SELECT coalesce(jsonb_agg(graph.node_label(p.id) ORDER BY p.ord) FILTER (WHERE graph.sees_every_circle()), ''[]'')::text']];
    edit text[];
    body text;
BEGIN
    FOREACH edit SLICE 1 IN ARRAY edits LOOP
        body := pg_get_functiondef(edit[1]::regprocedure);
        IF strpos(body, edit[2]) = 0 THEN
            RAISE EXCEPTION 'function % has an unexpected body', edit[1];
        END IF;
        EXECUTE replace(body, edit[2], edit[3]);
    END LOOP;
END
$$;
ALTER FUNCTION graph.edge_check() SECURITY DEFINER;
