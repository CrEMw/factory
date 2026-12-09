ALTER TABLE graph.circle_member ADD COLUMN can_schema boolean NOT NULL DEFAULT false;
ALTER TABLE graph.property_definition ADD COLUMN delegated boolean NOT NULL DEFAULT false;

CREATE TABLE graph.ontology_admin (
    principal text PRIMARY KEY CHECK (principal ~ '^user:[A-Za-z0-9_-]{1,128}$')
);

CREATE TRIGGER ontology_admin_identity BEFORE UPDATE ON graph.ontology_admin
FOR EACH ROW EXECUTE FUNCTION graph.forbid_update();

CREATE TABLE graph.ontology_revision (
    singleton boolean PRIMARY KEY DEFAULT true CHECK (singleton),
    revision integer NOT NULL DEFAULT 0 CHECK (revision >= 0)
);

INSERT INTO graph.ontology_revision DEFAULT VALUES;

CREATE TABLE graph.circle_ontology (
    circle text PRIMARY KEY REFERENCES graph.circle,
    namespace text NOT NULL UNIQUE CHECK (namespace ~ '^[a-z]{1,24}$'),
    revision integer NOT NULL DEFAULT 0 CHECK (revision >= 0)
);

CREATE TRIGGER circle_ontology_identity BEFORE UPDATE OF circle, namespace OR DELETE ON graph.circle_ontology
FOR EACH ROW EXECUTE FUNCTION graph.forbid_update();

CREATE TABLE graph.ontology_edit_audit (
    circle text REFERENCES graph.circle,
    revision integer NOT NULL,
    actor text NOT NULL,
    actor_kind text NOT NULL,
    actor_meta jsonb,
    edited_at timestamptz NOT NULL DEFAULT now(),
    definitions jsonb NOT NULL,
    UNIQUE NULLS NOT DISTINCT (circle, revision)
);

REVOKE ALL ON graph.ontology_admin, graph.ontology_revision, graph.circle_ontology, graph.ontology_edit_audit FROM PUBLIC, hub;

CREATE FUNCTION graph.property_applies(definition graph.property_definition, target text[]) RETURNS boolean
    LANGUAGE sql STABLE SET search_path TO 'pg_catalog', 'pg_temp' AS $$
    SELECT graph.scope_applies(definition.circle_labels, target)
        AND (NOT definition.delegated OR graph.scope_applies(target, definition.circle_labels))
$$;

REVOKE ALL ON FUNCTION graph.property_applies(graph.property_definition, text[]) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION graph.property_applies(graph.property_definition, text[]) TO hub;

CREATE FUNCTION graph.ontology_edit_scopes() RETURNS jsonb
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
            WHERE m.principal = current_setting('hub.actor', true) AND m.can_schema
                AND (current_setting('hub.actor_kind', true) = 'human' OR m.agent_read)
                AND c.circle = ANY(graph.visible_circles())
        ), '[]'::jsonb)
    END
$$;

-- Definition fields are strings except for the explicitly listed optional fields.
CREATE FUNCTION graph.valid_ontology_entry(d jsonb, fields text[], optional text[] DEFAULT ARRAY[]::text[])
    RETURNS boolean LANGUAGE sql IMMUTABLE SET search_path TO 'pg_catalog', 'pg_temp' AS $$
    SELECT CASE WHEN jsonb_typeof(d) = 'object' THEN
        d - fields - optional = '{}'::jsonb AND NOT EXISTS (
            SELECT FROM unnest(fields) AS k(name) WHERE jsonb_typeof(d -> k.name) IS DISTINCT FROM 'string'
        ) ELSE false END
$$;

-- Match the public GraphQL name generator for identifiers admitted by the catalog.
CREATE FUNCTION graph.ontology_pascal_name(raw text) RETURNS text
    LANGUAGE sql IMMUTABLE SET search_path TO 'pg_catalog', 'pg_temp' AS $$
    SELECT string_agg(upper(substr(part, 1, 1) COLLATE "C") || substr(part, 2), '' ORDER BY pos)
    FROM unnest(string_to_array(raw, '_')) WITH ORDINALITY AS parts(part, pos)
    WHERE part <> ''
$$;

