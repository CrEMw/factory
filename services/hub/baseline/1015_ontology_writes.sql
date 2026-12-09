ALTER TABLE graph.circle_member ADD COLUMN can_schema boolean NOT NULL DEFAULT false;

CREATE TABLE graph.circle_ontology (
    circle text PRIMARY KEY REFERENCES graph.circle,
    namespace text NOT NULL UNIQUE CHECK (namespace ~ '^[a-z]{1,24}$'),
    revision integer NOT NULL DEFAULT 0 CHECK (revision >= 0)
);

REVOKE ALL ON graph.circle_ontology FROM PUBLIC, hub;

CREATE OR REPLACE FUNCTION graph.check_fact_scope() RETURNS trigger
    LANGUAGE plpgsql SECURITY DEFINER
    SET search_path TO 'pg_catalog', 'pg_temp'
    AS $$
DECLARE
    labels text[];
    writer text;
    a text[];
    b text[];
    writer_a text;
    writer_b text;
    global_edge boolean;
    root text := graph.scope_writer(NULL);
    native boolean := false;
    app_write boolean := session_user = 'hub' OR current_setting('role', true) = 'hub';
BEGIN
    IF root IS NULL THEN
        IF NEW.circle_labels IS NOT NULL OR NEW.writer_circle IS NOT NULL THEN
            RAISE EXCEPTION 'a home circle is required' USING ERRCODE = 'GRCIR';
        END IF;
        RETURN NEW;
    END IF;

    -- Table privileges keep catalog DML owner-only. graph.apply_ontology is the
    -- checked runtime entry point and still uses these scope and storage checks.

    IF TG_TABLE_NAME IN ('node', 'edge') AND TG_OP = 'UPDATE' THEN
        IF (NEW.circle_labels, NEW.writer_circle, NEW.scope_id)
            IS DISTINCT FROM (OLD.circle_labels, OLD.writer_circle, OLD.scope_id)
        THEN
            RAISE EXCEPTION 'fact scope is immutable' USING ERRCODE = 'GRCIR';
        END IF;
    END IF;

    IF TG_TABLE_NAME = 'node' THEN
        SELECT k.circle_labels, k.writer_circle INTO labels, writer
        FROM graph.node_kind k WHERE (k.account, k.kind) = (NEW.account, NEW.kind);
        IF TG_OP = 'INSERT' THEN
            NEW.circle_labels := coalesce(NEW.circle_labels, labels);
            NEW.writer_circle := coalesce(NEW.writer_circle, writer);
        END IF;
        SELECT EXISTS (SELECT 1 FROM graph.node_kind WHERE account = 'template' AND kind = NEW.kind) INTO native;
    ELSIF TG_TABLE_NAME = 'edge' THEN
        SELECT s.acyclic OR s.single, s.circle_labels, s.writer_circle INTO global_edge, labels, writer
        FROM graph.rel_shape s WHERE (s.account, s.rel, s.src_kind, s.dst_kind) =
            (NEW.account, NEW.rel, NEW.src_kind, NEW.dst_kind);
        -- The original cycle and single-edge rules traverse the whole account.
        IF app_write AND (global_edge OR NEW.rel IN ('assigned_to', 'part_of', 'duplicates', 'component_of')) THEN
            RAISE EXCEPTION 'fact is not writable' USING ERRCODE = 'GRDEN';
        END IF;
        IF TG_OP = 'INSERT' THEN
            SELECT n.circle_labels, graph.scope_writer(n.writer_circle) INTO a, writer_a
            FROM graph.node n WHERE (n.account, n.id) = (NEW.account, NEW.src);
            SELECT n.circle_labels, graph.scope_writer(n.writer_circle) INTO b, writer_b
            FROM graph.node n WHERE (n.account, n.id) = (NEW.account, NEW.dst);
            labels := ARRAY(SELECT DISTINCT value FROM unnest(
                graph.scope_labels(a) || graph.scope_labels(b) || graph.scope_labels(labels)
            ) scope(value) ORDER BY value);
            IF NEW.circle_labels IS NOT NULL AND NOT (NEW.circle_labels @> labels AND NEW.circle_labels <@ labels) THEN
                RAISE EXCEPTION 'edge scope must match its endpoints and type' USING ERRCODE = 'GRCIR';
            END IF;
            NEW.circle_labels := labels;
            NEW.writer_circle := coalesce(NEW.writer_circle, writer, CASE WHEN writer_a = writer_b THEN writer_a ELSE root END);
        END IF;
    ELSIF TG_TABLE_NAME = 'node_kind' THEN
        SELECT EXISTS (SELECT 1 FROM graph.node_kind WHERE account = 'template' AND kind = NEW.kind)
        INTO native;
    ELSIF TG_TABLE_NAME = 'rel_shape' THEN
        SELECT EXISTS (SELECT 1 FROM graph.rel_shape WHERE account = 'template'
            AND (rel, src_kind, dst_kind) = (NEW.rel, NEW.src_kind, NEW.dst_kind)) INTO native;
    ELSIF TG_TABLE_NAME = 'property_definition' THEN
        IF NEW.node_kind IS NOT NULL THEN
            SELECT k.circle_labels, k.writer_circle INTO labels, writer
            FROM graph.node_kind k WHERE (k.account, k.kind) = (NEW.account, NEW.node_kind);
        ELSE
            SELECT s.circle_labels, s.writer_circle INTO labels, writer
            FROM graph.rel_shape s WHERE (s.account, s.rel, s.src_kind, s.dst_kind) =
                (NEW.account, NEW.rel, NEW.src_kind, NEW.dst_kind);
        END IF;
        NEW.circle_labels := coalesce(NEW.circle_labels, labels);
        NEW.writer_circle := coalesce(NEW.writer_circle, writer);
        native := NEW.descriptor ->> 'storage' = 'native';
    END IF;

    IF cardinality(graph.scope_labels(NEW.circle_labels)) = 0
        OR EXISTS (
            SELECT 1 FROM unnest(graph.scope_labels(NEW.circle_labels)) scope(id)
            WHERE scope.id IS NULL OR NOT EXISTS (SELECT 1 FROM graph.circle c WHERE c.id = scope.id)
               OR NOT (root = ANY(graph.circle_ancestors(ARRAY[scope.id])))
        )
        OR NOT graph.label_covers(NEW.circle_labels, labels)
        OR NOT graph.label_covers(NEW.circle_labels, ARRAY[graph.scope_writer(NEW.writer_circle)])
        OR (native AND (NOT graph.label_covers(NULL, NEW.circle_labels) OR graph.scope_writer(NEW.writer_circle) <> root))
    THEN
        RAISE EXCEPTION 'invalid fact scope' USING ERRCODE = 'GRCIR';
    END IF;

    IF TG_TABLE_NAME IN ('node', 'edge') AND app_write
        AND NOT graph.writable(NEW.circle_labels, NEW.writer_circle)
    THEN
        RAISE EXCEPTION 'fact is not writable' USING ERRCODE = 'GRDEN';
    END IF;
    RETURN NEW;
