ALTER TABLE graph.meeting_occurrence
    ADD CONSTRAINT meeting_occurrence_account_node UNIQUE (account, node_id);

ALTER TABLE graph.node
    ADD COLUMN meeting_parent_id bigint,
    ADD CONSTRAINT node_meeting_parent_fkey FOREIGN KEY (account, meeting_parent_id)
        REFERENCES graph.meeting_occurrence (account, node_id),
    ADD CONSTRAINT node_meeting_child_kind CHECK (
        meeting_parent_id IS NULL OR kind IN ('meeting_action', 'meeting_decision', 'meeting_proposal', 'document')
    );

CREATE TABLE graph.meeting_knowledge_grant (
    account text DEFAULT public.instance_account() NOT NULL,
    series text NOT NULL,
    occurrence text NOT NULL,
    person text NOT NULL,
    PRIMARY KEY (account, series, occurrence, person),
    FOREIGN KEY (account, series, occurrence) REFERENCES graph.meeting_occurrence ON DELETE CASCADE,
    FOREIGN KEY (account, person) REFERENCES graph.person (account, handle)
);

REVOKE ALL ON graph.meeting_knowledge_grant FROM PUBLIC, hub;

CREATE FUNCTION graph.replace_meeting_knowledge_grants(p_grants jsonb) RETURNS void
    LANGUAGE plpgsql SECURITY DEFINER SET search_path TO 'pg_catalog', 'pg_temp' AS $$
DECLARE
    v_account text := public.instance_account();
BEGIN
    IF current_setting('hub.actor', true) IS DISTINCT FROM 'meeting-knowledge-grants'
       OR current_setting('hub.actor_kind', true) IS DISTINCT FROM 'seed' THEN
        RAISE EXCEPTION 'meeting knowledge grants require the installation seed' USING ERRCODE = '42501';
    END IF;
    IF jsonb_typeof(p_grants) IS DISTINCT FROM 'array' THEN
        RAISE EXCEPTION 'meeting knowledge grants must be an array' USING ERRCODE = '22023';
    END IF;
    IF jsonb_array_length(p_grants) > 500 OR EXISTS (
        SELECT FROM jsonb_array_elements(p_grants) as g(value)
        WHERE CASE WHEN jsonb_typeof(value) = 'object' THEN
            (value - ARRAY['series', 'occurrence', 'person']) <> '{}'::jsonb
            OR jsonb_typeof(value->'series') IS DISTINCT FROM 'string'
            OR jsonb_typeof(value->'occurrence') IS DISTINCT FROM 'string'
            OR jsonb_typeof(value->'person') IS DISTINCT FROM 'string'
        ELSE true END
    ) THEN
        RAISE EXCEPTION 'invalid meeting knowledge grants' USING ERRCODE = '22023';
    END IF;
    IF graph.scoped() AND jsonb_array_length(p_grants) <> 0 THEN
        RAISE EXCEPTION 'meeting knowledge grants require an unscoped installation' USING ERRCODE = '42501';
    END IF;

    PERFORM graph.lock_meeting_series_write();
    IF EXISTS (
        SELECT FROM jsonb_to_recordset(p_grants) g(series text, occurrence text, person text)
        GROUP BY g.series, g.occurrence, g.person HAVING count(*) > 1
    ) THEN
        RAISE EXCEPTION 'duplicate meeting knowledge grants' USING ERRCODE = '22023';
    END IF;
    WITH desired AS MATERIALIZED (
        SELECT v_account AS account, g.* FROM jsonb_to_recordset(p_grants) g(series text, occurrence text, person text)
    ), removed AS (
        DELETE FROM graph.meeting_knowledge_grant old WHERE old.account = v_account AND NOT EXISTS (
            SELECT FROM desired g WHERE (g.account, g.series, g.occurrence, g.person) =
                                         (old.account, old.series, old.occurrence, old.person)
        )
    )
    INSERT INTO graph.meeting_knowledge_grant (account, series, occurrence, person)
    SELECT account, series, occurrence, person FROM desired ON CONFLICT DO NOTHING;
END;
$$;

