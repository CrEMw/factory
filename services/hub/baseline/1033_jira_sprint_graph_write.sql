ALTER TABLE sync.jira_sprint_access
    ADD COLUMN circle text REFERENCES graph.circle(id),
    ALTER COLUMN readers DROP NOT NULL;

CREATE FUNCTION graph.jira_sprint_source() RETURNS boolean
LANGUAGE sql STABLE SET search_path TO 'pg_catalog', 'pg_temp' AS $$
    SELECT current_setting('hub.actor', true) IS NOT DISTINCT FROM 'service:jira-sprints'
       AND current_setting('hub.actor_kind', true) IS NOT DISTINCT FROM 'service:jira-sprints'
$$;
REVOKE ALL ON FUNCTION graph.jira_sprint_source() FROM PUBLIC;

CREATE FUNCTION sync.configure_jira_sprint_source(p_site text, p_boards bigint[], p_projects text[], p_circle text)
RETURNS boolean LANGUAGE plpgsql SECURITY DEFINER SET search_path TO 'pg_catalog', 'pg_temp' AS $$
BEGIN
    IF NOT graph.jira_sprint_source() OR NOT graph.scope_ready()
        OR NOT EXISTS (SELECT FROM graph.circle WHERE id = p_circle)
        OR cardinality(p_boards) <> 1 OR p_boards[1] IS NULL OR p_boards[1] <= 0
    THEN
        RAISE EXCEPTION 'Jira sprint source is not authorized' USING ERRCODE = '42501';
    END IF;
    INSERT INTO sync.jira_sprint_access AS cfg (site, boards, projects, readers, circle)
    VALUES (p_site, p_boards, p_projects, NULL, p_circle)
    ON CONFLICT (account) DO UPDATE SET boards = excluded.boards, projects = excluded.projects,
        readers = NULL, circle = excluded.circle
    WHERE cfg.site = excluded.site AND (cfg.circle IS NULL OR
        (cfg.circle,cfg.boards,cfg.projects) = (excluded.circle,excluded.boards,excluded.projects));
    RETURN FOUND;
END
$$;
REVOKE ALL ON FUNCTION sync.configure_jira_sprint_source(text, bigint[], text[], text) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION sync.configure_jira_sprint_source(text, bigint[], text[], text) TO hub;

-- The exception exists only while the trusted import routine writes classified graph facts.
CREATE FUNCTION graph.jira_sprint_write_circle() RETURNS text
LANGUAGE sql STABLE SECURITY DEFINER SET search_path TO 'pg_catalog', 'pg_temp' AS $$
    SELECT circle FROM sync.jira_sprint_access
    WHERE account = public.instance_account()
      AND site = current_setting('hub.jira_sprint_site', true)
      AND graph.jira_sprint_source() AND graph.scope_ready()
$$;
REVOKE ALL ON FUNCTION graph.jira_sprint_write_circle() FROM PUBLIC;

CREATE OR REPLACE FUNCTION graph.writable(labels text[], writer text) RETURNS boolean
LANGUAGE sql STABLE SECURITY DEFINER SET search_path TO 'pg_catalog', 'pg_temp' AS $$
    SELECT (current_setting('hub.actor_kind', true) IS NOT DISTINCT FROM 'human'
        AND graph.visible(labels)
        AND EXISTS (SELECT FROM graph.circle_member m
            WHERE m.principal = current_setting('hub.actor', true)
              AND m.circle = graph.scope_writer(writer) AND m.can_write))
        OR coalesce(writer = graph.jira_sprint_write_circle()
            AND writer = ANY(graph.scope_labels(labels)), false)
$$;

CREATE OR REPLACE FUNCTION graph.jira_sprint_edge_guard() RETURNS trigger
LANGUAGE plpgsql SECURITY DEFINER SET search_path TO 'pg_catalog', 'pg_temp' AS $$
BEGIN
    IF graph.jira_sprint_write_circle() IS NULL THEN
        RAISE EXCEPTION 'Jira sprint relationships are source-owned' USING ERRCODE = 'GRJIR';
    END IF;
    RETURN NEW;
