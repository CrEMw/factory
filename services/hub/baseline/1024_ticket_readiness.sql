-- Installation-owned opt-in, independent from the imported lifecycle of individual tickets.
CREATE TABLE plan.readiness_policy (
    account text NOT NULL DEFAULT public.instance_account()
        CHECK (account ~ '^[a-z][a-z0-9-]{0,39}$'),
    project text CHECK (project ~ '^[a-z0-9][a-z0-9-]{0,39}$'),
    circle text REFERENCES graph.circle(id),
    CHECK (num_nonnulls(project, circle) = 1),
    UNIQUE NULLS NOT DISTINCT (account, project, circle)
);
REVOKE ALL ON plan.readiness_policy FROM PUBLIC, hub;

CREATE FUNCTION plan.replace_readiness_policies(p_policies jsonb) RETURNS void
    LANGUAGE plpgsql SECURITY DEFINER
    SET search_path TO 'pg_catalog', 'pg_temp' AS $$
DECLARE
    v_account text := public.instance_account();
BEGIN
    IF current_setting('hub.actor', true) IS DISTINCT FROM 'ticket-readiness'
       OR current_setting('hub.actor_kind', true) IS DISTINCT FROM 'seed' THEN
        RAISE EXCEPTION 'ticket readiness policy requires the installation seed' USING ERRCODE = '42501';
    END IF;
    IF jsonb_typeof(p_policies) IS DISTINCT FROM 'array' THEN
        RAISE EXCEPTION 'readiness policies must be an array' USING ERRCODE = '22023';
    END IF;
    IF jsonb_array_length(p_policies) > 500 OR EXISTS (
        SELECT FROM jsonb_array_elements(p_policies) p(value)
        WHERE NOT coalesce(CASE jsonb_typeof(value) WHEN 'object' THEN
            (value = jsonb_build_object('project', value->'project')
                AND jsonb_typeof(value->'project') = 'string'
                AND value->>'project' ~ '^[a-z0-9][a-z0-9-]{0,39}$')
            OR (value = jsonb_build_object('circle', value->'circle')
                AND jsonb_typeof(value->'circle') = 'string'
                AND EXISTS (SELECT FROM graph.circle c WHERE c.id = value->>'circle'))
            ELSE false END, false)
    ) OR EXISTS (
        SELECT FROM jsonb_array_elements(p_policies) p(value)
        GROUP BY value HAVING count(*) > 1
    ) THEN
        RAISE EXCEPTION 'invalid or duplicate ticket readiness policy' USING ERRCODE = '22023';
    END IF;

    PERFORM pg_advisory_xact_lock(193700, 174);
    DELETE FROM plan.readiness_policy p
    WHERE p.account = v_account AND NOT EXISTS (
        SELECT FROM jsonb_to_recordset(p_policies) new(project text, circle text)
        WHERE (p.project, p.circle) IS NOT DISTINCT FROM (new.project, new.circle)
    );
    INSERT INTO plan.readiness_policy (account, project, circle)
    SELECT v_account, p.project, p.circle
    FROM jsonb_to_recordset(p_policies) p(project text, circle text)
    ON CONFLICT DO NOTHING;
END
$$;
REVOKE ALL ON FUNCTION plan.replace_readiness_policies(jsonb) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION plan.replace_readiness_policies(jsonb) TO hub;

CREATE FUNCTION plan.evaluate_ticket_readiness(
    p_account text, p_ticket_seq bigint, p_check_visibility boolean
) RETURNS jsonb
    LANGUAGE plpgsql STABLE SECURITY DEFINER
    SET search_path TO 'pg_catalog', 'pg_temp' AS $$
DECLARE
    v_enforced boolean;
    v_node bigint;
    v_status text;
    v_created_at timestamptz;
    v_properties jsonb;
    v_criteria jsonb;
    v_evidence jsonb;
    v_has_criteria boolean;
    v_has_evidence boolean;
    v_estimate plan.ticket_estimate;
    v_base text[];
    v_planning text[];
    v_start text[];
    v_done text[];
    v_ccpm text[];
