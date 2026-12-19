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