END
$$;

CREATE FUNCTION sync.apply_jira_sprint_snapshot(p_site text, p_at timestamptz, p_snapshot jsonb)
RETURNS boolean LANGUAGE plpgsql SECURITY DEFINER SET search_path TO 'pg_catalog', 'pg_temp' AS $$
DECLARE
    cfg sync.jira_sprint_access;
    previous_context text := current_setting('hub.jira_sprint_site', true);
BEGIN
    IF NOT graph.jira_sprint_source() OR NOT graph.scope_ready() THEN
        RAISE EXCEPTION 'Jira sprint source is not authorized' USING ERRCODE = '42501';
    END IF;
    SELECT * INTO STRICT cfg FROM sync.jira_sprint_access
    WHERE account = public.instance_account() AND site = p_site AND circle IS NOT NULL FOR SHARE;
    IF ARRAY(SELECT DISTINCT x.id FROM jsonb_to_recordset(p_snapshot->'boards') x(id bigint) ORDER BY 1)
        <> ARRAY(SELECT DISTINCT b FROM unnest(cfg.boards) b ORDER BY 1)
    THEN
        RAISE EXCEPTION 'Jira sprint board snapshot is incomplete or out of scope';
    END IF;
    IF EXISTS (
        SELECT FROM graph.node n
        WHERE n.account = cfg.account
          AND starts_with(n.key, p_site || '/')
          AND n.kind IN ('jira_sprint', 'jira_board')
          AND (n.circle_labels, n.writer_circle) IS DISTINCT FROM (ARRAY[cfg.circle], cfg.circle)
    ) THEN
        RAISE EXCEPTION 'Existing Jira sprint data must be explicitly classified for this source';
    END IF;
    INSERT INTO sync.jira_sprint_scope AS current_scope (site, observed_at) VALUES (p_site, p_at)
    ON CONFLICT (account, site) DO UPDATE SET observed_at = excluded.observed_at
    WHERE current_scope.observed_at < excluded.observed_at;
    IF NOT FOUND THEN
        RETURN false;
    END IF;

    PERFORM set_config('hub.jira_sprint_site', p_site, true);

    INSERT INTO graph.node AS n (kind, key, name, properties, circle_labels, writer_circle)
    SELECT 'jira_board', p_site || '/' || x.id, x.name,
        jsonb_build_object('site', p_site, 'board_id', x.id::text), ARRAY[cfg.circle], cfg.circle
    FROM jsonb_to_recordset(p_snapshot->'boards') x(id bigint, name text)
    UNION ALL
    SELECT 'jira_sprint', p_site || '/' || (x->>'id'), x->>'name',
        jsonb_strip_nulls(x - ARRAY['id','name','origin_board_id'] ||
            jsonb_build_object('site',p_site,'sprint_id',x->>'id','origin_board_id',x->>'origin_board_id')),
        ARRAY[cfg.circle], cfg.circle
    FROM jsonb_array_elements(p_snapshot->'sprints') x
    ON CONFLICT (account, kind, key) DO UPDATE SET name = excluded.name, properties = excluded.properties
    WHERE (n.name, n.properties) IS DISTINCT FROM (excluded.name, excluded.properties);

    DELETE FROM sync.jira_board_sprint b WHERE (b.account,b.site) = (cfg.account,p_site)
        AND NOT EXISTS (SELECT FROM jsonb_to_recordset(p_snapshot->'visibility') x(board_id bigint,sprint_id bigint)
            WHERE (x.board_id,x.sprint_id) = (b.board_id,b.sprint_id));
    INSERT INTO sync.jira_board_sprint (site,board_id,sprint_id)
    SELECT p_site, x.board_id, x.sprint_id FROM jsonb_to_recordset(p_snapshot->'visibility') x(board_id bigint,sprint_id bigint)
    WHERE x.board_id = ANY(cfg.boards) ON CONFLICT DO NOTHING;

    UPDATE sync.jira_sprint_member m SET last_observed_at = p_at
    WHERE (m.account,m.site) = (cfg.account,p_site) AND m.last_observed_at IS NULL
      AND NOT EXISTS (SELECT FROM jsonb_to_recordset(p_snapshot->'members') x(sprint_id bigint,issue_id text)
          WHERE (x.sprint_id,x.issue_id) = (m.sprint_id,m.issue_id));
    INSERT INTO sync.jira_sprint_member (site,sprint_id,issue_id,issue_key,project,first_observed_at)
    SELECT p_site,m.sprint_id,m.issue_id,m.issue_key,m.project,p_at
    FROM jsonb_to_recordset(p_snapshot->'members') m(sprint_id bigint,issue_id text,issue_key text,project text)
    WHERE m.project || '/' || split_part(m.issue_key,'-',1) = ANY(cfg.projects)
    ON CONFLICT (account,site,sprint_id,issue_id) WHERE last_observed_at IS NULL DO NOTHING;

    INSERT INTO sync.jira_sprint_issue (site,issue_id,ticket_seq)
    SELECT DISTINCT p_site, m.issue_id, t.seq
    FROM jsonb_to_recordset(p_snapshot->'members') m(issue_id text,issue_key text,project text)
    JOIN public.tickets t ON (t.project,t.legacy_id) = (m.project,m.issue_key)
    WHERE m.project || '/' || split_part(m.issue_key,'-',1) = ANY(cfg.projects)
    ON CONFLICT DO NOTHING;

    WITH desired AS MATERIALIZED (
        SELECT s.id AS src, s.kind AS src_kind, 'visible_on_board'::text AS rel, b.id AS dst,
            b.kind AS dst_kind, '{}'::jsonb AS properties
        FROM sync.jira_board_sprint x
        JOIN graph.node s ON (s.account,s.kind,s.key) = (x.account,'jira_sprint',p_site || '/' || x.sprint_id)
        JOIN graph.node b ON (b.account,b.kind,b.key) = (x.account,'jira_board',p_site || '/' || x.board_id)
        WHERE (x.account,x.site) = (cfg.account,p_site)
        UNION ALL
        SELECT n.id, n.kind, 'in_sprint', s.id, s.kind,
            jsonb_build_object('jira_issue_id', m.issue_id, 'first_observed_at', p_at)
        FROM jsonb_to_recordset(p_snapshot->'members') m(sprint_id bigint,issue_id text,issue_key text,project text)
        JOIN sync.jira_sprint_issue i ON (i.account,i.site,i.issue_id) = (cfg.account,p_site,m.issue_id)
        JOIN graph.ticket t ON (t.account,t.ticket_seq) = (i.account,i.ticket_seq)
        JOIN public.tickets item ON (item.seq,item.project) = (t.ticket_seq,m.project)
        JOIN graph.node n ON (n.account,n.id) = (t.account,t.node_id)
        JOIN graph.node s ON (s.account,s.kind,s.key) = (i.account,'jira_sprint',p_site || '/' || m.sprint_id)
        WHERE n.retired_at IS NULL AND n.circle_labels IS NOT NULL
          AND m.project || '/' || split_part(m.issue_key,'-',1) = ANY(cfg.projects)
        UNION
        SELECT p.id,p.kind,'participates_in_sprint',s.id,s.kind,'{}'::jsonb
        FROM sync.jira_sprint_member m
        JOIN graph.node p ON (p.account,p.kind,p.key) = (m.account,'project',m.project)
        JOIN graph.node s ON (s.account,s.kind,s.key) = (m.account,'jira_sprint',p_site || '/' || m.sprint_id)
        WHERE (m.account,m.site) = (cfg.account,p_site) AND m.last_observed_at IS NULL
          AND p.retired_at IS NULL AND p.circle_labels IS NOT NULL
        UNION
        SELECT n.id, n.kind, CASE ref->>'role' WHEN 'planning' THEN 'plans_sprint' ELSE 'reviews_sprint' END,
            s.id, s.kind, '{}'::jsonb
        FROM graph.meeting_occurrence o
        JOIN graph.node n ON (n.account,n.id) = (o.account,o.node_id)
        CROSS JOIN LATERAL jsonb_array_elements(o.properties) property
        CROSS JOIN LATERAL jsonb_array_elements(CASE WHEN property->>'key' = 'jira_sprints'
            AND jsonb_typeof(property->'value') = 'array' THEN property->'value' ELSE '[]'::jsonb END) ref
        JOIN graph.node s ON (s.account,s.kind,s.key) = (o.account,'jira_sprint',p_site || '/' || (ref->>'id'))
        WHERE o.account = cfg.account AND lower(ref->>'site') = p_site AND ref->>'role' IN ('planning', 'review')
          AND n.retired_at IS NULL AND n.circle_labels IS NOT NULL
          AND EXISTS (SELECT FROM sync.jira_board_sprint x WHERE (x.account,x.site) = (cfg.account,p_site)
              AND x.sprint_id::text = ref->>'id')
    ), closed AS (
        UPDATE graph.edge e SET valid_to = greatest(p_at, e.created_at), close_reason = 'removed',
            closed_by = 'service:jira-sprints',
            properties = e.properties || CASE WHEN e.rel = 'in_sprint'
                THEN jsonb_build_object('last_observed_at',p_at) ELSE '{}'::jsonb END
        WHERE e.account = cfg.account AND e.writer_circle = cfg.circle AND e.valid_to IS NULL
          AND e.rel IN ('visible_on_board','in_sprint','participates_in_sprint','plans_sprint','reviews_sprint')
          AND EXISTS (SELECT FROM graph.node n WHERE (n.account,n.id) =
                (e.account,CASE WHEN e.rel = 'visible_on_board' THEN e.src ELSE e.dst END)
                AND n.kind = 'jira_sprint' AND starts_with(n.key,p_site || '/'))
          AND NOT EXISTS (SELECT FROM desired d WHERE (d.src,d.rel,d.dst) = (e.src,e.rel,e.dst))
    )
    INSERT INTO graph.edge (src,src_kind,rel,dst,dst_kind,properties,writer_circle)
    SELECT d.src,d.src_kind,d.rel,d.dst,d.dst_kind,d.properties,cfg.circle FROM desired d
    ON CONFLICT (account,src,rel,dst,(graph.canonical_edge_labels(circle_labels))) WHERE valid_to IS NULL DO NOTHING;

    PERFORM set_config('hub.jira_sprint_site', coalesce(previous_context, ''), true);
    RETURN true;