BEGIN
    IF p_account = public.instance_account() THEN
        SELECT n.id, t.status, t.created_at, n.properties, EXISTS (
            SELECT FROM plan.readiness_policy p WHERE p.account = p_account AND (
                p.project = t.project
                OR (graph.scoped() AND p.circle = graph.scope_writer(n.writer_circle))
                OR (NOT p_check_visibility AND EXISTS (
                    -- The journal stamps every project move in this transaction with the same timestamp.
                    SELECT FROM public.ticket_change c
                    WHERE (c.account, c.ticket_seq) = (p_account, p_ticket_seq)
                      AND c.field = 'project' AND c.at = now() AND c.old = to_jsonb(p.project)
                )))
        )
        INTO v_node, v_status, v_created_at, v_properties, v_enforced
        FROM public.tickets t
        JOIN graph.ticket g ON (g.account, g.ticket_seq) = (p_account, t.seq)
        JOIN graph.node n ON (n.account, n.id) = (g.account, g.node_id)
        WHERE t.seq = p_ticket_seq AND n.retired_at IS NULL
          AND (NOT p_check_visibility OR graph.node_readable(n.account, n.kind, n.id, n.key, n.circle_labels));
    END IF;
    IF v_enforced IS DISTINCT FROM true THEN
        RETURN '{"enforced":false,"planning_missing":[],"start_missing":[],"done_missing":[],"ccpm_missing":[]}'::jsonb;
    END IF;

    v_criteria := v_properties->'definition_of_done';
    v_evidence := v_properties->'definition_of_done_evidence';
    v_has_criteria := CASE jsonb_typeof(v_criteria) WHEN 'array' THEN
        jsonb_array_length(v_criteria) > 0 AND NOT EXISTS (
            SELECT FROM jsonb_array_elements(v_criteria) c(value)
            WHERE jsonb_typeof(value) <> 'string' OR value #>> '{}' !~ '[^[:space:]]'
        ) AND jsonb_array_length(v_criteria) = (
            SELECT count(DISTINCT btrim(value)) FROM jsonb_array_elements_text(v_criteria) c(value)
        )
        ELSE false
    END;
    v_has_evidence := CASE WHEN v_has_criteria AND jsonb_typeof(v_evidence) = 'object' THEN
        NOT EXISTS (
            SELECT FROM jsonb_array_elements_text(v_criteria) c(criterion)
            WHERE jsonb_typeof(v_evidence->criterion) IS DISTINCT FROM 'string'
               OR v_evidence->>criterion !~ '^(https?://|hub://|ci://)[^[:space:][:cntrl:]]+$'
        )
        ELSE false
    END;
    v_base := array_remove(ARRAY[
        CASE WHEN jsonb_typeof(v_properties->'intent') IS DISTINCT FROM 'string'
                   OR v_properties->>'intent' !~ '[^[:space:]]' THEN 'intent' END,
        CASE WHEN NOT v_has_criteria THEN 'definition_of_done' END
    ], NULL);
    SELECT * INTO v_estimate FROM plan.ticket_estimate e
    WHERE (e.account, e.ticket_seq) = (p_account, p_ticket_seq) AND e.valid_to IS NULL;
    v_planning := v_base || array_remove(ARRAY[
        CASE WHEN v_properties->'dependencies_declared' IS DISTINCT FROM 'true'::jsonb THEN 'dependencies_declared' END,
        CASE WHEN NOT EXISTS (
            SELECT FROM plan.ticket_wsjf w
            WHERE (w.account, w.ticket_seq) = (p_account, p_ticket_seq) AND w.valid_to IS NULL
        ) THEN 'cost_of_delay' END,
        CASE WHEN coalesce(v_estimate.effort_sp, 0) <= 0 THEN 'story_points' END
    ], NULL);
    v_start := v_planning || array_remove(ARRAY[
        CASE WHEN EXISTS (
            SELECT FROM graph.edge e
            JOIN graph.ticket g ON (g.account, g.node_id) = (e.account, e.src)
            JOIN public.tickets t ON t.seq = g.ticket_seq
            WHERE (e.account, e.dst) = (p_account, v_node)
              AND e.rel IN ('blocks', 'part_of') AND e.state = 'confirmed' AND e.valid_to IS NULL
              AND t.status IN ('open', 'doing')
        ) THEN 'unfinished_predecessor' END,
        CASE WHEN EXISTS (
            SELECT FROM graph.edge e WHERE (e.account, e.src) = (p_account, v_node)
              AND e.rel = 'duplicates' AND e.state = 'confirmed' AND e.valid_to IS NULL
        ) THEN 'duplicate' END,
        CASE WHEN v_estimate.start_not_before > (now() AT TIME ZONE public.instance_timezone())::date
            THEN 'start_not_before' END
    ], NULL);
    v_done := v_base || CASE WHEN v_has_evidence THEN '{}'::text[] ELSE ARRAY['definition_of_done_evidence'] END;
    v_ccpm := v_planning || array_remove(ARRAY[
        CASE WHEN NOT EXISTS (
            SELECT FROM graph.edge e
            JOIN graph.person p ON (p.account, p.node_id) = (e.account, e.dst)
            JOIN graph.node n ON (n.account, n.id) = (p.account, p.node_id)
            WHERE (e.account, e.src) = (p_account, v_node) AND e.rel = 'assigned_to'
              AND e.state = 'confirmed' AND e.valid_to IS NULL AND n.retired_at IS NULL
        ) THEN 'assignee' END,
        CASE WHEN v_status = 'open' AND coalesce(v_estimate.aggressive_hd, 0) <= 0 THEN 'aggressive_hd'
             WHEN v_status = 'doing' AND (coalesce(v_estimate.remaining_hd, 0) <= 0
                 OR v_estimate.valid_from < coalesce((
                    SELECT c.at FROM public.ticket_change c
                    WHERE (c.account, c.ticket_seq) = (p_account, p_ticket_seq)
                      AND c.field = 'status' AND c.new = '"doing"'::jsonb
                    ORDER BY c.id DESC LIMIT 1
                 ), v_created_at)) THEN 'remaining_hd' END
    ], NULL);
    RETURN jsonb_build_object('enforced', true, 'planning_missing', v_planning,
        'start_missing', v_start, 'done_missing', v_done, 'ccpm_missing', v_ccpm);