CREATE FUNCTION graph.ontology_type_name_conflicts(p_account text, p_kind text, p_rel text, p_src text, p_dst text)
    RETURNS boolean LANGUAGE sql STABLE SET search_path TO 'pg_catalog', 'pg_temp' AS $$
    WITH names AS (
        SELECT graph.ontology_pascal_name(n.kind) AS preferred, 'Node' AS suffix
        FROM graph.node_kind n WHERE n.account = p_account AND n.kind IS DISTINCT FROM p_kind
        UNION ALL
        SELECT graph.ontology_pascal_name(s.rel) || graph.ontology_pascal_name(s.src_kind) || 'To' ||
            graph.ontology_pascal_name(s.dst_kind) || 'Edge', 'Type'
        FROM graph.rel_shape s WHERE s.account = p_account
            AND (s.rel, s.src_kind, s.dst_kind) IS DISTINCT FROM (p_rel, p_src, p_dst)
    ), requested AS (
        SELECT CASE WHEN p_kind IS NOT NULL THEN graph.ontology_pascal_name(p_kind)
            ELSE graph.ontology_pascal_name(p_rel) || graph.ontology_pascal_name(p_src) || 'To' ||
                graph.ontology_pascal_name(p_dst) || 'Edge' END AS preferred,
            CASE WHEN p_kind IS NOT NULL THEN 'Node' ELSE 'Type' END AS suffix
    )
    SELECT EXISTS (
        SELECT FROM names n CROSS JOIN requested r
        WHERE ARRAY[n.preferred, n.preferred || n.suffix] && ARRAY[r.preferred, r.preferred || r.suffix]
    )
$$;

CREATE FUNCTION graph.ontology_field_name_conflicts(p_account text, p_kind text, p_rel text, p_src text, p_dst text, p_key text)
    RETURNS boolean LANGUAGE sql STABLE SET search_path TO 'pg_catalog', 'pg_temp' AS $$
    WITH names AS (
        SELECT graph.ontology_pascal_name(d.key) AS preferred
        FROM graph.property_definition d
        WHERE (d.account, d.node_kind, d.rel, d.src_kind, d.dst_kind) IS NOT DISTINCT FROM
            (p_account, p_kind, p_rel, p_src, p_dst) AND d.key <> p_key
    ), requested AS (SELECT graph.ontology_pascal_name(p_key) AS preferred)
    SELECT EXISTS (
        SELECT FROM names n CROSS JOIN requested r
        WHERE n.preferred = r.preferred
            OR (starts_with(n.preferred, 'Property' || r.preferred)
                AND substr(n.preferred, length('Property' || r.preferred) + 1) ~ '^[0-9]*$')
            OR (starts_with(r.preferred, 'Property' || n.preferred)
                AND substr(r.preferred, length('Property' || n.preferred) + 1) ~ '^[0-9]*$')
    )
$$;

CREATE FUNCTION graph.apply_ontology(p_scope text, p_expected_revision integer, p_definitions jsonb) RETURNS jsonb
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
        WHERE c.circle = p_scope AND m.principal = v_actor AND m.can_schema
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

REVOKE ALL ON FUNCTION graph.valid_ontology_entry(jsonb, text[], text[]), graph.ontology_edit_scopes(),
    graph.ontology_pascal_name(text), graph.ontology_type_name_conflicts(text, text, text, text, text),
    graph.ontology_field_name_conflicts(text, text, text, text, text, text),
    graph.apply_ontology(text, integer, jsonb) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION graph.ontology_edit_scopes(), graph.apply_ontology(text, integer, jsonb) TO hub;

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

    -- Catalog table DML remains owner-only. The checked declaration function uses the same validation.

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

CREATE OR REPLACE FUNCTION graph.validate_record_properties() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path TO 'pg_catalog', 'pg_temp'
    AS $$
DECLARE
    current_properties jsonb;
    previous_properties jsonb := CASE WHEN TG_OP = 'UPDATE' THEN OLD.properties ELSE '{}'::jsonb END;
    target_labels text[];
    target_writer text;
    d graph.property_definition;
    target_node text;
    target_rel text;
    target_src text;
    target_dst text;
    scoped boolean := graph.scoped();
    app_write boolean := current_user = 'hub';