END;
$$;

CREATE FUNCTION graph.ontology_schema_scopes() RETURNS jsonb
    LANGUAGE sql STABLE SECURITY DEFINER
    SET search_path TO 'pg_catalog', 'pg_temp'
    AS $$
    SELECT coalesce(jsonb_agg(jsonb_build_object(
        'circle', cfg.circle, 'namespace', cfg.namespace, 'revision', cfg.revision
    ) ORDER BY cfg.circle), '[]'::jsonb)
    FROM graph.circle_ontology cfg
    JOIN graph.circle c ON c.id = cfg.circle
    JOIN graph.circle_member m ON m.circle = cfg.circle
    WHERE NOT c.home AND m.can_schema AND m.principal = current_setting('hub.actor', true)
      AND cfg.circle = ANY(graph.visible_circles())
      AND (current_setting('hub.actor_kind', true) = 'human'
           OR (current_setting('hub.actor_kind', true) = 'agent' AND m.agent_read))
$$;

CREATE FUNCTION graph.apply_ontology(p_circle text, p_expected_revision integer, p_definitions jsonb) RETURNS integer
    LANGUAGE plpgsql SECURITY DEFINER
    SET search_path TO 'pg_catalog', 'pg_temp'
    AS $$
DECLARE
    v_account text;
    v_scope text[] := ARRAY[p_circle];
    v_revision integer;
    v_prefix text;
    v_section text;
    v_change jsonb;
    v_kind text;
    v_relation text;
    v_from text;
    v_to text;
    v_key text;
    v_descriptor jsonb;
    v_old graph.property_definition;
    v_changed boolean := false;