END
$$;
REVOKE ALL ON FUNCTION plan.evaluate_ticket_readiness(text, bigint, boolean) FROM PUBLIC, hub;

CREATE FUNCTION plan.ticket_readiness(p_account text, p_ticket_seq bigint) RETURNS jsonb
    LANGUAGE sql STABLE SECURITY DEFINER
    SET search_path TO 'pg_catalog', 'pg_temp' AS $$
    SELECT plan.evaluate_ticket_readiness(p_account, p_ticket_seq, true)
$$;
REVOKE ALL ON FUNCTION plan.ticket_readiness(text, bigint) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION plan.ticket_readiness(text, bigint) TO hub;

CREATE FUNCTION plan.check_ticket_readiness() RETURNS trigger
    LANGUAGE plpgsql SECURITY DEFINER
    SET search_path TO 'pg_catalog', 'pg_temp' AS $$
DECLARE
    v_actor text := current_setting('hub.actor', true);
    v_kind text := current_setting('hub.actor_kind', true);
    v_missing jsonb;
BEGIN
    IF (v_kind, v_actor) IN (('seed', 'seed:tickets'), ('service:jira', 'jira'))
       OR NEW.status NOT IN ('doing', 'done')
       OR (TG_OP = 'UPDATE' AND NEW.status IS NOT DISTINCT FROM OLD.status)
       OR NOT EXISTS (SELECT FROM public.tickets t WHERE t.seq = NEW.seq AND t.status = NEW.status)
    THEN
        RETURN NULL;
    END IF;
    v_missing := plan.evaluate_ticket_readiness(public.instance_account(), NEW.seq, false)
        -> CASE NEW.status WHEN 'doing' THEN 'start_missing' ELSE 'done_missing' END;
    IF jsonb_array_length(v_missing) > 0 THEN
        RAISE EXCEPTION 'ticket does not meet readiness requirements'
            USING ERRCODE = 'P0R01', DETAIL = v_missing::text;
    END IF;
    RETURN NULL;
END
$$;
REVOKE ALL ON FUNCTION plan.check_ticket_readiness() FROM PUBLIC, hub;

-- Properties and assignments can be written after the ticket row in the same API transaction.
CREATE CONSTRAINT TRIGGER ticket_readiness
    AFTER INSERT OR UPDATE OF status ON public.tickets
    DEFERRABLE INITIALLY DEFERRED FOR EACH ROW
    EXECUTE FUNCTION plan.check_ticket_readiness();

-- Reserve generated GraphQL names without overwriting existing installation properties.
UPDATE graph.property_validation_epoch SET version = version + 1 WHERE singleton;

