CREATE FUNCTION plan.record_ticket_event() RETURNS trigger
    LANGUAGE plpgsql SECURITY DEFINER
    SET search_path TO 'pg_catalog', 'pg_temp'
    AS $$
BEGIN
    -- Inserting the next version closes its predecessor. Publish one invalidation for the replacement.
    IF TG_OP = 'UPDATE' AND current_setting('plan.closing', true) = '1' THEN
        RETURN NULL;
    END IF;

    INSERT INTO graph.event (account, kind, node_id)
    SELECT t.account, 'ticket', t.node_id
    FROM graph.ticket t
    WHERE (t.account, t.ticket_seq) = (NEW.account, NEW.ticket_seq);
    RETURN NULL;
END;
$$;

REVOKE ALL ON FUNCTION plan.record_ticket_event() FROM PUBLIC, hub;

CREATE TRIGGER record_ticket_event AFTER INSERT OR UPDATE OF valid_to ON plan.ticket_estimate
FOR EACH ROW EXECUTE FUNCTION plan.record_ticket_event();

CREATE TRIGGER record_ticket_event AFTER INSERT OR UPDATE OF valid_to ON plan.ticket_wsjf
FOR EACH ROW EXECUTE FUNCTION plan.record_ticket_event();
