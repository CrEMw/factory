CREATE TABLE graph.node_write_policy (
    account text NOT NULL DEFAULT public.instance_account(),
    kind text NOT NULL,
    PRIMARY KEY (account, kind),
    FOREIGN KEY (account, kind) REFERENCES graph.node_kind (account, kind)
);

GRANT SELECT ON graph.node_write_policy TO hub;

CREATE FUNCTION graph.check_node_write_policy() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path TO 'pg_catalog', 'pg_temp'
    AS $$
BEGIN
    IF EXISTS (SELECT 1 FROM graph.node_kind WHERE account = 'template' AND kind = NEW.kind) THEN
        RAISE EXCEPTION 'kind: built-in node types cannot be enabled for generic writes' USING ERRCODE = 'GPRVL';
    END IF;
    RETURN NEW;
END;
$$;

CREATE TRIGGER check_node_write_policy BEFORE INSERT OR UPDATE ON graph.node_write_policy
FOR EACH ROW EXECUTE FUNCTION graph.check_node_write_policy();

CREATE FUNCTION graph.native_property_definition(d graph.property_definition) RETURNS jsonb
    LANGUAGE sql IMMUTABLE
    SET search_path TO 'pg_catalog', 'pg_temp'
    AS $$
    SELECT CASE
        WHEN d.node_kind = 'ticket' AND d.key IN ('code', 'summary', 'status') THEN '{"type":"string","required":true}'::jsonb
        WHEN d.node_kind = 'ticket' AND d.key = 'priority' THEN '{"type":"string","required":false}'::jsonb
        WHEN d.node_kind = 'meeting' AND d.key IN ('starts_at', 'ends_at')
            THEN jsonb_build_object('type', 'datetime', 'required', d.key = 'starts_at')
        WHEN (d.rel, d.src_kind, d.dst_kind) = ('discussed_in', 'ticket', 'meeting') AND d.key = 'capture_id'
            THEN '{"type":"string","required":true}'::jsonb
        WHEN (d.rel, d.src_kind, d.dst_kind) = ('discussed_in', 'ticket', 'meeting') AND d.key = 'segment_index'
            THEN '{"type":"integer","required":true}'::jsonb
    END
$$;

UPDATE graph.property_definition AS d SET descriptor = descriptor || '{"storage":"native"}'
WHERE graph.native_property_definition(d) IS NOT NULL;

-- Catalog edits and property writes must not commit with mutually invisible changes.
-- Writers hold a shared row lock. Updating this row also makes stale repeatable-read writers fail safely.
CREATE TABLE graph.property_validation_epoch (
    singleton boolean PRIMARY KEY DEFAULT true CHECK (singleton),
    version bigint NOT NULL DEFAULT 0
);

INSERT INTO graph.property_validation_epoch DEFAULT VALUES;

CREATE FUNCTION graph.lock_property_writes() RETURNS trigger
    LANGUAGE plpgsql SECURITY DEFINER
    SET search_path TO 'pg_catalog', 'pg_temp'
    AS $$
BEGIN
    IF jsonb_typeof(NEW.properties) IS DISTINCT FROM 'object' THEN
        RAISE EXCEPTION 'properties: expected object' USING ERRCODE = 'GPRVL';
    END IF;
    PERFORM 1 FROM graph.property_validation_epoch WHERE singleton FOR SHARE;
    RETURN NEW;
END;
$$;

CREATE FUNCTION graph.lock_property_catalog() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path TO 'pg_catalog', 'pg_temp'
    AS $$
BEGIN
    IF current_setting('transaction_isolation') <> 'read committed' THEN
        RAISE EXCEPTION 'descriptor: catalog edits require READ COMMITTED' USING ERRCODE = 'GPRVL';
    END IF;
    IF TG_OP <> 'DELETE' THEN
        PERFORM graph.check_property_descriptor(NEW);
    END IF;
    UPDATE graph.property_validation_epoch SET version = version + 1 WHERE singleton;
    IF TG_OP = 'DELETE' THEN
        RETURN OLD;
    END IF;
    RETURN NEW;
END;
$$;

CREATE FUNCTION graph.check_property(d graph.property_definition, p_properties jsonb) RETURNS void
    LANGUAGE plpgsql
    SET search_path TO 'pg_catalog', 'pg_temp'
    AS $$
DECLARE
    val jsonb := p_properties -> d.key;
    wanted text := d.descriptor ->> 'type';
    matches boolean := false;
    num numeric;
    stamp text;