CREATE OR REPLACE FUNCTION graph.native_property_definition(d graph.property_definition) RETURNS jsonb
    LANGUAGE sql IMMUTABLE
    SET search_path TO 'pg_catalog', 'pg_temp' AS $$
    SELECT CASE
        WHEN d.node_kind = 'ticket' AND d.key IN ('code', 'summary', 'status') THEN '{"type":"string","required":true}'::jsonb
        WHEN d.node_kind = 'ticket' AND d.key = 'priority' THEN '{"type":"string","required":false}'::jsonb
        WHEN d.node_kind = 'ticket' AND d.key = 'wsjf' THEN '{"type":"integer","required":false}'::jsonb
        WHEN d.node_kind = 'ticket' AND d.key = 'readiness' THEN '{"type":"object","required":false}'::jsonb
        WHEN d.node_kind = 'meeting' AND d.key IN ('starts_at', 'ends_at')
            THEN jsonb_build_object('type', 'datetime', 'required', d.key = 'starts_at')
        WHEN (d.rel, d.src_kind, d.dst_kind) = ('discussed_in', 'ticket', 'meeting') AND d.key = 'capture_id'
            THEN '{"type":"string","required":true}'::jsonb
        WHEN (d.rel, d.src_kind, d.dst_kind) = ('discussed_in', 'ticket', 'meeting') AND d.key = 'segment_index'
            THEN '{"type":"integer","required":true}'::jsonb
    END
$$;

DO $$
DECLARE
    v record;
BEGIN
    FOR v IN SELECT *, graph.ontology_pascal_name(key) AS graphql_name FROM (VALUES
        ('intent', 'string', 'properties', 'Outcome and purpose, as text or a governing decision or specification link.'),
        ('definition_of_done', 'array', 'properties', 'Distinct verifiable completion criteria, expressed as text.'),
        ('dependencies_declared', 'boolean', 'properties', 'True once the confirmed incoming blocks edges have been reviewed.'),
        ('definition_of_done_evidence', 'object', 'properties', 'HTTP(S), hub:// or ci:// references keyed by the exact completion criteria they demonstrate.'),
        ('readiness', 'object', 'native', 'The installation policy and missing inputs for planning, starting, closing, and Critical Chain admission.')
    ) fields(key, type, storage, description)
    LOOP
        IF EXISTS (
            SELECT FROM graph.property_definition d JOIN graph.node_kind k ON (k.account,k.kind) = (d.account,d.node_kind)
            WHERE d.node_kind = 'ticket' AND graph.ontology_pascal_name(d.key) = v.graphql_name
              AND (d.key <> v.key OR v.storage = 'native'
                OR d.descriptor->>'type' IS DISTINCT FROM v.type
                OR coalesce(d.descriptor->>'storage', 'properties') <> v.storage
                OR graph.scope_labels(d.circle_labels) IS DISTINCT FROM graph.scope_labels(k.circle_labels)
                OR graph.scope_writer(d.writer_circle) IS DISTINCT FROM graph.scope_writer(k.writer_circle))
        ) THEN
            RAISE EXCEPTION 'ticket.% has an incompatible readiness descriptor or alias; reconcile the existing catalog before upgrading', v.key
                USING ERRCODE = 'GPRVL';
        END IF;
        IF EXISTS (
            SELECT FROM graph.node n CROSS JOIN LATERAL jsonb_each(n.properties) raw(key, value)
            WHERE n.kind = 'ticket' AND graph.ontology_pascal_name(raw.key) = v.graphql_name
              AND (raw.key <> v.key OR v.storage = 'native'
                OR (raw.value <> 'null'::jsonb AND jsonb_typeof(raw.value) <> v.type))
        ) THEN
            RAISE EXCEPTION 'ticket.% has an incompatible readiness value or alias; reconcile the existing ticket properties before upgrading', v.key
                USING ERRCODE = 'GPRVL';
        END IF;
        INSERT INTO graph.property_definition (account, node_kind, key, descriptor)
        SELECT account, kind, v.key, jsonb_build_object('type', v.type, 'required', false,
            'storage', v.storage, 'description', v.description)
        FROM graph.node_kind WHERE kind = 'ticket'
        ON CONFLICT DO NOTHING;
    END LOOP;
END
$$;