CREATE FUNCTION graph.meeting_knowledge_readable(p_account text, p_parent bigint) RETURNS boolean
    LANGUAGE sql STABLE SECURITY DEFINER SET search_path TO 'pg_catalog', 'pg_temp' AS $$
    SELECT EXISTS (
        SELECT FROM graph.meeting_occurrence o
        JOIN graph.node n ON (n.account, n.id) = (o.account, o.node_id)
        WHERE (o.account, o.node_id) = (p_account, p_parent) AND n.retired_at IS NULL
          AND graph.node_readable(n.account, n.kind, n.id, n.key, n.circle_labels)
    )
$$;

CREATE FUNCTION graph.meeting_knowledge_authorized(p_account text, p_parent bigint) RETURNS boolean
    LANGUAGE sql STABLE SECURITY DEFINER SET search_path TO 'pg_catalog', 'pg_temp' AS $$
    SELECT NOT graph.scoped() AND graph.meeting_reader() IS NOT NULL
      AND graph.meeting_knowledge_readable(p_account, p_parent)
      AND EXISTS (
          SELECT FROM graph.meeting_occurrence o
          JOIN graph.meeting_series s USING (account, series)
          WHERE (o.account, o.node_id) = (p_account, p_parent)
            AND s.binding IS NOT NULL
            AND (graph.meeting_series_access(o.account, o.series, true) OR EXISTS (
                SELECT FROM graph.meeting_knowledge_grant g
                JOIN graph.person p ON (p.account, p.handle) = (g.account, g.person)
                JOIN graph.node pn ON (pn.account, pn.id) = (p.account, p.node_id)
                JOIN graph.person_login l ON (l.account, l.handle) = (p.account, p.handle)
                WHERE (g.account, g.series, g.occurrence) = (o.account, o.series, o.occurrence)
                  AND NOT p.is_agent AND pn.retired_at IS NULL AND l.retired_at IS NULL
                  AND l.user_id = graph.meeting_reader() AND l.user_id = ANY(s.readers)
            ))
      )
$$;

CREATE FUNCTION graph.meeting_knowledge_writable(p_account text, p_parent bigint) RETURNS boolean
    LANGUAGE sql STABLE SET search_path TO 'pg_catalog', 'pg_temp' AS $$
    SELECT current_setting('factory.meeting_knowledge_write', true) IS NOT DISTINCT FROM 'on'
      AND graph.meeting_knowledge_authorized(p_account, p_parent)
$$;

CREATE FUNCTION graph.meeting_knowledge_edge_writable(p_account text, p_src bigint, p_dst bigint) RETURNS boolean
    LANGUAGE sql STABLE SECURITY DEFINER SET search_path TO 'pg_catalog', 'pg_temp' AS $$
    SELECT NOT EXISTS (
        SELECT FROM graph.node n
        LEFT JOIN graph.meeting_occurrence o ON (o.account, o.node_id) = (n.account, n.id)
        WHERE n.account = p_account AND n.id IN (p_src, p_dst)
          AND coalesce(n.meeting_parent_id, o.node_id) IS NOT NULL
          AND NOT graph.meeting_knowledge_writable(n.account, coalesce(n.meeting_parent_id, o.node_id))
    )
$$;

CREATE FUNCTION graph.meeting_knowledge_cue_hash(p_cue jsonb) RETURNS text
    LANGUAGE sql IMMUTABLE STRICT SET search_path TO 'pg_catalog', 'pg_temp' AS $$
    SELECT encode(sha256(convert_to(jsonb_build_array(
        p_cue->'start_ms', p_cue->'end_ms', p_cue->'text', p_cue->>'speaker'
    )::text, 'UTF8')), 'hex')
$$;

CREATE FUNCTION graph.meeting_knowledge_evidence_current(p_account text, p_parent bigint, p_properties jsonb)
    RETURNS boolean LANGUAGE sql STABLE SET search_path TO 'pg_catalog', 'pg_temp' AS $$
    SELECT EXISTS (
        SELECT FROM graph.meeting_occurrence o JOIN graph.meeting_capture c USING (account, series, occurrence)
        JOIN graph.node n ON (n.account, n.id) = (c.account, c.node_id)
        WHERE (o.account, o.node_id) = (p_account, p_parent)
          AND c.external_id = p_properties->>'source_capture_id' AND c.private_owner IS NULL AND n.retired_at IS NULL
          AND graph.meeting_knowledge_cue_hash(c.segments -> CASE
              WHEN p_properties->>'source_segment_index' ~ '^[0-9]{1,5}$'
              THEN (p_properties->>'source_segment_index')::integer END) = p_properties->>'source_cue_sha256'
    )
