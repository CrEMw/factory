-- Existing manifest-managed series keep generation zero until an importer binds a source.
ALTER TABLE graph.meeting_series
    ADD COLUMN binding jsonb,
    ADD COLUMN series_revision bigint NOT NULL DEFAULT 0,
    ADD CONSTRAINT meeting_series_binding_revision CHECK (
        (binding IS NULL AND series_revision = 0)
        OR (binding IS NOT NULL AND jsonb_typeof(binding) = 'object'
            AND series_revision BETWEEN 1 AND 9007199254740991)
    );

-- A rolled-back Hub must stop at its series upsert before it reaches occurrence evidence.
CREATE FUNCTION graph.require_bound_meeting_series_writer()
RETURNS trigger
LANGUAGE plpgsql
SET search_path TO pg_catalog, pg_temp
AS $$
BEGIN
    IF current_setting('factory.graph_owned_meeting_series', true) IS DISTINCT FROM 'on' THEN
        RAISE EXCEPTION 'graph-owned meeting series require a compatible Hub writer' USING ERRCODE = '55000';
    END IF;
    RETURN NEW;
END;
$$;

REVOKE ALL ON FUNCTION graph.require_bound_meeting_series_writer() FROM PUBLIC;
GRANT EXECUTE ON FUNCTION graph.require_bound_meeting_series_writer() TO hub;

CREATE TRIGGER require_bound_meeting_series_writer
BEFORE UPDATE ON graph.meeting_series
FOR EACH ROW WHEN (OLD.binding IS NOT NULL)
EXECUTE FUNCTION graph.require_bound_meeting_series_writer();