BEGIN
    -- Lock the direct grant and the editor's revision until the catalog transaction commits.
    SELECT cfg.revision, cfg.namespace || '_' INTO v_revision, v_prefix
    FROM graph.circle_ontology cfg
    JOIN graph.circle c ON c.id = cfg.circle
    JOIN graph.circle_member m ON m.circle = cfg.circle
    WHERE cfg.circle = p_circle AND NOT c.home AND m.can_schema
      AND m.principal = current_setting('hub.actor', true)
      AND cfg.circle = ANY(graph.visible_circles())
      AND (current_setting('hub.actor_kind', true) = 'human'
           OR (current_setting('hub.actor_kind', true) = 'agent' AND m.agent_read))
    FOR UPDATE OF cfg FOR SHARE OF m;
    IF NOT FOUND THEN
        RAISE EXCEPTION 'ontology scope is not writable' USING ERRCODE = 'GRDEN';
    END IF;
    IF current_setting('transaction_isolation') <> 'read committed'
        OR p_expected_revision IS NULL OR p_expected_revision < 0
        OR jsonb_typeof(p_definitions) IS DISTINCT FROM 'object'
    THEN
        RAISE EXCEPTION 'invalid ontology change' USING ERRCODE = 'GPRVL';
    END IF;
    IF v_revision <> p_expected_revision THEN
        RAISE EXCEPTION 'ontology revision is stale' USING ERRCODE = 'GRCFL';
    END IF;
    IF p_definitions - ARRAY['nodeKinds', 'edgeTypes', 'properties'] <> '{}'::jsonb THEN
        RAISE EXCEPTION 'invalid ontology change section' USING ERRCODE = 'GPRVL';
    END IF;
    FOREACH v_section IN ARRAY ARRAY['nodeKinds', 'edgeTypes', 'properties'] LOOP
        IF p_definitions ? v_section THEN
            IF jsonb_typeof(p_definitions -> v_section) <> 'array' THEN
                RAISE EXCEPTION 'ontology change sections must be arrays' USING ERRCODE = 'GPRVL';
            END IF;
            IF jsonb_array_length(p_definitions -> v_section) > 100 THEN
                RAISE EXCEPTION 'ontology change section has more than 100 definitions' USING ERRCODE = 'GPRVL';
            END IF;
        END IF;
    END LOOP;
    IF EXISTS (
        SELECT FROM jsonb_array_elements(p_definitions -> 'properties') AS entry
        GROUP BY entry ->> 'nodeKind', entry ->> 'relation', entry ->> 'from', entry ->> 'to', entry ->> 'key'
        HAVING count(*) > 1
    ) THEN
        RAISE EXCEPTION 'duplicate property definition' USING ERRCODE = 'GPRVL';
    END IF;

    v_account := public.instance_account();
    FOR v_change IN SELECT value FROM jsonb_array_elements(p_definitions -> 'nodeKinds') LOOP
        v_kind := v_change #>> '{}';
        IF jsonb_typeof(v_change) <> 'string' OR v_kind !~ '^[a-z][a-z_]{1,39}$' THEN
            RAISE EXCEPTION 'invalid ontology node label' USING ERRCODE = 'GPRVL';
        END IF;
        IF NOT starts_with(v_kind, v_prefix) OR v_kind = v_prefix THEN
            RAISE EXCEPTION 'ontology definition is not writable' USING ERRCODE = 'GRDEN';
        END IF;
        INSERT INTO graph.node_kind (account, kind, circle_labels, writer_circle)
        VALUES (v_account, v_kind, v_scope, p_circle)
        ON CONFLICT (account, kind) DO NOTHING;
        IF FOUND THEN
            -- Data writes still require the separate circle can_write grant.
            INSERT INTO graph.node_write_policy (account, kind) VALUES (v_account, v_kind);
            v_changed := true;
        ELSIF NOT EXISTS (
            SELECT FROM graph.node_kind n WHERE (n.account, n.kind) = (v_account, v_kind)
              AND n.circle_labels = v_scope AND n.writer_circle = p_circle
        ) THEN
            RAISE EXCEPTION 'ontology definition is not writable' USING ERRCODE = 'GRDEN';
        END IF;
    END LOOP;

    FOR v_change IN SELECT value FROM jsonb_array_elements(p_definitions -> 'edgeTypes') LOOP
        IF jsonb_typeof(v_change) <> 'object' THEN
            RAISE EXCEPTION 'invalid ontology edge definition' USING ERRCODE = 'GPRVL';
        END IF;
        IF v_change - ARRAY['label', 'from', 'to'] <> '{}'::jsonb
            OR jsonb_typeof(v_change -> 'label') IS DISTINCT FROM 'string'
            OR jsonb_typeof(v_change -> 'from') IS DISTINCT FROM 'string'
            OR jsonb_typeof(v_change -> 'to') IS DISTINCT FROM 'string'
        THEN
            RAISE EXCEPTION 'invalid ontology edge definition' USING ERRCODE = 'GPRVL';
        END IF;
        v_relation := v_change ->> 'label';
        v_from := v_change ->> 'from';
        v_to := v_change ->> 'to';
        IF v_relation !~ '^[a-z][a-z_]{1,39}$' THEN
            RAISE EXCEPTION 'invalid ontology edge label' USING ERRCODE = 'GPRVL';
        END IF;
        IF NOT starts_with(v_relation, v_prefix) OR v_relation = v_prefix OR NOT EXISTS (
            SELECT FROM graph.node_kind src JOIN graph.node_kind dst USING (account)
            WHERE (src.account, src.kind, dst.kind) = (v_account, v_from, v_to)
              AND graph.label_covers(v_scope, src.circle_labels) AND graph.label_covers(v_scope, dst.circle_labels)
        ) THEN
            RAISE EXCEPTION 'ontology definition is not writable' USING ERRCODE = 'GRDEN';
        END IF;
        INSERT INTO graph.rel_shape (account, rel, src_kind, dst_kind, circle_labels, writer_circle)
        VALUES (v_account, v_relation, v_from, v_to, v_scope, p_circle)
        ON CONFLICT (account, rel, src_kind, dst_kind) DO NOTHING;
        IF FOUND THEN
            v_changed := true;
        ELSIF NOT EXISTS (
            SELECT FROM graph.rel_shape r
            WHERE (r.account, r.rel, r.src_kind, r.dst_kind) = (v_account, v_relation, v_from, v_to)
              AND r.circle_labels = v_scope AND r.writer_circle = p_circle
              AND NOT (r.single OR r.acyclic OR r.needs_confirm)
        ) THEN
            RAISE EXCEPTION 'ontology definition is not writable' USING ERRCODE = 'GRDEN';
        END IF;
    END LOOP;

    FOR v_change IN SELECT value FROM jsonb_array_elements(p_definitions -> 'properties') LOOP
        IF jsonb_typeof(v_change) <> 'object' THEN
            RAISE EXCEPTION 'invalid ontology property definition' USING ERRCODE = 'GPRVL';
        END IF;
        IF jsonb_typeof(v_change -> 'key') IS DISTINCT FROM 'string'
            OR jsonb_typeof(v_change -> 'descriptor') IS DISTINCT FROM 'object'
            OR (CASE WHEN v_change ? 'nodeKind' THEN
                v_change - ARRAY['nodeKind', 'key', 'descriptor'] <> '{}'::jsonb
                OR jsonb_typeof(v_change -> 'nodeKind') IS DISTINCT FROM 'string'
            ELSE
                v_change - ARRAY['relation', 'from', 'to', 'key', 'descriptor'] <> '{}'::jsonb
                OR jsonb_typeof(v_change -> 'relation') IS DISTINCT FROM 'string'
                OR jsonb_typeof(v_change -> 'from') IS DISTINCT FROM 'string'
                OR jsonb_typeof(v_change -> 'to') IS DISTINCT FROM 'string'
            END)
        THEN
            RAISE EXCEPTION 'invalid ontology property definition' USING ERRCODE = 'GPRVL';
        END IF;
        v_kind := v_change ->> 'nodeKind';
        v_relation := v_change ->> 'relation';
        v_from := v_change ->> 'from';
        v_to := v_change ->> 'to';
        v_key := v_change ->> 'key';
        v_descriptor := v_change -> 'descriptor';
        IF NOT starts_with(v_key, v_prefix) OR v_key = v_prefix OR v_descriptor ->> 'storage' = 'native'
            OR (v_kind IS NOT NULL AND NOT EXISTS (
                SELECT FROM graph.node_kind n WHERE (n.account, n.kind) = (v_account, v_kind)
                  AND graph.label_covers(v_scope, n.circle_labels)
            )) OR (v_relation IS NOT NULL AND NOT EXISTS (
                SELECT FROM graph.rel_shape r
                JOIN graph.node_kind src ON (src.account, src.kind) = (r.account, r.src_kind)
                JOIN graph.node_kind dst ON (dst.account, dst.kind) = (r.account, r.dst_kind)
                WHERE (r.account, r.rel, r.src_kind, r.dst_kind) = (v_account, v_relation, v_from, v_to)
                  AND graph.label_covers(v_scope, r.circle_labels)
                  AND graph.label_covers(v_scope, src.circle_labels) AND graph.label_covers(v_scope, dst.circle_labels)
            ))
        THEN
            RAISE EXCEPTION 'ontology definition is not writable' USING ERRCODE = 'GRDEN';
        END IF;

        SELECT d.* INTO v_old FROM graph.property_definition d
        WHERE (d.account, d.node_kind, d.rel, d.src_kind, d.dst_kind, d.key) IS NOT DISTINCT FROM
            (v_account, v_kind, v_relation, v_from, v_to, v_key)
        FOR UPDATE;
        IF FOUND THEN
            IF v_old.circle_labels IS DISTINCT FROM v_scope OR v_old.writer_circle IS DISTINCT FROM p_circle
                OR v_old.descriptor ->> 'storage' = 'native'
            THEN
                RAISE EXCEPTION 'ontology definition is not writable' USING ERRCODE = 'GRDEN';
            END IF;
            IF v_old.descriptor IS DISTINCT FROM v_descriptor THEN
                UPDATE graph.property_definition d SET descriptor = v_descriptor
                WHERE (d.account, d.node_kind, d.rel, d.src_kind, d.dst_kind, d.key) IS NOT DISTINCT FROM
                    (v_account, v_kind, v_relation, v_from, v_to, v_key);
                v_changed := true;
            END IF;
        ELSE
            INSERT INTO graph.property_definition (account, node_kind, rel, src_kind, dst_kind, key, descriptor, circle_labels, writer_circle)
            VALUES (v_account, v_kind, v_relation, v_from, v_to, v_key, v_descriptor, v_scope, p_circle)
            ON CONFLICT (account, node_kind, rel, src_kind, dst_kind, key) DO NOTHING;
            IF NOT FOUND THEN
                RAISE EXCEPTION 'ontology definition is not writable' USING ERRCODE = 'GRDEN';
            END IF;
            v_changed := true;
        END IF;
    END LOOP;

    IF v_changed THEN
        UPDATE graph.circle_ontology SET revision = revision + 1 WHERE circle = p_circle
        RETURNING revision INTO v_revision;
    END IF;
    RETURN v_revision;
END;
$$;

REVOKE ALL ON FUNCTION graph.ontology_schema_scopes(), graph.apply_ontology(text, integer, jsonb) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION graph.ontology_schema_scopes(), graph.apply_ontology(text, integer, jsonb) TO hub;
