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

-- The whole ticket is read in the scan that gave its status.
CREATE OR REPLACE VIEW datalog.graph_input WITH (security_invoker = true) AS
WITH nodes AS MATERIALIZED (
    SELECT n.id, n.account, n.kind, n.writer_circle, graph.short_id(n.id) AS ref,
           graph.canonical_edge_labels(n.circle_labels || n.writer_circle) AS labels,
           coalesce(n.work_owner,c.private_owner) AS owner
    FROM graph.node n LEFT JOIN graph.meeting_capture c ON (n.account,n.id)=(c.account,c.node_id)
    WHERE n.account=public.instance_account() AND n.retired_at IS NULL
      AND cardinality(n.circle_labels)>0 AND n.writer_circle IS NOT NULL
      AND (n.kind <> 'transcript' OR c.node_id IS NOT NULL)
), captures AS MATERIALIZED (
    SELECT m.ref AS meeting,t.ref AS part,c.series,c.occurrence,c.external_id,c.source,c.segments,
           graph.canonical_edge_labels(s.labels || m.labels || t.labels) AS labels,
           t.writer_circle,t.owner,'legacy:graph:capture:' || t.id AS src
    FROM graph.meeting_capture c
    JOIN graph.meeting_occurrence o USING (account,series,occurrence)
    JOIN graph.meeting_series r USING (account,series)
    JOIN nodes s ON s.id=r.node_id JOIN nodes m ON m.id=o.node_id JOIN nodes t ON t.id=c.node_id
    WHERE c.account=public.instance_account()
)
SELECT f.name,f.args,n.labels,n.writer_circle,n.owner AS private_owner,
       'legacy:graph:node:' || n.id AS source_key
FROM nodes n CROSS JOIN LATERAL (VALUES
    ('hub_node',jsonb_build_array(n.ref)),
    ('hub_kind',jsonb_build_array(n.ref,n.kind))
) f(name,args)
UNION ALL
SELECT 'hub_edge',jsonb_build_array(a.ref,e.rel,b.ref),
       graph.canonical_edge_labels(e.circle_labels || e.writer_circle || a.labels || b.labels),
       e.writer_circle,coalesce(a.owner,b.owner),'legacy:graph:edge:' || e.id
FROM graph.edge e JOIN nodes a ON a.id=e.src JOIN nodes b ON b.id=e.dst
WHERE e.account=public.instance_account() AND e.state='confirmed' AND e.valid_to IS NULL
  AND cardinality(e.circle_labels)>0 AND e.writer_circle IS NOT NULL
  AND (a.owner IS NULL OR b.owner IS NULL OR a.owner=b.owner)
UNION ALL
SELECT f.name,jsonb_build_array(n.ref,f.value),n.labels,n.writer_circle,n.owner,
       'legacy:graph:ticket:' || n.id
FROM nodes n JOIN graph.ticket g ON g.node_id=n.id JOIN public.tickets t ON t.seq=g.ticket_seq
CROSS JOIN LATERAL (
    VALUES ('hub_status',t.status),('hub_title',t.summary),('hub_project',t.project),
           ('hub_body',nullif(t.body,'')),('hub_priority',t.priority)
    UNION ALL SELECT DISTINCT 'hub_tag',tag FROM unnest(t.tags) tags(tag)
) f(name,value)
WHERE f.value IS NOT NULL
UNION ALL
SELECT 'hub_capture',jsonb_build_array(meeting,part,source,external_id),labels,writer_circle,owner,src
FROM captures
UNION ALL
SELECT 'hub_segment',jsonb_build_array(part,idx-1,cue->'start_ms',cue->'end_ms'),labels,writer_circle,owner,src
FROM captures CROSS JOIN LATERAL jsonb_array_elements(segments) WITH ORDINALITY AS segment(cue,idx)
UNION ALL
SELECT 'hub_evidence',jsonb_build_array(n.ref,c.part,e.segment_index,e.relation),
       graph.canonical_edge_labels(c.labels || n.labels),c.writer_circle,c.owner,c.src
FROM captures c JOIN graph.meeting_ticket e ON (e.series,e.occurrence,e.capture_id)=(c.series,c.occurrence,c.external_id)
JOIN graph.ticket g ON (g.account,g.ticket_seq)=(e.account,e.ticket_seq) JOIN nodes n ON n.id=g.node_id
WHERE e.account=public.instance_account() AND e.segment_index >= 0 AND e.segment_index < jsonb_array_length(c.segments);

CREATE OR REPLACE VIEW datalog.graph_rows WITH (security_invoker = true) AS
SELECT p.id AS predicate,v.args,i.labels AS circle_labels,i.writer_circle,i.private_owner,i.source_key
FROM datalog.graph_input i CROSS JOIN LATERAL (
    SELECT i.name,i.args
    UNION ALL SELECT 'hub_ticket_circle',jsonb_build_array(i.args->0,i.writer_circle) WHERE i.name='hub_status'
) v JOIN datalog.predicate p ON p.name=v.name AND p.managed
UNION ALL TABLE datalog.dispatch_rows
UNION ALL TABLE datalog.handoff_proof_rows
UNION ALL TABLE datalog.plan_rows;

-- The code of a new ticket is its ID, so an ID that somebody gave as a code is skipped too.
CREATE OR REPLACE FUNCTION graph.next_node_id() RETURNS bigint
    LANGUAGE plpgsql VOLATILE SECURITY DEFINER SET search_path TO 'pg_catalog', 'pg_temp' AS $$
DECLARE
    v_id bigint;
BEGIN
    LOOP
        v_id := nextval('public.tickets_seq_seq');
        EXIT WHEN NOT EXISTS (SELECT FROM graph.circle WHERE id = graph.short_id(v_id))
            AND NOT EXISTS (SELECT FROM public.tickets WHERE code IN (graph.short_id(v_id), ltrim(graph.short_id(v_id), '0')));
    END LOOP;
    RETURN v_id;
END
$$;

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
            'DETAIL = (SELECT coalesce(jsonb_agg(graph.node_label(p.id) ORDER BY p.ord) FILTER (WHERE graph.sees_every_circle()
                OR NOT (session_user = ''hub'' OR coalesce(current_setting(''role'', true), '''') = ''hub'')), ''[]'')::text']];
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
