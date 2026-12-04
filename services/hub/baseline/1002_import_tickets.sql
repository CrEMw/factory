-- Ticket seed keyed by an external key (src/ticket_seed.rs, examples/seed/tickets): graph.import_tickets creates a
-- ticket for a legacy_id the hub does not know (the hub assigns the code from the seq, like POST /api/tickets) and
-- updates only the fields that differ on a ticket with the same legacy_id; it never deletes. graph.import_links resolves
-- a src or dst that is no hub code by tickets.legacy_id, so a link seed can name tickets by their external key.
-- The seed owns the fields a row carries: a hub edit to such a field is set back on the next start.
-- A baseline migration after 1001 (docs/migrations.md): catalog.txt stays the catalog of version 1000.

CREATE FUNCTION graph.import_tickets(p_tickets jsonb) RETURNS jsonb
    LANGUAGE plpgsql
    SET search_path TO 'pg_catalog', 'pg_temp'
    AS $$
DECLARE
    r jsonb;
    v_key text;
    v_old public.tickets;
    v_project text;
    v_summary text;
    v_body text;
    v_status text;
    v_priority text;
    v_tags text[];
    v_seq bigint;
    v_n bigint;
    v_code text;
    v_created int := 0;
    v_updated int := 0;
    v_unchanged int := 0;
    v_errors jsonb := '[]'::jsonb;
BEGIN
    IF jsonb_typeof(p_tickets) IS DISTINCT FROM 'array' THEN
        RAISE EXCEPTION 'import_tickets: a JSON array expected' USING ERRCODE = '22023';
    END IF;
    PERFORM set_config('hub.actor', 'seed:tickets', true), set_config('hub.actor_kind', 'seed', true);
    PERFORM pg_advisory_xact_lock(193700, 171);
    FOR r IN SELECT value FROM jsonb_array_elements(p_tickets) LOOP
        v_key := r ->> 'legacy_id';
        -- One block per row: a bad row is reported and rolled back alone, the others go on.
        BEGIN
            IF nullif(btrim(v_key), '') IS NULL THEN
                RAISE EXCEPTION 'legacy_id is required' USING ERRCODE = '22023';
            END IF;
            v_old := NULL;
            SELECT * INTO v_old FROM public.tickets WHERE legacy_id = v_key FOR UPDATE;
            -- A field the row does not carry keeps its value (a new ticket gets the table default).
            v_project := coalesce(r ->> 'project', v_old.project);
            v_summary := coalesce(r ->> 'summary', v_old.summary);
            v_body := coalesce(r ->> 'body', v_old.body, '');
            IF nullif(r ->> 'url', '') IS NOT NULL AND strpos(v_body, r ->> 'url') = 0 THEN
                v_body := CASE WHEN v_body = '' THEN r ->> 'url' ELSE v_body || E'\n\n' || (r ->> 'url') END;
            END IF;
            v_status := coalesce(r ->> 'status', v_old.status, 'open');
            v_priority := CASE WHEN r ? 'priority' THEN nullif(r ->> 'priority', '') ELSE v_old.priority END;
            v_tags := CASE WHEN r ? 'tags' THEN ARRAY(SELECT jsonb_array_elements_text(r -> 'tags'))
                           ELSE coalesce(v_old.tags, '{}') END;
            IF v_old.seq IS NULL THEN
                IF nullif(v_project, '') IS NULL OR nullif(btrim(v_summary), '') IS NULL THEN
                    RAISE EXCEPTION 'project and summary are required for a new ticket' USING ERRCODE = '22023';
                END IF;
                -- The code from the seq as in hub (code_for in src/main.rs); a code taken by hand takes the next seq.
                LOOP
                    v_seq := nextval(pg_get_serial_sequence('public.tickets', 'seq'));
                    v_n := v_seq;
                    v_code := '';
                    LOOP
                        v_code := substr('0123456789abcdefghjkmnpqrstvwxyz', (v_n % 32)::int + 1, 1) || v_code;
                        v_n := v_n / 32;
                        EXIT WHEN v_n = 0;
                    END LOOP;
                    -- shortcut: a code typed by hand in POST /api/tickets between this check and the insert makes the
                    -- row an error (unique_violation); the next start creates it. Retry here if that ever shows up.
                    EXIT WHEN NOT EXISTS (SELECT 1 FROM public.tickets WHERE code = v_code);
                END LOOP;
                INSERT INTO public.tickets(seq, project, code, summary, body, status, priority, tags, legacy_id,
                                           imported_updated_at)
                OVERRIDING SYSTEM VALUE
                VALUES (v_seq, v_project, v_code, v_summary, v_body, v_status, v_priority, v_tags, v_key, now());
                v_created := v_created + 1;
            ELSIF (v_old.project, v_old.summary, v_old.body, v_old.status, v_old.priority, v_old.tags)
                  IS DISTINCT FROM (v_project, v_summary, v_body, v_status, v_priority, v_tags) THEN
                -- The journal trigger (ticket_change_log) writes a row only for the fields that changed.
                UPDATE public.tickets SET project = v_project, summary = v_summary, body = v_body, status = v_status,
                    priority = v_priority, tags = v_tags, updated_at = now(), imported_updated_at = now()
                WHERE seq = v_old.seq;
                v_updated := v_updated + 1;
            ELSE
                v_unchanged := v_unchanged + 1;
            END IF;
        EXCEPTION
            WHEN data_exception OR integrity_constraint_violation THEN
                v_errors := v_errors || jsonb_build_object('legacy_id', v_key, 'error', SQLERRM);
        END;
    END LOOP;
    RETURN jsonb_build_object('created', v_created, 'updated', v_updated, 'unchanged', v_unchanged,
                              'errors', v_errors);
