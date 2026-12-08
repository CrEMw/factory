CREATE FUNCTION graph.project_properties(label text, src text, dst text, target_labels text[], payload jsonb)
    RETURNS jsonb LANGUAGE sql STABLE
    SET search_path TO 'pg_catalog', 'pg_temp'
    AS $$
    SELECT CASE WHEN NOT graph.scoped() THEN payload ELSE coalesce((
        SELECT jsonb_object_agg(d.key, payload -> d.key)
        FROM graph.property_definition d
        WHERE d.account = public.instance_account() AND payload ? d.key
          AND graph.visible(d.circle_labels) AND graph.scope_applies(d.circle_labels, target_labels)
          AND ((src IS NULL AND d.node_kind = label) OR (d.rel, d.src_kind, d.dst_kind) = (label, src, dst))
    ), '{}'::jsonb) END
$$;

REVOKE ALL ON FUNCTION graph.project_properties(text, text, text, text[], jsonb) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION graph.project_properties(text, text, text, text[], jsonb) TO hub;

ALTER TABLE graph.event ADD COLUMN circle_labels text[];

CREATE OR REPLACE FUNCTION graph.record_event() RETURNS trigger
    LANGUAGE plpgsql SECURITY DEFINER
    SET search_path TO 'pg_catalog', 'pg_temp'
    AS $$
DECLARE
    v_account text;
    v_node bigint;
    v_other bigint;
    v_kind text;
    v_labels text[];
    v_link graph.meeting_ticket;
BEGIN
    IF TG_TABLE_NAME = 'tickets' THEN
        v_account := public.instance_account();
        SELECT node_id INTO v_node FROM graph.ticket WHERE account = v_account AND ticket_seq = NEW.seq;
        v_kind := 'ticket';
    ELSIF TG_TABLE_NAME = 'documents' THEN
        v_account := public.instance_account();
        SELECT node_id INTO v_node FROM graph.document
        WHERE account = v_account AND repo = NEW.repo AND path = NEW.path;
        v_kind := 'node';
    ELSIF TG_TABLE_NAME = 'meeting_ticket' THEN
        IF TG_OP = 'DELETE' THEN
            v_link := OLD;
        ELSE
            v_link := NEW;
        END IF;
        v_account := v_link.account;
        SELECT t.node_id, o.node_id INTO v_node, v_other
        FROM graph.ticket t JOIN graph.meeting_occurrence o USING (account)
        WHERE t.account = v_account AND t.ticket_seq = v_link.ticket_seq
          AND o.series = v_link.series AND o.occurrence = v_link.occurrence;
        v_kind := 'edge';
    ELSE
        v_account := NEW.account;
        CASE TG_TABLE_NAME
        WHEN 'node' THEN
            v_node := NEW.id;
            v_kind := 'node';
        WHEN 'edge' THEN
            v_node := NEW.src;
            v_other := NEW.dst;
            v_kind := 'edge';
            v_labels := NEW.circle_labels;
        WHEN 'meeting_series' THEN
            v_node := NEW.node_id;
            v_kind := 'meeting_series';
        WHEN 'meeting_occurrence' THEN
            v_node := NEW.node_id;
            v_kind := 'meeting';
        WHEN 'meeting_capture' THEN
            v_node := NEW.node_id;
            v_kind := 'transcript';
        WHEN 'component', 'person' THEN
            v_node := NEW.node_id;
            v_kind := 'node';
        END CASE;
    END IF;
    IF v_node IS NOT NULL THEN
        INSERT INTO graph.event (account, kind, node_id, other_node_id, circle_labels)
        VALUES (v_account, v_kind, v_node, v_other, v_labels);
    END IF;
    RETURN NULL;
END;
$$;