$$;

CREATE FUNCTION graph.guard_meeting_parent() RETURNS trigger
    LANGUAGE plpgsql SET search_path TO 'pg_catalog', 'pg_temp' AS $$
BEGIN
    IF NEW.meeting_parent_id IS DISTINCT FROM OLD.meeting_parent_id THEN
        RAISE EXCEPTION 'meeting parent is immutable' USING ERRCODE = '23514';
    END IF;
    RETURN NEW;
END;
$$;

CREATE TRIGGER guard_meeting_parent BEFORE UPDATE OF meeting_parent_id ON graph.node
FOR EACH ROW EXECUTE FUNCTION graph.guard_meeting_parent();

REVOKE ALL ON FUNCTION graph.replace_meeting_knowledge_grants(jsonb), graph.meeting_knowledge_readable(text, bigint),
    graph.meeting_knowledge_authorized(text, bigint),
    graph.meeting_knowledge_writable(text, bigint), graph.meeting_knowledge_edge_writable(text, bigint, bigint),
    graph.meeting_knowledge_cue_hash(jsonb), graph.meeting_knowledge_evidence_current(text, bigint, jsonb),
    graph.guard_meeting_parent() FROM PUBLIC;
GRANT EXECUTE ON FUNCTION graph.replace_meeting_knowledge_grants(jsonb), graph.meeting_knowledge_readable(text, bigint),
    graph.meeting_knowledge_authorized(text, bigint),
    graph.meeting_knowledge_writable(text, bigint), graph.meeting_knowledge_edge_writable(text, bigint, bigint),
    graph.meeting_knowledge_cue_hash(jsonb), graph.meeting_knowledge_evidence_current(text, bigint, jsonb) TO hub;

CREATE POLICY meeting_child_read ON graph.node AS RESTRICTIVE FOR SELECT TO hub
USING (meeting_parent_id IS NULL OR graph.meeting_knowledge_readable(account, meeting_parent_id));

CREATE POLICY meeting_child_create ON graph.node AS RESTRICTIVE FOR INSERT TO hub
WITH CHECK (CASE WHEN meeting_parent_id IS NULL THEN kind NOT IN ('meeting_action', 'meeting_decision', 'meeting_proposal')
            ELSE graph.meeting_knowledge_writable(account, meeting_parent_id) END);

CREATE POLICY meeting_child_update ON graph.node AS RESTRICTIVE FOR UPDATE TO hub
USING (meeting_parent_id IS NULL OR graph.meeting_knowledge_writable(account, meeting_parent_id))
WITH CHECK (meeting_parent_id IS NULL OR graph.meeting_knowledge_writable(account, meeting_parent_id));

CREATE POLICY meeting_child_delete ON graph.node AS RESTRICTIVE FOR DELETE TO hub
USING (meeting_parent_id IS NULL OR graph.meeting_knowledge_writable(account, meeting_parent_id));

CREATE POLICY meeting_knowledge_edge_create ON graph.edge AS RESTRICTIVE FOR INSERT TO hub
WITH CHECK (graph.meeting_knowledge_edge_writable(account, src, dst));

CREATE POLICY meeting_knowledge_edge_update ON graph.edge AS RESTRICTIVE FOR UPDATE TO hub
USING (graph.meeting_knowledge_edge_writable(account, src, dst))
WITH CHECK (graph.meeting_knowledge_edge_writable(account, src, dst));

CREATE POLICY meeting_knowledge_edge_delete ON graph.edge AS RESTRICTIVE FOR DELETE TO hub
USING (graph.meeting_knowledge_edge_writable(account, src, dst));

CREATE POLICY meeting_knowledge_ticket_create ON graph.meeting_ticket FOR INSERT TO hub
WITH CHECK (
    private_owner IS NULL
    AND graph.meeting_evidence_access(account, series, occurrence, capture_id, ticket_seq, false)
    AND EXISTS (
        SELECT FROM graph.meeting_occurrence o
        WHERE (o.account, o.series, o.occurrence) = (meeting_ticket.account, meeting_ticket.series, meeting_ticket.occurrence)
          AND graph.meeting_knowledge_writable(o.account, o.node_id)
    )
);