END;
$$;

REVOKE ALL ON FUNCTION graph.import_tickets(p_tickets jsonb) FROM PUBLIC;
GRANT ALL ON FUNCTION graph.import_tickets(p_tickets jsonb) TO hub;

-- The same function as in 1000 with one change: an endpoint that is no hub code is looked up by tickets.legacy_id, and
-- an endpoint that is a hub code of one ticket and the legacy_id of another is reported as ambiguous_src/ambiguous_dst.
CREATE OR REPLACE FUNCTION graph.import_links(p_links jsonb, p_seed text DEFAULT 'links'::text) RETURNS jsonb
    LANGUAGE plpgsql
    SET search_path TO 'pg_catalog', 'pg_temp'
    AS $_$
DECLARE
    r jsonb;
    v_src bigint;
    v_dst bigint;
    v_rel text;
    v_reason text;
    v_created int := 0;
    v_exists int := 0;
    v_closed int := 0;
    v_unknown jsonb := '[]'::jsonb;
    v_cycles jsonb := '[]'::jsonb;
    v_detail text;
    v_constraint text;
    v_src_retired boolean;
    v_dst_retired boolean;
    v_src_key bigint;
    v_dst_key bigint;
    v_src_key_retired boolean;
    v_dst_key_retired boolean;
    v_account text := public.instance_account();
