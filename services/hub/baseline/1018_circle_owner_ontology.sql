ALTER TABLE graph.circle_member ADD COLUMN is_owner boolean NOT NULL DEFAULT false;

CREATE OR REPLACE FUNCTION graph.ontology_edit_scopes() RETURNS jsonb
    LANGUAGE sql STABLE SECURITY DEFINER SET search_path TO 'pg_catalog', 'pg_temp' AS $$
    SELECT CASE
        WHEN current_setting('hub.actor_kind', true) IS NULL
          OR current_setting('hub.actor_kind', true) NOT IN ('human', 'agent') THEN '[]'::jsonb
        WHEN NOT EXISTS (SELECT FROM graph.circle) THEN coalesce((
            SELECT jsonb_build_array(jsonb_build_object('circle', NULL, 'namespace', NULL, 'revision', r.revision))
            FROM graph.ontology_revision r JOIN graph.ontology_admin a ON a.principal = current_setting('hub.actor', true)
            WHERE r.singleton
        ), '[]'::jsonb)
        ELSE coalesce((
            SELECT jsonb_agg(jsonb_build_object('circle', c.circle, 'namespace', c.namespace, 'revision', c.revision) ORDER BY c.circle)
            FROM graph.circle_ontology c JOIN graph.circle_member m USING (circle)
            WHERE m.principal = current_setting('hub.actor', true) AND (m.can_schema OR m.is_owner)
                AND (current_setting('hub.actor_kind', true) = 'human' OR m.agent_read)
                AND c.circle = ANY(graph.visible_circles())
        ), '[]'::jsonb)
    END
$$;

CREATE OR REPLACE FUNCTION graph.apply_ontology(p_scope text, p_expected_revision integer, p_definitions jsonb) RETURNS jsonb
    LANGUAGE plpgsql SECURITY DEFINER SET search_path TO 'pg_catalog', 'pg_temp' AS $$
DECLARE
    v_actor text := current_setting('hub.actor', true);
    v_actor_kind text := current_setting('hub.actor_kind', true);
    v_account text;
    v_revision integer;
    v_prefix text;
    v_labels text[];
    v_sections text[] := ARRAY['nodeKinds', 'edgeTypes', 'properties'];
    v_section text;
    v_entry jsonb;
    v_kind text;
    v_rel text;
    v_src text;
    v_dst text;
    v_key text;
    v_required boolean;
    v_descriptor jsonb;
    v_old graph.property_definition;
    v_new_kinds text[] := '{}';
    v_new_shapes text[] := '{}';
    v_added integer := 0;
    v_label_pattern constant text := '^[a-z][a-z_]{1,39}$';
    v_private_kinds constant text[] := ARRAY['meeting_series', 'meeting', 'transcript'];
