-- Reserve the generated field without overwriting an installation's existing property.
UPDATE graph.property_validation_epoch SET version = version + 1 WHERE singleton;

DO $$
BEGIN
    IF EXISTS (
        SELECT FROM graph.property_definition d
        WHERE d.node_kind = 'ticket' AND graph.ontology_pascal_name(d.key) = 'Wsjf'
    ) OR EXISTS (
        SELECT FROM graph.node n WHERE n.kind = 'ticket' AND n.properties ? 'wsjf'
    ) THEN
        RAISE EXCEPTION 'ticket.wsjf is reserved for the planning projection; move the existing property before upgrading'
            USING ERRCODE = 'GPRVL';
    END IF;
END;
$$;

CREATE OR REPLACE FUNCTION graph.native_property_definition(d graph.property_definition) RETURNS jsonb
    LANGUAGE sql IMMUTABLE
    SET search_path TO 'pg_catalog', 'pg_temp'
    AS $$
    SELECT CASE
        WHEN d.node_kind = 'ticket' AND d.key IN ('code', 'summary', 'status') THEN '{"type":"string","required":true}'::jsonb
        WHEN d.node_kind = 'ticket' AND d.key = 'priority' THEN '{"type":"string","required":false}'::jsonb
        WHEN d.node_kind = 'ticket' AND d.key = 'wsjf' THEN '{"type":"integer","required":false}'::jsonb
        WHEN d.node_kind = 'meeting' AND d.key IN ('starts_at', 'ends_at')
            THEN jsonb_build_object('type', 'datetime', 'required', d.key = 'starts_at')
        WHEN (d.rel, d.src_kind, d.dst_kind) = ('discussed_in', 'ticket', 'meeting') AND d.key = 'capture_id'
            THEN '{"type":"string","required":true}'::jsonb
        WHEN (d.rel, d.src_kind, d.dst_kind) = ('discussed_in', 'ticket', 'meeting') AND d.key = 'segment_index'
            THEN '{"type":"integer","required":true}'::jsonb
    END
$$;

INSERT INTO graph.property_definition (account, node_kind, key, descriptor)
SELECT account, kind, 'wsjf',
    '{"type":"integer","required":false,"storage":"native","description":"Current WSJF in hundredths, or null until both scoring inputs and effort are available."}'::jsonb
FROM graph.node_kind WHERE kind = 'ticket';