BEGIN
    IF TG_TABLE_NAME = 'node' THEN
        SELECT n.properties, n.circle_labels, n.writer_circle, n.kind
        INTO current_properties, target_labels, target_writer, target_node
        FROM graph.node n WHERE n.account = NEW.account AND n.id = NEW.id;
    ELSIF TG_TABLE_NAME = 'edge' THEN
        SELECT e.properties, e.circle_labels, e.writer_circle, e.rel, e.src_kind, e.dst_kind
        INTO current_properties, target_labels, target_writer, target_rel, target_src, target_dst
        FROM graph.edge e WHERE e.account = NEW.account AND e.id = NEW.id;
    ELSE
        SELECT e.properties, e.relation, e.src_kind, e.dst_kind INTO current_properties, target_rel, target_src, target_dst
        FROM graph.meeting_ticket e WHERE
            (e.account, e.series, e.occurrence, e.ticket_seq, e.relation, e.capture_id, e.segment_index) =
            (NEW.account, NEW.series, NEW.occurrence, NEW.ticket_seq, NEW.relation, NEW.capture_id, NEW.segment_index);
    END IF;
    IF NOT FOUND THEN
        RETURN NULL;
    END IF;

    IF scoped AND app_write AND EXISTS (
        SELECT 1 FROM jsonb_object_keys(previous_properties || NEW.properties) change(key)
        WHERE previous_properties -> change.key IS DISTINCT FROM NEW.properties -> change.key
          AND NOT EXISTS (
              SELECT 1 FROM graph.property_definition p WHERE p.account = NEW.account AND p.key = change.key
                AND (p.node_kind, p.rel, p.src_kind, p.dst_kind) IS NOT DISTINCT FROM
                    (target_node, target_rel, target_src, target_dst)
                AND graph.property_applies(p, target_labels)
                AND graph.writable(p.circle_labels, coalesce(p.writer_circle, target_writer))
          )
    ) THEN
        RAISE EXCEPTION 'property is not writable' USING ERRCODE = 'GRDEN';
    END IF;

    FOR d IN SELECT p.* FROM graph.property_definition p WHERE p.account = NEW.account
        AND (p.node_kind, p.rel, p.src_kind, p.dst_kind) IS NOT DISTINCT FROM
            (target_node, target_rel, target_src, target_dst)
    LOOP
        IF NOT scoped OR graph.property_applies(d, target_labels) THEN
            PERFORM graph.check_property(d, current_properties);
        ELSIF NOT d.delegated AND current_properties ? d.key THEN
            RAISE EXCEPTION 'property does not apply to this record' USING ERRCODE = 'GRDEN';
        END IF;
    END LOOP;
    RETURN NULL;
END;
$$;

CREATE OR REPLACE FUNCTION graph.validate_definition_rows(d graph.property_definition) RETURNS void
    LANGUAGE plpgsql
    SET search_path TO 'pg_catalog', 'pg_temp'
    AS $$
DECLARE
    row record;
BEGIN
    PERFORM graph.check_property_descriptor(d);
    FOR row IN
        SELECT n.properties, n.circle_labels FROM graph.node n WHERE n.account = d.account AND n.kind = d.node_kind
            AND (NOT d.delegated OR graph.property_applies(d, n.circle_labels))
        UNION ALL
        SELECT e.properties, e.circle_labels FROM graph.edge e WHERE
            (e.account, e.rel, e.src_kind, e.dst_kind) = (d.account, d.rel, d.src_kind, d.dst_kind)
            AND (NOT d.delegated OR graph.property_applies(d, e.circle_labels))
        UNION ALL
        SELECT e.properties, NULL::text[] FROM graph.meeting_ticket e WHERE
            (e.account, e.relation, e.src_kind, e.dst_kind) = (d.account, d.rel, d.src_kind, d.dst_kind)
            AND NOT d.delegated
    LOOP
        IF NOT graph.scoped() OR graph.property_applies(d, row.circle_labels) THEN
            PERFORM graph.check_property(d, row.properties);
        ELSIF row.properties ? d.key THEN
            RAISE EXCEPTION 'property does not apply to an existing record' USING ERRCODE = 'GRCIR';
        END IF;
    END LOOP;
END;
$$;

CREATE OR REPLACE FUNCTION graph.project_properties(label text, src text, dst text, target_labels text[], payload jsonb)
    RETURNS jsonb LANGUAGE sql STABLE
    SET search_path TO 'pg_catalog', 'pg_temp'
    AS $$
    SELECT CASE WHEN NOT graph.scoped() THEN payload ELSE coalesce((
        SELECT jsonb_object_agg(d.key, payload -> d.key)
        FROM graph.property_definition d
        WHERE d.account = public.instance_account() AND payload ? d.key
          AND graph.visible(d.circle_labels) AND graph.property_applies(d, target_labels)
          AND ((src IS NULL AND d.node_kind = label) OR (d.rel, d.src_kind, d.dst_kind) = (label, src, dst))
    ), '{}'::jsonb) END
$$;

-- Deferred descriptor validation must use the same catalog authority as the insert.
ALTER FUNCTION graph.validate_catalog_definition() SECURITY DEFINER;
REVOKE ALL ON FUNCTION graph.validate_catalog_definition() FROM PUBLIC;
