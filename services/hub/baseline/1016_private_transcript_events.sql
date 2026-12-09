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
        IF v_link.private_owner IS NOT NULL THEN
            -- A reader must see the transcript and the ticket before receiving this event.
            -- A capture that was already removed by a cascade produces no additional event.
            SELECT c.node_id, t.node_id INTO v_node, v_other
            FROM graph.meeting_capture c JOIN graph.ticket t USING (account)
            WHERE c.account = v_account AND t.ticket_seq = v_link.ticket_seq
              AND (c.series, c.occurrence, c.external_id, c.private_owner) =
                  (v_link.series, v_link.occurrence, v_link.capture_id, v_link.private_owner);
        ELSE
            SELECT t.node_id, o.node_id INTO v_node, v_other
            FROM graph.ticket t JOIN graph.meeting_occurrence o USING (account)
            WHERE t.account = v_account AND t.ticket_seq = v_link.ticket_seq
              AND o.series = v_link.series AND o.occurrence = v_link.occurrence;
        END IF;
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

ALTER TABLE graph.event ENABLE ROW LEVEL SECURITY;
CREATE POLICY event_read ON graph.event FOR SELECT TO hub
USING (
    account = public.instance_account() AND graph.visible(circle_labels)
    AND EXISTS (SELECT FROM graph.node n WHERE (n.account, n.id) = (event.account, event.node_id))
    AND (other_node_id IS NULL OR EXISTS (
        SELECT FROM graph.node n WHERE (n.account, n.id) = (event.account, event.other_node_id)
    ))
);

-- Ticket history includes copies of edge endpoints and must honor the same edge policy.
ALTER TABLE public.ticket_change ENABLE ROW LEVEL SECURITY;
CREATE POLICY ticket_change_read ON public.ticket_change FOR SELECT TO hub
USING (
    account = public.instance_account()
    AND (edge_id IS NULL OR EXISTS (
        SELECT FROM graph.edge e WHERE (e.account, e.id) = (ticket_change.account, ticket_change.edge_id)
    ))
);
CREATE POLICY ticket_change_append ON public.ticket_change FOR INSERT TO hub
WITH CHECK (account = public.instance_account());
