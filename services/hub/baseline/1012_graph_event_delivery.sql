ALTER TABLE graph.event ADD COLUMN delivery_position bigint;

CREATE UNIQUE INDEX event_delivery_position ON graph.event (delivery_position)
    WHERE delivery_position IS NOT NULL;
CREATE INDEX event_pending_delivery ON graph.event (id)
    WHERE delivery_position IS NULL;

CREATE FUNCTION graph.publish_events() RETURNS bigint
    LANGUAGE plpgsql SECURITY DEFINER
    SET search_path TO 'pg_catalog', 'pg_temp'
    AS $$
DECLARE
    tail bigint;
    published bigint;
BEGIN
    -- Take the lock before reading any rows. Only the publisher holds it through commit.
    PERFORM pg_advisory_xact_lock(hashtext('graph.event'), hashtext('delivery'));
    SELECT coalesce(max(delivery_position), 0) INTO tail
    FROM graph.event WHERE delivery_position IS NOT NULL;

    -- Include the entire committed snapshot before the read applies access filters and its page limit.
    WITH numbered AS (
        SELECT account, xid, id, tail + row_number() OVER (ORDER BY id) AS position
        FROM graph.event WHERE delivery_position IS NULL
    )
    UPDATE graph.event e SET delivery_position = numbered.position
    FROM numbered WHERE (e.account, e.xid, e.id) = (numbered.account, numbered.xid, numbered.id);

    GET DIAGNOSTICS published = ROW_COUNT;
    RETURN tail + published;
END;
$$;

REVOKE ALL ON FUNCTION graph.publish_events() FROM PUBLIC;
GRANT EXECUTE ON FUNCTION graph.publish_events() TO hub;
