-- The existing kind and rel are the node and edge labels. Identity and lifecycle stay in their original columns.
ALTER TABLE graph.node
    ADD COLUMN name text,
    ADD COLUMN properties jsonb NOT NULL DEFAULT '{}'::jsonb,
    ADD CONSTRAINT node_properties_object CHECK (jsonb_typeof(properties) = 'object');

ALTER TABLE graph.edge
    ADD COLUMN name text,
    ADD COLUMN properties jsonb NOT NULL DEFAULT '{}'::jsonb,
    ADD CONSTRAINT edge_properties_object CHECK (jsonb_typeof(properties) = 'object');

CREATE TABLE graph.property_definition (
    account text NOT NULL DEFAULT public.instance_account(),
    node_kind text,
    rel text,
    src_kind text,
    dst_kind text,
    key text NOT NULL CHECK (length(key) BETWEEN 1 AND 100 AND key = btrim(key)),
    descriptor jsonb NOT NULL CHECK (jsonb_typeof(descriptor) = 'object'),
    CHECK (
        (node_kind IS NOT NULL AND rel IS NULL AND src_kind IS NULL AND dst_kind IS NULL)
        OR (node_kind IS NULL AND rel IS NOT NULL AND src_kind IS NOT NULL AND dst_kind IS NOT NULL)
    ),
    UNIQUE NULLS NOT DISTINCT (account, node_kind, rel, src_kind, dst_kind, key),
    FOREIGN KEY (account, node_kind) REFERENCES graph.node_kind (account, kind),
    FOREIGN KEY (account, rel, src_kind, dst_kind) REFERENCES graph.rel_shape (account, rel, src_kind, dst_kind)
);

GRANT SELECT ON graph.property_definition TO hub;

INSERT INTO graph.node_kind (account, kind)
SELECT account, 'transcript' FROM graph.node_kind WHERE kind = 'meeting'
ON CONFLICT DO NOTHING;

INSERT INTO graph.rel_shape (account, rel, src_kind, dst_kind, needs_confirm)
SELECT DISTINCT account, 'discussed_in', 'ticket', 'meeting', true
FROM graph.rel_shape
WHERE src_kind = 'ticket' AND dst_kind = 'meeting'
ON CONFLICT DO NOTHING;

INSERT INTO graph.rel_shape (account, rel, src_kind, dst_kind)
SELECT account, 'contains', 'meeting_series', 'meeting'
FROM graph.node_kind
WHERE kind = 'meeting_series'
ON CONFLICT DO NOTHING;

INSERT INTO graph.rel_shape (account, rel, src_kind, dst_kind)
SELECT account, 'has_transcript', 'meeting', 'transcript'
FROM graph.node_kind
WHERE kind = 'transcript'
ON CONFLICT DO NOTHING;

ALTER TABLE graph.meeting_capture
    ADD COLUMN node_id bigint,
    ADD COLUMN kind text NOT NULL DEFAULT 'transcript' CHECK (kind = 'transcript');

-- A reimport or a replacement of the same capture attaches to the same transcript node.
CREATE FUNCTION graph.link_transcript_node() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path TO 'pg_catalog', 'pg_temp'
    AS $$
DECLARE
    transcript_key text := encode(sha256(convert_to(
        jsonb_build_array(NEW.series, NEW.occurrence, NEW.external_id)::text, 'UTF8'
    )), 'hex');
BEGIN
    INSERT INTO graph.node (account, kind, key)
    VALUES (NEW.account, 'transcript', transcript_key)
    ON CONFLICT (account, kind, key) DO NOTHING
    RETURNING id INTO NEW.node_id;
    IF NOT FOUND THEN
        SELECT id INTO STRICT NEW.node_id FROM graph.node
        WHERE account = NEW.account AND kind = 'transcript' AND key = transcript_key;
    END IF;
    RETURN NEW;
END;
$$;

CREATE TRIGGER link_transcript_node
BEFORE INSERT OR UPDATE OF account, series, occurrence, external_id, node_id ON graph.meeting_capture
FOR EACH ROW EXECUTE FUNCTION graph.link_transcript_node();