END
$$;
REVOKE ALL ON FUNCTION sync.apply_jira_sprint_snapshot(text, timestamptz, jsonb) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION sync.apply_jira_sprint_snapshot(text, timestamptz, jsonb) TO hub;

-- Failed source reads still replace reader proofs. Order those changes independently.
ALTER TABLE sync.jira_sprint_access ADD COLUMN readers_observed_at timestamptz;
CREATE FUNCTION sync.claim_jira_sprint_readers(p_site text, p_at timestamptz)
RETURNS boolean LANGUAGE plpgsql SECURITY DEFINER SET search_path TO 'pg_catalog', 'pg_temp' AS $$
BEGIN
    IF NOT graph.jira_sprint_source() OR NOT graph.scope_ready() THEN
        RAISE EXCEPTION 'Jira sprint source is not authorized' USING ERRCODE = '42501';
    END IF;
    UPDATE sync.jira_sprint_access SET readers_observed_at = p_at
    WHERE account = public.instance_account() AND site = p_site AND circle IS NOT NULL
      AND (readers_observed_at IS NULL OR readers_observed_at < p_at);
    RETURN FOUND;
END
$$;
REVOKE ALL ON FUNCTION sync.claim_jira_sprint_readers(text, timestamptz) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION sync.claim_jira_sprint_readers(text, timestamptz) TO hub;