BEGIN
    IF v_actor IS NULL OR v_actor !~ '^user:[A-Za-z0-9_-]{1,128}$'
        OR v_actor_kind IS NULL OR v_actor_kind NOT IN ('human', 'agent')
    THEN
        RAISE EXCEPTION 'ontology scope is not writable' USING ERRCODE = 'GRDEN';
    END IF;
    IF current_setting('transaction_isolation') <> 'read committed'
        OR p_expected_revision IS NULL OR p_expected_revision < 0 OR jsonb_typeof(p_definitions) IS DISTINCT FROM 'object'
    THEN
        RAISE EXCEPTION 'invalid ontology declaration or revision' USING ERRCODE = '22023';
    END IF;

    IF NOT EXISTS (
        SELECT FROM jsonb_array_elements(graph.ontology_edit_scopes()) s(entry)
        WHERE (s.entry ->> 'circle') IS NOT DISTINCT FROM p_scope
    ) THEN
        RAISE EXCEPTION 'ontology scope is not writable' USING ERRCODE = 'GRDEN';
    END IF;
    -- Names are shared between scopes. Recheck the grant with row locks after taking the name lock.
    PERFORM pg_advisory_xact_lock(hashtextextended('graph.ontology.names', 0));
    IF p_scope IS NULL THEN
        -- Keep a global declaration from racing the initial setup of circles.
        LOCK TABLE graph.circle IN SHARE MODE;
        IF NOT EXISTS (SELECT FROM graph.circle) THEN
            PERFORM FROM graph.ontology_admin WHERE principal = v_actor FOR SHARE;
            IF FOUND THEN
                SELECT revision INTO v_revision FROM graph.ontology_revision WHERE singleton FOR UPDATE;
            END IF;
        END IF;
    ELSE
        -- Membership and topology must stay valid through the declaration commit.
        LOCK TABLE graph.circle_parent IN SHARE MODE;
        SELECT c.revision, c.namespace || '_' INTO v_revision, v_prefix
        FROM graph.circle_ontology c JOIN graph.circle_member m USING (circle)
        WHERE c.circle = p_scope AND m.principal = v_actor AND (m.can_schema OR m.is_owner)
            AND (v_actor_kind = 'human' OR m.agent_read) AND c.circle = ANY(graph.visible_circles())
        FOR UPDATE OF c FOR SHARE OF m;
        v_labels := ARRAY[p_scope];
    END IF;
    IF v_revision IS NULL THEN
        RAISE EXCEPTION 'ontology scope is not writable' USING ERRCODE = 'GRDEN';
    END IF;

    IF p_definitions - v_sections <> '{}'::jsonb THEN
        RAISE EXCEPTION 'unknown ontology declaration section' USING ERRCODE = '22023';
    END IF;
    FOREACH v_section IN ARRAY v_sections LOOP
        IF p_definitions ? v_section THEN
            IF jsonb_typeof(p_definitions -> v_section) <> 'array' THEN
                RAISE EXCEPTION 'ontology declaration sections must be arrays' USING ERRCODE = '22023';
            END IF;
            IF jsonb_array_length(p_definitions -> v_section) > 100 THEN
                RAISE EXCEPTION 'ontology declaration section has more than 100 definitions' USING ERRCODE = '22023';
            END IF;
        END IF;
    END LOOP;
    v_account := public.instance_account();

    FOR v_entry IN SELECT value FROM jsonb_array_elements(p_definitions -> 'nodeKinds') LOOP
        v_kind := v_entry ->> 'label';
        IF NOT graph.valid_ontology_entry(v_entry, ARRAY['label']) OR v_kind !~ v_label_pattern THEN
            RAISE EXCEPTION 'invalid ontology node definition' USING ERRCODE = '22023';
        END IF;
        IF p_scope IS NOT NULL AND (NOT starts_with(v_kind, v_prefix) OR v_kind = v_prefix) THEN
            RAISE EXCEPTION 'ontology definition is outside the editable namespace' USING ERRCODE = 'GRDEN';
        END IF;
        INSERT INTO graph.node_kind (account, kind, circle_labels, writer_circle)
        VALUES (v_account, v_kind, v_labels, p_scope) ON CONFLICT DO NOTHING;
        IF FOUND THEN
            IF graph.ontology_type_name_conflicts(v_account, v_kind, NULL, NULL, NULL) THEN
                RAISE EXCEPTION 'ontology definition conflicts with the catalog' USING ERRCODE = 'GRCFL';
            END IF;
            IF p_scope IS NOT NULL THEN
                -- Data still requires a human with a separate circle write grant.
                INSERT INTO graph.node_write_policy (account, kind) VALUES (v_account, v_kind);
            END IF;
            v_new_kinds := array_append(v_new_kinds, v_kind);
            v_added := v_added + 1;
        ELSIF NOT EXISTS (
            SELECT FROM graph.node_kind n WHERE (n.account, n.kind) = (v_account, v_kind)
                AND (n.circle_labels, n.writer_circle) IS NOT DISTINCT FROM (v_labels, p_scope)
        ) THEN
            RAISE EXCEPTION 'ontology node definition conflicts with the catalog' USING ERRCODE = 'GRCFL';
        END IF;
    END LOOP;

    FOR v_entry IN SELECT value FROM jsonb_array_elements(p_definitions -> 'edgeTypes') LOOP
        v_rel := v_entry ->> 'label';
        v_src := v_entry ->> 'from';
        v_dst := v_entry ->> 'to';
        IF NOT graph.valid_ontology_entry(v_entry, ARRAY['label','from','to'])
            OR v_rel !~ v_label_pattern OR v_src !~ v_label_pattern OR v_dst !~ v_label_pattern
        THEN
            RAISE EXCEPTION 'invalid ontology edge definition' USING ERRCODE = '22023';
        END IF;
        IF p_scope IS NOT NULL AND (NOT starts_with(v_rel, v_prefix) OR v_rel = v_prefix) THEN
            RAISE EXCEPTION 'ontology definition is outside the editable namespace' USING ERRCODE = 'GRDEN';
        END IF;
        IF NOT EXISTS (
            SELECT FROM graph.node_kind src JOIN graph.node_kind dst USING (account)
            WHERE (src.account, src.kind, dst.kind) = (v_account, v_src, v_dst)
                AND (p_scope IS NULL OR (graph.label_covers(v_labels, src.circle_labels) AND graph.label_covers(v_labels, dst.circle_labels)))
        ) THEN
            RAISE EXCEPTION 'ontology edge endpoint is not available in this scope' USING ERRCODE = '22023';
        END IF;
        IF EXISTS (SELECT FROM graph.rel_shape WHERE account = 'template' AND rel = v_rel)
            AND NOT EXISTS (SELECT FROM graph.rel_shape WHERE (account, rel, src_kind, dst_kind) = (v_account, v_rel, v_src, v_dst))
        THEN
            RAISE EXCEPTION 'ontology edge label is reserved by the installation' USING ERRCODE = '22023';
        END IF;
        INSERT INTO graph.rel_shape (account, rel, src_kind, dst_kind, circle_labels, writer_circle)
        VALUES (v_account, v_rel, v_src, v_dst, v_labels, p_scope) ON CONFLICT DO NOTHING;
        IF FOUND THEN
            IF graph.ontology_type_name_conflicts(v_account, NULL, v_rel, v_src, v_dst) THEN
                RAISE EXCEPTION 'ontology definition conflicts with the catalog' USING ERRCODE = 'GRCFL';
            END IF;
            v_new_shapes := array_append(v_new_shapes, concat_ws('/', v_rel, v_src, v_dst));
            v_added := v_added + 1;
        ELSIF NOT EXISTS (
            SELECT FROM graph.rel_shape s WHERE (s.account, s.rel, s.src_kind, s.dst_kind) = (v_account, v_rel, v_src, v_dst)
                AND (s.circle_labels, s.writer_circle) IS NOT DISTINCT FROM (v_labels, p_scope)
                AND NOT (s.single OR s.acyclic OR s.needs_confirm)
        ) THEN
            RAISE EXCEPTION 'ontology edge definition conflicts with the catalog' USING ERRCODE = 'GRCFL';
        END IF;
    END LOOP;

    FOR v_entry IN SELECT value FROM jsonb_array_elements(p_definitions -> 'properties') LOOP
        v_kind := v_entry ->> 'nodeKind';
        v_rel := v_entry ->> 'edgeType';
        v_src := v_entry ->> 'from';
        v_dst := v_entry ->> 'to';
        v_key := v_entry ->> 'key';
        IF NOT (graph.valid_ontology_entry(v_entry, ARRAY['nodeKind','key','type'], ARRAY['required'])
            OR graph.valid_ontology_entry(v_entry, ARRAY['edgeType','from','to','key','type'], ARRAY['required']))
            OR v_key !~ '^[A-Za-z][A-Za-z0-9_]{0,99}$'
            OR (v_entry ? 'required' AND jsonb_typeof(v_entry -> 'required') <> 'boolean')
        THEN
            RAISE EXCEPTION 'invalid ontology property definition' USING ERRCODE = '22023';
        END IF;
        IF ARRAY[v_kind,v_src,v_dst] && v_private_kinds THEN
            RAISE EXCEPTION 'meeting property types are owned by the installation' USING ERRCODE = '22023';
        END IF;
        IF p_scope IS NOT NULL AND NOT starts_with(coalesce(v_kind, v_rel), v_prefix) THEN
            RAISE EXCEPTION 'property target is outside the editable namespace' USING ERRCODE = 'GRDEN';
        END IF;
        IF NOT (CASE WHEN v_kind IS NOT NULL THEN EXISTS (
            SELECT FROM graph.node_kind n WHERE (n.account, n.kind) = (v_account, v_kind)
                AND (p_scope IS NULL OR (n.circle_labels, n.writer_circle) IS NOT DISTINCT FROM (v_labels, p_scope))
        ) ELSE EXISTS (
            SELECT FROM graph.rel_shape s WHERE (s.account, s.rel, s.src_kind, s.dst_kind) = (v_account, v_rel, v_src, v_dst)
                AND (p_scope IS NULL OR (s.circle_labels, s.writer_circle) IS NOT DISTINCT FROM (v_labels, p_scope))
        ) END) THEN
            RAISE EXCEPTION 'ontology property target is not available in this scope' USING ERRCODE = '22023';
        END IF;
        v_required := coalesce((v_entry ->> 'required')::boolean, false);
        v_descriptor := jsonb_build_object('type', v_entry ->> 'type', 'required', v_required);
        SELECT d.* INTO v_old FROM graph.property_definition d
        WHERE (d.account, d.node_kind, d.rel, d.src_kind, d.dst_kind, d.key) IS NOT DISTINCT FROM
            (v_account, v_kind, v_rel, v_src, v_dst, v_key);
        IF FOUND THEN
            IF (v_old.circle_labels, v_old.writer_circle) IS DISTINCT FROM (v_labels, p_scope)
                OR (p_scope IS NOT NULL AND NOT v_old.delegated)
                OR (v_old.descriptor || jsonb_build_object('required', coalesce(v_old.descriptor -> 'required', 'false'::jsonb))) <> v_descriptor
            THEN
                RAISE EXCEPTION 'ontology property definition conflicts with the catalog' USING ERRCODE = 'GRCFL';
            END IF;
        ELSE
            IF v_required AND NOT (coalesce(v_kind = ANY(v_new_kinds), false)
                OR concat_ws('/', v_rel, v_src, v_dst) = ANY(v_new_shapes))
            THEN
                RAISE EXCEPTION 'a new required property must belong to a target added in the same declaration' USING ERRCODE = '22023';
            END IF;
            INSERT INTO graph.property_definition
                (account, node_kind, rel, src_kind, dst_kind, key, descriptor, circle_labels, writer_circle, delegated)
            VALUES (v_account, v_kind, v_rel, v_src, v_dst, v_key, v_descriptor, v_labels, p_scope, p_scope IS NOT NULL);
            IF graph.ontology_field_name_conflicts(v_account, v_kind, v_rel, v_src, v_dst, v_key) THEN
                RAISE EXCEPTION 'ontology definition conflicts with the catalog' USING ERRCODE = 'GRCFL';
            END IF;
            v_added := v_added + 1;
        END IF;
    END LOOP;

    IF v_added > 0 THEN
        IF p_expected_revision <> v_revision THEN
            RAISE EXCEPTION 'ontology revision is stale' USING ERRCODE = 'GRCFL';
        END IF;
        v_revision := v_revision + 1;
        IF p_scope IS NULL THEN
            UPDATE graph.ontology_revision SET revision = v_revision WHERE singleton;
        ELSE
            UPDATE graph.circle_ontology SET revision = v_revision WHERE circle = p_scope;
        END IF;
        INSERT INTO graph.ontology_edit_audit (circle, revision, actor, actor_kind, actor_meta, definitions)
        VALUES (p_scope, v_revision, v_actor, v_actor_kind, nullif(current_setting('hub.actor_meta', true), '')::jsonb, p_definitions);
    END IF;
    RETURN jsonb_build_object('revision', v_revision, 'added', v_added);
EXCEPTION
    WHEN unique_violation THEN
        RAISE EXCEPTION 'ontology definition conflicts with the catalog' USING ERRCODE = 'GRCFL';
    WHEN SQLSTATE 'GPRVL' THEN
        RAISE EXCEPTION '%', SQLERRM USING ERRCODE = '22023';
END;
$$;