BEGIN
    IF d.descriptor ->> 'storage' = 'native' THEN
        IF p_properties ? d.key THEN
            RAISE EXCEPTION '%: native property cannot be stored in JSON', d.key USING ERRCODE = 'GPRVL';
        END IF;
        RETURN;
    END IF;
    IF val IS NULL OR val = 'null'::jsonb THEN
        IF d.descriptor -> 'required' = 'true'::jsonb THEN
            RAISE EXCEPTION '%: required property is missing or null', d.key USING ERRCODE = 'GPRVL';
        END IF;
        RETURN;
    END IF;

    CASE wanted
    WHEN 'string', 'boolean', 'array', 'object' THEN
        matches := jsonb_typeof(val) = wanted;
    WHEN 'integer', 'number' THEN
        IF jsonb_typeof(val) = 'number' THEN
            num := (val #>> '{}')::numeric;
            IF wanted = 'integer' THEN
                matches := num = trunc(num) AND num BETWEEN -2147483648 AND 2147483647;
            ELSE
                -- A number rounded toward zero still parses as a finite JavaScript number.
                matches := abs(num) < 1 OR pg_input_is_valid((val #>> '{}'), 'double precision');
            END IF;
        END IF;
    WHEN 'datetime' THEN
        stamp := val #>> '{}';
        IF jsonb_typeof(val) = 'string' AND stamp ~
            '^[0-9]{4}-[0-9]{2}-[0-9]{2}T([01][0-9]|2[0-3]):[0-5][0-9]:[0-5][0-9](\.[0-9]+)?(Z|[+-]([01][0-9]|2[0-3]):[0-5][0-9])$'
        THEN
            matches := pg_input_is_valid(left(stamp, 10), 'date');
        END IF;
    ELSE
        -- Unknown scalar names and the explicit json type use GraphQL JSON.
        matches := true;
    END CASE;
    IF NOT matches THEN
        RAISE EXCEPTION '%: expected %', d.key, wanted USING ERRCODE = 'GPRVL';
    END IF;
END;
$$;

CREATE FUNCTION graph.check_property_descriptor(d graph.property_definition) RETURNS void
    LANGUAGE plpgsql
    SET search_path TO 'pg_catalog', 'pg_temp'
    AS $$
DECLARE
    native jsonb := graph.native_property_definition(d);
    storage text := d.descriptor ->> 'storage';
BEGIN
    IF d.key IS NULL OR d.key !~ '^[A-Za-z][A-Za-z0-9_]{0,99}$' THEN
        RAISE EXCEPTION 'property: invalid field name' USING ERRCODE = 'GPRVL';
    END IF;
    IF jsonb_typeof(d.descriptor -> 'type') IS DISTINCT FROM 'string'
        OR d.descriptor ->> 'type' !~ '^[a-z][a-z0-9_]{0,39}$'
        OR d.descriptor - ARRAY['type','required','storage','description','deprecationReason'] <> '{}'::jsonb
        OR (d.descriptor ? 'required' AND jsonb_typeof(d.descriptor -> 'required') <> 'boolean')
        OR (d.descriptor ? 'storage' AND (storage IS NULL OR storage NOT IN ('native', 'properties')))
        OR EXISTS (
            SELECT 1 FROM jsonb_each(d.descriptor) a
            WHERE a.key IN ('description', 'deprecationReason')
              AND (jsonb_typeof(a.value) <> 'string' OR length(a.value #>> '{}') > 1000)
        )
    THEN
        RAISE EXCEPTION '%: invalid property descriptor', d.key USING ERRCODE = 'GPRVL';
    END IF;
    IF (d.rel, d.src_kind, d.dst_kind) IN (
        ('contains', 'meeting_series', 'meeting'), ('has_transcript', 'meeting', 'transcript')
    ) THEN
        RAISE EXCEPTION '%: derived relationship has no writable properties', d.key USING ERRCODE = 'GPRVL';
    END IF;
    IF native IS NOT NULL THEN
        IF storage IS DISTINCT FROM 'native' OR d.descriptor -> 'type' <> native -> 'type'
            OR (d.descriptor -> 'required' = 'true'::jsonb AND native -> 'required' = 'false'::jsonb)
        THEN
            RAISE EXCEPTION '%: native property descriptor does not match storage', d.key USING ERRCODE = 'GPRVL';
        END IF;
    ELSIF storage = 'native'
        OR (d.node_kind = 'ticket' AND d.key IN ('project', 'legacy_id', 'tags'))
        OR (d.node_kind = 'meeting' AND d.key IN ('series', 'occurrence'))
        OR (d.node_kind = 'meeting_series' AND d.key = 'series')
        OR (d.node_kind = 'transcript' AND d.key IN ('source', 'series', 'occurrence', 'capture_id'))
        OR (d.node_kind = 'document' AND d.key IN ('repo', 'path', 'role'))
        OR (d.rel IS NOT NULL AND d.key = 'state')
        OR (d.src_kind = 'ticket' AND d.dst_kind = 'meeting' AND d.key IN ('capture_id', 'segment_index'))
    THEN
        RAISE EXCEPTION '%: property is reserved by native storage', d.key USING ERRCODE = 'GPRVL';
    END IF;
END;
$$;

CREATE FUNCTION graph.validate_record_properties() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path TO 'pg_catalog', 'pg_temp'
    AS $$
DECLARE
    current_properties jsonb;
    d graph.property_definition;
    target_node text;
    target_rel text;
    target_src text;
    target_dst text;
BEGIN
    IF TG_TABLE_NAME = 'node' THEN
        SELECT n.properties, n.kind INTO current_properties, target_node
        FROM graph.node n WHERE n.account = NEW.account AND n.id = NEW.id;
    ELSIF TG_TABLE_NAME = 'edge' THEN
        SELECT e.properties, e.rel, e.src_kind, e.dst_kind INTO current_properties, target_rel, target_src, target_dst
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
    FOR d IN SELECT p.* FROM graph.property_definition p WHERE p.account = NEW.account
        AND (p.node_kind, p.rel, p.src_kind, p.dst_kind) IS NOT DISTINCT FROM
            (target_node, target_rel, target_src, target_dst)
    LOOP
        PERFORM graph.check_property(d, current_properties);
    END LOOP;
    RETURN NULL;
END;
$$;

CREATE FUNCTION graph.validate_definition_rows(d graph.property_definition) RETURNS void
    LANGUAGE plpgsql
    SET search_path TO 'pg_catalog', 'pg_temp'
    AS $$
DECLARE
    props jsonb;
BEGIN
    PERFORM graph.check_property_descriptor(d);
    FOR props IN
        SELECT n.properties FROM graph.node n WHERE n.account = d.account AND n.kind = d.node_kind
        UNION ALL
        SELECT e.properties FROM graph.edge e WHERE
            (e.account, e.rel, e.src_kind, e.dst_kind) = (d.account, d.rel, d.src_kind, d.dst_kind)
        UNION ALL
        SELECT e.properties FROM graph.meeting_ticket e WHERE
            (e.account, e.relation, e.src_kind, e.dst_kind) = (d.account, d.rel, d.src_kind, d.dst_kind)
    LOOP
        PERFORM graph.check_property(d, props);
    END LOOP;
END;
$$;

CREATE FUNCTION graph.validate_catalog_definition() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path TO 'pg_catalog', 'pg_temp'
    AS $$
DECLARE
    d graph.property_definition;
BEGIN
    SELECT p.* INTO d FROM graph.property_definition p WHERE p.account = NEW.account AND p.key = NEW.key
        AND (p.node_kind, p.rel, p.src_kind, p.dst_kind) IS NOT DISTINCT FROM
            (NEW.node_kind, NEW.rel, NEW.src_kind, NEW.dst_kind);
    IF FOUND THEN
        PERFORM graph.validate_definition_rows(d);
    END IF;
    RETURN NULL;
END;
$$;

CREATE TRIGGER lock_property_catalog BEFORE INSERT OR UPDATE OR DELETE ON graph.property_definition
FOR EACH ROW EXECUTE FUNCTION graph.lock_property_catalog();

REVOKE ALL ON FUNCTION graph.lock_property_writes() FROM PUBLIC;

CREATE TRIGGER lock_property_writes BEFORE INSERT OR UPDATE OF properties ON graph.node
FOR EACH ROW EXECUTE FUNCTION graph.lock_property_writes();

CREATE TRIGGER lock_property_writes BEFORE INSERT OR UPDATE OF properties ON graph.edge
FOR EACH ROW EXECUTE FUNCTION graph.lock_property_writes();

CREATE TRIGGER lock_property_writes BEFORE INSERT OR UPDATE ON graph.meeting_ticket
FOR EACH ROW EXECUTE FUNCTION graph.lock_property_writes();

CREATE CONSTRAINT TRIGGER validate_record_properties AFTER INSERT OR UPDATE OF properties ON graph.node
DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION graph.validate_record_properties();

CREATE CONSTRAINT TRIGGER validate_record_properties AFTER INSERT OR UPDATE OF properties ON graph.edge
DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION graph.validate_record_properties();

CREATE CONSTRAINT TRIGGER validate_record_properties AFTER INSERT OR UPDATE ON graph.meeting_ticket
DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION graph.validate_record_properties();

CREATE CONSTRAINT TRIGGER validate_catalog_definition AFTER INSERT OR UPDATE ON graph.property_definition
DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION graph.validate_catalog_definition();

-- An installation that already declared custom fields must satisfy those declarations before exposing them as non-null.
DO $$
DECLARE
    d graph.property_definition;
BEGIN
    FOR d IN SELECT p.* FROM graph.property_definition p
    LOOP
        PERFORM graph.validate_definition_rows(d);
    END LOOP;
END;
$$;