CREATE FUNCTION sync.jira_sprint_known_issues(p_site text)
RETURNS text[] LANGUAGE sql STABLE SECURITY DEFINER SET search_path TO 'pg_catalog', 'pg_temp' AS $$
    SELECT coalesce(array_agg(issue_id ORDER BY issue_id),'{}'::text[])
    FROM sync.jira_sprint_issue
    WHERE account = public.instance_account() AND site = p_site AND graph.jira_sprint_source()
$$;
REVOKE ALL ON FUNCTION sync.jira_sprint_known_issues(text) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION sync.jira_sprint_known_issues(text) TO hub;

CREATE POLICY jira_sprint_project_membership ON graph.edge AS RESTRICTIVE FOR SELECT TO hub
USING (
    (src_kind,rel,dst_kind) <> ('project','participates_in_sprint','jira_sprint')
    OR EXISTS (
        SELECT FROM graph.node project
        JOIN graph.node sprint ON (sprint.account,sprint.id) = (edge.account,edge.dst)
        JOIN sync.jira_sprint_member m ON (m.account,m.site || '/' || m.sprint_id,m.project)
            = (sprint.account,sprint.key,project.key)
        WHERE (project.account,project.id) = (edge.account,edge.src) AND m.last_observed_at IS NULL
    )
);

