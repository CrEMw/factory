ALTER TABLE graph.meeting_series ADD COLUMN importers text[] NOT NULL DEFAULT '{}';

CREATE TABLE graph.meeting_ticket_mention (
    account text NOT NULL DEFAULT public.instance_account(),
    series text NOT NULL,
    occurrence text NOT NULL,
    capture_id text NOT NULL,
    segment_index integer NOT NULL CHECK (segment_index >= 0),
    legacy_id text NOT NULL,
    relation text NOT NULL,
    src_kind text NOT NULL DEFAULT 'ticket' CHECK (src_kind = 'ticket'),
    dst_kind text NOT NULL DEFAULT 'meeting' CHECK (dst_kind = 'meeting'),
    ticket_seq bigint REFERENCES public.tickets,
    PRIMARY KEY (account, series, occurrence, capture_id, segment_index, legacy_id, relation),
    FOREIGN KEY (account, series, occurrence, capture_id) REFERENCES graph.meeting_capture ON DELETE CASCADE,
    FOREIGN KEY (account, relation, src_kind, dst_kind) REFERENCES graph.rel_shape (account, rel, src_kind, dst_kind)
);

CREATE INDEX meeting_ticket_mention_key ON graph.meeting_ticket_mention (account, legacy_id) WHERE ticket_seq IS NULL;
GRANT SELECT, INSERT ON graph.meeting_ticket_mention TO hub;

-- Ticket key assignment and meeting import must see one another's committed state.
CREATE FUNCTION graph.lock_meeting_series_write() RETURNS void
LANGUAGE sql SET search_path TO 'pg_catalog', 'pg_temp'
AS $$
    SELECT pg_advisory_xact_lock(hashtextextended('graph.meeting_series:' || public.instance_account(), 0))
$$;

REVOKE ALL ON FUNCTION graph.lock_meeting_series_write() FROM PUBLIC;
GRANT EXECUTE ON FUNCTION graph.lock_meeting_series_write() TO hub;

-- Take the lock before a seed batch can lock existing tickets, including when an older Hub calls it.
ALTER FUNCTION graph.import_tickets(jsonb) RENAME TO import_tickets_batch;
CREATE FUNCTION graph.import_tickets(p_tickets jsonb) RETURNS jsonb
LANGUAGE plpgsql SET search_path TO 'pg_catalog', 'pg_temp'
AS $$
BEGIN
    IF NOT graph.scoped() THEN
        PERFORM graph.lock_meeting_series_write();
    END IF;
    RETURN graph.import_tickets_batch(p_tickets);
END;
$$;

REVOKE ALL ON FUNCTION graph.import_tickets(jsonb) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION graph.import_tickets(jsonb) TO hub;

CREATE FUNCTION graph.lock_meeting_ticket_match() RETURNS trigger
LANGUAGE plpgsql SET search_path TO 'pg_catalog', 'pg_temp'
AS $$
BEGIN
    IF NOT graph.scoped() THEN
        PERFORM graph.lock_meeting_series_write();
    END IF;
    RETURN NULL;
END;
$$;

CREATE TRIGGER ticket_lock_meeting_match BEFORE INSERT OR UPDATE OF legacy_id ON public.tickets
FOR EACH STATEMENT EXECUTE FUNCTION graph.lock_meeting_ticket_match();

CREATE FUNCTION graph.resolve_meeting_ticket_mentions() RETURNS trigger
LANGUAGE plpgsql SECURITY DEFINER SET search_path TO 'pg_catalog', 'pg_temp'
AS $$
BEGIN
    IF graph.scoped() OR (TG_OP = 'UPDATE' AND NEW.legacy_id IS NOT DISTINCT FROM OLD.legacy_id) THEN
        RETURN NULL;
    END IF;

    IF NOT EXISTS (SELECT 1 FROM graph.meeting_ticket_mention
                   WHERE account = public.instance_account() AND legacy_id = NEW.legacy_id AND ticket_seq IS NULL) THEN
        RETURN NULL;
    END IF;
    -- Keep evidence pending when the shape requires fields the importer cannot supply.
    PERFORM 1 FROM graph.property_validation_epoch WHERE singleton FOR SHARE;
    WITH mentions AS (
        UPDATE graph.meeting_ticket_mention AS m SET ticket_seq = NEW.seq
        WHERE m.account = public.instance_account() AND m.legacy_id = NEW.legacy_id
          AND m.ticket_seq IS NULL
          AND NOT EXISTS (
            SELECT 1 FROM graph.property_definition d
            WHERE (d.account,d.rel,d.src_kind,d.dst_kind) = (m.account,m.relation,m.src_kind,m.dst_kind)
              AND d.descriptor->'required' = 'true'::jsonb
              AND d.descriptor->>'storage' IS DISTINCT FROM 'native'
          )
        RETURNING m.account, m.series, m.occurrence, m.relation, m.capture_id, m.segment_index
    )
    INSERT INTO graph.meeting_ticket (account, series, occurrence, ticket_seq, relation, capture_id, segment_index)
    SELECT account, series, occurrence, NEW.seq, relation, capture_id, segment_index FROM mentions
    ON CONFLICT DO NOTHING;
    RETURN NULL;
END;
$$;

REVOKE ALL ON FUNCTION graph.lock_meeting_ticket_match(), graph.resolve_meeting_ticket_mentions() FROM PUBLIC;

CREATE TRIGGER ticket_resolve_meeting_mentions AFTER INSERT OR UPDATE OF legacy_id ON public.tickets
FOR EACH ROW WHEN (NEW.legacy_id IS NOT NULL) EXECUTE FUNCTION graph.resolve_meeting_ticket_mentions();