UPDATE graph.meeting_capture SET node_id = NULL;

ALTER TABLE graph.meeting_capture
    ALTER COLUMN node_id SET NOT NULL,
    ADD CONSTRAINT meeting_capture_node_unique UNIQUE (node_id),
    ADD CONSTRAINT meeting_capture_node_fk
        FOREIGN KEY (account, node_id, kind) REFERENCES graph.node (account, id, kind);

ALTER TABLE graph.meeting_ticket
    DROP CONSTRAINT meeting_ticket_relation_check,
    ADD COLUMN src_kind text NOT NULL DEFAULT 'ticket' CHECK (src_kind = 'ticket'),
    ADD COLUMN dst_kind text NOT NULL DEFAULT 'meeting' CHECK (dst_kind = 'meeting'),
    ADD COLUMN name text,
    ADD COLUMN properties jsonb NOT NULL DEFAULT '{}'::jsonb,
    ADD CONSTRAINT meeting_ticket_properties_object CHECK (jsonb_typeof(properties) = 'object'),
    ADD CONSTRAINT meeting_ticket_relation_shape_fk
        FOREIGN KEY (account, relation, src_kind, dst_kind)
        REFERENCES graph.rel_shape (account, rel, src_kind, dst_kind);

INSERT INTO graph.property_definition (account, node_kind, key, descriptor)
SELECT k.account, k.kind, fields.key, jsonb_build_object('type', fields.type, 'required', fields.required)
FROM graph.node_kind k
JOIN (VALUES
    ('ticket', 'code', 'string', true),
    ('ticket', 'summary', 'string', true),
    ('ticket', 'status', 'string', true),
    ('ticket', 'priority', 'string', false),
    ('meeting', 'starts_at', 'datetime', true),
    ('meeting', 'ends_at', 'datetime', false)
) AS fields(kind, key, type, required) ON k.kind = fields.kind;

INSERT INTO graph.property_definition (account, rel, src_kind, dst_kind, key, descriptor)
SELECT s.account, s.rel, s.src_kind, s.dst_kind, fields.key,
       jsonb_build_object('type', fields.type, 'required', true)
FROM graph.rel_shape s
CROSS JOIN (VALUES ('capture_id', 'string'), ('segment_index', 'integer')) AS fields(key, type)
WHERE (s.rel, s.src_kind, s.dst_kind) = ('discussed_in', 'ticket', 'meeting');

-- A fresh installation gets its account's types and shapes from the template after the migrations run.
CREATE FUNCTION graph.copy_property_definitions() RETURNS trigger
    LANGUAGE plpgsql SECURITY DEFINER
    SET search_path TO 'pg_catalog', 'pg_temp'
    AS $$
DECLARE
    target jsonb := to_jsonb(NEW);
BEGIN
    INSERT INTO graph.property_definition (account, node_kind, rel, src_kind, dst_kind, key, descriptor)
    SELECT NEW.account, p.node_kind, p.rel, p.src_kind, p.dst_kind, p.key, p.descriptor
    FROM graph.property_definition p
    WHERE p.account = 'template'
      AND (p.node_kind, p.rel, p.src_kind, p.dst_kind) IS NOT DISTINCT FROM
          (target->>'kind', target->>'rel', target->>'src_kind', target->>'dst_kind')
    ON CONFLICT DO NOTHING;
    RETURN NULL;
END;
$$;

REVOKE ALL ON FUNCTION graph.copy_property_definitions() FROM PUBLIC;

CREATE TRIGGER copy_property_definitions AFTER INSERT ON graph.node_kind
FOR EACH ROW WHEN (NEW.account <> 'template') EXECUTE FUNCTION graph.copy_property_definitions();

CREATE TRIGGER copy_property_definitions AFTER INSERT ON graph.rel_shape
FOR EACH ROW WHEN (NEW.account <> 'template') EXECUTE FUNCTION graph.copy_property_definitions();