-- The outbox stores endpoints. Membership events can use the stable Jira issue
-- pairing retained after a ticket moves, but still require current issue access.
CREATE FUNCTION graph.jira_sprint_event_visible(p_account text, p_src bigint, p_dst bigint)
RETURNS boolean LANGUAGE sql STABLE SECURITY DEFINER SET search_path TO 'pg_catalog', 'pg_temp' AS $$
    SELECT coalesce((
        SELECT CASE WHEN dst.kind <> 'jira_sprint' OR src.kind NOT IN ('ticket','project') THEN true ELSE
            graph.node_readable(src.account,src.kind,src.id,src.key,src.circle_labels)
            AND graph.node_readable(dst.account,dst.kind,dst.id,dst.key,dst.circle_labels)
            AND graph.jira_sprint_reader(p_account,split_part(dst.key,'/',1),NULL,split_part(dst.key,'/',2)::bigint,NULL)
            AND CASE src.kind
                WHEN 'ticket' THEN EXISTS (
                    SELECT FROM graph.ticket t JOIN sync.jira_sprint_issue i USING (account,ticket_seq)
                    WHERE (t.account,t.node_id,i.site) = (p_account,src.id,split_part(dst.key,'/',1))
                      AND graph.jira_sprint_proven(i.site,'issue',i.issue_id)
                )
                ELSE EXISTS (
                    SELECT FROM sync.jira_sprint_member m
                    WHERE (m.account,m.site || '/' || m.sprint_id,m.project) = (p_account,dst.key,src.key)
                      AND graph.jira_sprint_proven(m.site,'issue',m.issue_id)
                )
            END
        END
        FROM graph.node src JOIN graph.node dst ON (dst.account,dst.id) = (src.account,p_dst)
        WHERE (src.account,src.id) = (p_account,p_src)
    ), false)
$$;
REVOKE ALL ON FUNCTION graph.jira_sprint_event_visible(text, bigint, bigint) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION graph.jira_sprint_event_visible(text, bigint, bigint) TO hub;
ALTER POLICY jira_sprint_event_read ON graph.event
    USING (kind <> 'edge' OR graph.jira_sprint_event_visible(account,node_id,other_node_id));
