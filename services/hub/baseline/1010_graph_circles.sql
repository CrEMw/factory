CREATE TABLE graph.circle (
    id text PRIMARY KEY CHECK (id ~ '^[a-z][a-z0-9_-]{0,62}$'),
    home boolean NOT NULL DEFAULT false
);

CREATE UNIQUE INDEX circle_one_home ON graph.circle (home) WHERE home;

CREATE TRIGGER circle_identity BEFORE UPDATE OR DELETE ON graph.circle
FOR EACH ROW EXECUTE FUNCTION graph.forbid_update();

CREATE TABLE graph.circle_parent (
    child text NOT NULL REFERENCES graph.circle,
    parent text NOT NULL REFERENCES graph.circle,
    PRIMARY KEY (child, parent),
    CHECK (child <> parent)
);

CREATE TABLE graph.circle_member (
    circle text NOT NULL REFERENCES graph.circle,
    principal text NOT NULL CHECK (principal ~ '^user:[A-Za-z0-9_-]{1,128}$'),
    can_write boolean NOT NULL DEFAULT false,
    agent_read boolean NOT NULL DEFAULT false,
    PRIMARY KEY (principal, circle)
);

CREATE FUNCTION graph.circle_ancestors(labels text[]) RETURNS text[]
    LANGUAGE sql STABLE
    SET search_path TO 'pg_catalog', 'pg_temp'
    AS $$
    WITH RECURSIVE ancestors(id) AS (
        SELECT unnest(labels)
        UNION
        SELECT p.parent FROM graph.circle_parent p JOIN ancestors a ON a.id = p.child
    )
    SELECT ARRAY(SELECT id FROM ancestors ORDER BY id)
$$;

CREATE FUNCTION graph.check_circle_parent() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path TO 'pg_catalog', 'pg_temp'
    AS $$
BEGIN
    -- Serialize topology edits so concurrent writes cannot introduce a cycle.
    LOCK TABLE graph.circle_parent IN SHARE ROW EXCLUSIVE MODE;
    IF current_setting('transaction_isolation') <> 'read committed'
        OR EXISTS (SELECT 1 FROM graph.circle WHERE id = NEW.child AND home)
        OR NEW.child = ANY(graph.circle_ancestors(ARRAY[NEW.parent]))
    THEN
        RAISE EXCEPTION 'invalid circle parent' USING ERRCODE = 'GRCIR';
    END IF;
    RETURN NEW;
END;
$$;

CREATE TRIGGER check_circle_parent BEFORE INSERT OR UPDATE ON graph.circle_parent
FOR EACH ROW EXECUTE FUNCTION graph.check_circle_parent();

CREATE FUNCTION graph.scope_writer(writer text) RETURNS text
    LANGUAGE sql STABLE SECURITY DEFINER
    SET search_path TO 'pg_catalog', 'pg_temp'
    AS $$
    SELECT coalesce(writer, (SELECT id FROM graph.circle WHERE home))
$$;

CREATE FUNCTION graph.scope_labels(labels text[]) RETURNS text[]
    LANGUAGE sql STABLE SECURITY DEFINER
    SET search_path TO 'pg_catalog', 'pg_temp'
    AS $$
    SELECT coalesce(labels, ARRAY(SELECT id FROM graph.circle WHERE home))
$$;

CREATE FUNCTION graph.scoped() RETURNS boolean
    LANGUAGE sql STABLE SECURITY DEFINER
    SET search_path TO 'pg_catalog', 'pg_temp'
    AS $$
    SELECT EXISTS (SELECT 1 FROM graph.circle WHERE home)
$$;

CREATE FUNCTION graph.visible_circles() RETURNS text[]
    LANGUAGE sql STABLE SECURITY DEFINER
    SET search_path TO 'pg_catalog', 'pg_temp'
    AS $$
    SELECT graph.circle_ancestors(ARRAY(
        SELECT m.circle FROM graph.circle_member m
        WHERE m.principal = current_setting('hub.actor', true)
          AND graph.scope_writer(NULL) = ANY(graph.circle_ancestors(ARRAY[m.circle]))
          AND (current_setting('hub.actor_kind', true) = 'human'
               OR (current_setting('hub.actor_kind', true) = 'agent' AND m.agent_read))
    ))
$$;

CREATE FUNCTION graph.visible(labels text[]) RETURNS boolean
    LANGUAGE sql STABLE SECURITY DEFINER
    SET search_path TO 'pg_catalog', 'pg_temp'
    AS $$
    SELECT NOT graph.scoped() OR (
        cardinality(graph.scope_labels(labels)) > 0 AND graph.scope_labels(labels) <@ graph.visible_circles()
    )
$$;

CREATE FUNCTION graph.writable(labels text[], writer text) RETURNS boolean
    LANGUAGE sql STABLE SECURITY DEFINER
    SET search_path TO 'pg_catalog', 'pg_temp'
    AS $$
    SELECT NOT graph.scoped() OR (
        current_setting('hub.actor_kind', true) IS NOT DISTINCT FROM 'human'
        AND graph.visible(labels)
        AND EXISTS (SELECT 1 FROM graph.circle_member m
                    WHERE m.principal = current_setting('hub.actor', true)
                      AND m.circle = graph.scope_writer(writer) AND m.can_write)
    )
