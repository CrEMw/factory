CREATE TABLE graph.event (
    account text NOT NULL DEFAULT public.instance_account(),
    xid xid8 NOT NULL DEFAULT pg_current_xact_id(),
    id bigint GENERATED ALWAYS AS IDENTITY,
    kind text NOT NULL CHECK (kind IN ('node', 'edge', 'ticket', 'meeting_series', 'meeting', 'transcript')),
    node_id bigint NOT NULL,
    other_node_id bigint,
    PRIMARY KEY (account, xid, id),
    CHECK ((kind = 'edge') = (other_node_id IS NOT NULL))
);

CREATE TABLE graph.event_cursor_key (
    singleton boolean PRIMARY KEY DEFAULT true CHECK (singleton),
    secret bytea NOT NULL CHECK (octet_length(secret) = 32)
);

INSERT INTO graph.event_cursor_key (secret)
VALUES (sha256(convert_to(gen_random_uuid()::text || gen_random_uuid()::text, 'UTF8')));

GRANT SELECT ON graph.event, graph.event_cursor_key TO hub;

-- Only identities enter the outbox. Access is resolved against the current graph when a client polls.
CREATE FUNCTION graph.record_event() RETURNS trigger
    LANGUAGE plpgsql SECURITY DEFINER
    SET search_path TO 'pg_catalog', 'pg_temp'
    AS $$
DECLARE
    v_account text;
    v_node bigint;
    v_other bigint;
    v_kind text;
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
        INSERT INTO graph.event (account, kind, node_id, other_node_id)
        VALUES (v_account, v_kind, v_node, v_other);
    END IF;
    RETURN NULL;
END;
$$;

REVOKE ALL ON FUNCTION graph.record_event() FROM PUBLIC;

CREATE TRIGGER record_event AFTER INSERT OR UPDATE ON graph.node
FOR EACH ROW EXECUTE FUNCTION graph.record_event();

CREATE TRIGGER record_event AFTER INSERT OR UPDATE ON graph.edge
FOR EACH ROW EXECUTE FUNCTION graph.record_event();

CREATE TRIGGER record_event AFTER UPDATE ON public.tickets
FOR EACH ROW WHEN (OLD.* IS DISTINCT FROM NEW.*) EXECUTE FUNCTION graph.record_event();

CREATE TRIGGER record_event AFTER UPDATE ON public.documents
FOR EACH ROW WHEN ((OLD.title, OLD.role, OLD.sha256, OLD.retired_at)
    IS DISTINCT FROM (NEW.title, NEW.role, NEW.sha256, NEW.retired_at)) EXECUTE FUNCTION graph.record_event();

CREATE TRIGGER record_event AFTER UPDATE ON graph.component
FOR EACH ROW WHEN (OLD.* IS DISTINCT FROM NEW.*) EXECUTE FUNCTION graph.record_event();

CREATE TRIGGER record_event AFTER UPDATE ON graph.person
FOR EACH ROW WHEN (OLD.* IS DISTINCT FROM NEW.*) EXECUTE FUNCTION graph.record_event();

CREATE TRIGGER record_event AFTER INSERT OR UPDATE ON graph.meeting_series
FOR EACH ROW EXECUTE FUNCTION graph.record_event();

CREATE TRIGGER record_event AFTER INSERT OR UPDATE ON graph.meeting_occurrence
FOR EACH ROW EXECUTE FUNCTION graph.record_event();

CREATE TRIGGER record_event AFTER INSERT OR UPDATE ON graph.meeting_capture
FOR EACH ROW EXECUTE FUNCTION graph.record_event();

CREATE TRIGGER record_event AFTER INSERT OR UPDATE OR DELETE ON graph.meeting_ticket
FOR EACH ROW EXECUTE FUNCTION graph.record_event();