BEGIN
    IF jsonb_typeof(p_links) IS DISTINCT FROM 'array' THEN
        RAISE EXCEPTION 'import_links: a JSON array expected' USING ERRCODE = '22023';
    END IF;
    IF p_seed !~ '^[a-z0-9][a-z0-9-]{0,39}$' THEN
        RAISE EXCEPTION 'import_links: bad seed name %', p_seed USING ERRCODE = '22023';
    END IF;
    PERFORM set_config('hub.actor', 'seed:' || p_seed, true), set_config('hub.actor_kind', 'seed', true);
    PERFORM pg_advisory_xact_lock(193700, 109);

    -- Outer block: its rollback (on the GRIMP exception) undoes all inserts of this call at once.
    BEGIN
        FOR r IN SELECT value FROM jsonb_array_elements(p_links) LOOP
            v_rel := coalesce(r ->> 'rel', 'blocks');
            -- By the hub code and by the external key; an end the two resolve to different tickets is ambiguous and
            -- skipped. The node is looked up without a retirement filter: a retired ticket gets its own reason, not
            -- unknown.
            SELECT gt.node_id, n.retired_at IS NOT NULL INTO v_src, v_src_retired FROM public.tickets t
            JOIN graph.ticket gt ON gt.ticket_seq = t.seq AND gt.account = v_account
            JOIN graph.node n ON n.id = gt.node_id
            WHERE t.code = lower(r ->> 'src');
            SELECT gt.node_id, n.retired_at IS NOT NULL INTO v_src_key, v_src_key_retired FROM public.tickets t
            JOIN graph.ticket gt ON gt.ticket_seq = t.seq AND gt.account = v_account
            JOIN graph.node n ON n.id = gt.node_id
            WHERE t.legacy_id = r ->> 'src';
            IF v_src IS NULL THEN
                v_src := v_src_key; v_src_retired := v_src_key_retired;
            END IF;
            SELECT gt.node_id, n.retired_at IS NOT NULL INTO v_dst, v_dst_retired FROM public.tickets t
            JOIN graph.ticket gt ON gt.ticket_seq = t.seq AND gt.account = v_account
            JOIN graph.node n ON n.id = gt.node_id
            WHERE t.code = lower(r ->> 'dst');
            SELECT gt.node_id, n.retired_at IS NOT NULL INTO v_dst_key, v_dst_key_retired FROM public.tickets t
            JOIN graph.ticket gt ON gt.ticket_seq = t.seq AND gt.account = v_account
            JOIN graph.node n ON n.id = gt.node_id
            WHERE t.legacy_id = r ->> 'dst';
            IF v_dst IS NULL THEN
                v_dst := v_dst_key; v_dst_retired := v_dst_key_retired;
            END IF;
            v_reason := CASE
                WHEN v_src IS NULL THEN 'unknown_src'
                WHEN v_dst IS NULL THEN 'unknown_dst'
                WHEN v_src <> v_src_key THEN 'ambiguous_src'
                WHEN v_dst <> v_dst_key THEN 'ambiguous_dst'
                WHEN v_src_retired THEN 'retired_src'
                WHEN v_dst_retired THEN 'retired_dst'
                WHEN v_src = v_dst THEN 'self_link'
                WHEN NOT EXISTS (SELECT 1 FROM graph.rel_shape s WHERE s.account = v_account AND s.rel = v_rel
                                 AND s.src_kind = 'ticket' AND s.dst_kind = 'ticket') THEN 'unknown_shape'
            END;
            IF v_reason IS NOT NULL THEN
                v_unknown := v_unknown || jsonb_build_object('src', r ->> 'src', 'rel', v_rel, 'dst', r ->> 'dst',
                                                             'reason', v_reason);
                CONTINUE;
            END IF;
            IF EXISTS (SELECT 1 FROM graph.edge e WHERE e.account = v_account AND e.src = v_src AND e.rel = v_rel
                       AND e.dst = v_dst AND e.valid_to IS NULL) THEN
                v_exists := v_exists + 1;
                CONTINUE;
            END IF;
            IF EXISTS (SELECT 1 FROM graph.edge e WHERE e.account = v_account AND e.src = v_src AND e.rel = v_rel
                       AND e.dst = v_dst) THEN
                v_closed := v_closed + 1;
                CONTINUE;
            END IF;
            -- Inner block: a cycle or a taken single slot is recorded and the pass goes on, so that the report gets
            -- all cycles of the file, not only the first one.
            BEGIN
                INSERT INTO graph.edge(src, src_kind, rel, dst, dst_kind, evidence)
                VALUES (v_src, 'ticket', v_rel, v_dst, 'ticket',
                        jsonb_build_object('source', left(coalesce(r ->> 'source', 'body'), 100), 'seed', p_seed));
                v_created := v_created + 1;
            EXCEPTION
                WHEN SQLSTATE 'GRCYC' THEN
                    GET STACKED DIAGNOSTICS v_detail = PG_EXCEPTION_DETAIL;
                    v_cycles := v_cycles || jsonb_build_array(v_detail::jsonb);
                WHEN unique_violation THEN
                    -- edge_single: src already has another live edge of this rel (for example, another part_of parent).
                    -- Any other index (edge_live_unique) means the same edge was inserted in parallel: exists.
                    GET STACKED DIAGNOSTICS v_constraint = CONSTRAINT_NAME;
                    IF v_constraint = 'edge_single' THEN
                        v_unknown := v_unknown || jsonb_build_object('src', r ->> 'src', 'rel', v_rel,
                                                                     'dst', r ->> 'dst', 'reason', 'single_violation');
                    ELSE
                        v_exists := v_exists + 1;
                    END IF;
            END;
        END LOOP;
        IF jsonb_array_length(v_cycles) > 0 THEN
            RAISE EXCEPTION 'import_links: cycle' USING ERRCODE = 'GRIMP';
        END IF;
    EXCEPTION
        WHEN SQLSTATE 'GRIMP' THEN
            RETURN jsonb_build_object('status', 'cycle', 'created', 0, 'exists', v_exists, 'closed', v_closed,
                                      'unknown', v_unknown, 'cycles', v_cycles);
    END;
    RETURN jsonb_build_object('status', 'ok', 'created', v_created, 'exists', v_exists, 'closed', v_closed,
                              'unknown', v_unknown, 'cycles', v_cycles);
END;
$_$;