$$;

CREATE FUNCTION graph.label_covers(labels text[], target text[]) RETURNS boolean
    LANGUAGE sql STABLE SECURITY DEFINER
    SET search_path TO 'pg_catalog', 'pg_temp'
    AS $$
    SELECT graph.scope_labels(target) <@ graph.circle_ancestors(graph.scope_labels(labels))
$$;

CREATE FUNCTION graph.scope_applies(definition text[], target text[]) RETURNS boolean
    LANGUAGE sql STABLE
    SET search_path TO 'pg_catalog', 'pg_temp'
    AS $$
    SELECT graph.label_covers(target, definition)
$$;

REVOKE ALL ON FUNCTION graph.scoped(), graph.scope_labels(text[]), graph.scope_writer(text),
    graph.visible_circles(), graph.visible(text[]), graph.writable(text[], text), graph.label_covers(text[], text[]),
    graph.scope_applies(text[], text[]), graph.circle_ancestors(text[]), graph.check_circle_parent() FROM PUBLIC;
GRANT EXECUTE ON FUNCTION graph.scoped(), graph.scope_labels(text[]), graph.scope_writer(text),
    graph.visible_circles(), graph.visible(text[]), graph.writable(text[], text), graph.label_covers(text[], text[]),
    graph.scope_applies(text[], text[]) TO hub;

ALTER TABLE graph.node
    ADD COLUMN circle_labels text[],
    ADD COLUMN writer_circle text REFERENCES graph.circle,
    ADD COLUMN scope_id uuid NOT NULL DEFAULT gen_random_uuid() UNIQUE;

ALTER TABLE graph.edge
    ADD COLUMN circle_labels text[],
    ADD COLUMN writer_circle text REFERENCES graph.circle,
    ADD COLUMN scope_id uuid NOT NULL DEFAULT gen_random_uuid() UNIQUE;

ALTER TABLE graph.node_kind
    ADD COLUMN circle_labels text[],
    ADD COLUMN writer_circle text REFERENCES graph.circle;

ALTER TABLE graph.rel_shape
    ADD COLUMN circle_labels text[],
    ADD COLUMN writer_circle text REFERENCES graph.circle;

ALTER TABLE graph.property_definition
    ADD COLUMN circle_labels text[],
    ADD COLUMN writer_circle text REFERENCES graph.circle;

CREATE FUNCTION graph.check_fact_scope() RETURNS trigger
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

    IF app_write AND TG_TABLE_NAME NOT IN ('node', 'edge') THEN
        RAISE EXCEPTION 'the installation owns the catalog' USING ERRCODE = '42501';
    END IF;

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

REVOKE ALL ON FUNCTION graph.check_fact_scope() FROM PUBLIC;

CREATE TRIGGER check_fact_scope BEFORE INSERT OR UPDATE ON graph.node
FOR EACH ROW EXECUTE FUNCTION graph.check_fact_scope();
CREATE TRIGGER check_fact_scope BEFORE INSERT OR UPDATE ON graph.edge
FOR EACH ROW EXECUTE FUNCTION graph.check_fact_scope();
CREATE TRIGGER check_fact_scope BEFORE INSERT ON graph.node_kind
FOR EACH ROW EXECUTE FUNCTION graph.check_fact_scope();
CREATE TRIGGER check_fact_scope BEFORE INSERT ON graph.rel_shape
FOR EACH ROW EXECUTE FUNCTION graph.check_fact_scope();
CREATE TRIGGER check_fact_scope BEFORE INSERT OR UPDATE ON graph.property_definition
FOR EACH ROW EXECUTE FUNCTION graph.check_fact_scope();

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
                AND graph.scope_applies(p.circle_labels, target_labels)
                AND graph.writable(p.circle_labels, coalesce(p.writer_circle, target_writer))
          )
    ) THEN
        RAISE EXCEPTION 'property is not writable' USING ERRCODE = 'GRDEN';
    END IF;

    FOR d IN SELECT p.* FROM graph.property_definition p WHERE p.account = NEW.account
        AND (p.node_kind, p.rel, p.src_kind, p.dst_kind) IS NOT DISTINCT FROM
            (target_node, target_rel, target_src, target_dst)
    LOOP
        IF NOT scoped OR graph.scope_applies(d.circle_labels, target_labels) THEN
            PERFORM graph.check_property(d, current_properties);
        ELSIF current_properties ? d.key THEN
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
        UNION ALL
        SELECT e.properties, e.circle_labels FROM graph.edge e WHERE
            (e.account, e.rel, e.src_kind, e.dst_kind) = (d.account, d.rel, d.src_kind, d.dst_kind)
        UNION ALL
        SELECT e.properties, NULL::text[] FROM graph.meeting_ticket e WHERE
            (e.account, e.relation, e.src_kind, e.dst_kind) = (d.account, d.rel, d.src_kind, d.dst_kind)
    LOOP
        IF NOT graph.scoped() OR graph.scope_applies(d.circle_labels, row.circle_labels) THEN
            PERFORM graph.check_property(d, row.properties);
        ELSIF row.properties ? d.key THEN
            RAISE EXCEPTION 'property does not apply to an existing record' USING ERRCODE = 'GRCIR';
        END IF;
    END LOOP;
END;
$$;
