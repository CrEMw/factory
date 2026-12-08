-- Existing manifest-managed series keep generation zero until an importer binds a source.
ALTER TABLE graph.meeting_series
    ADD COLUMN binding jsonb,
    ADD COLUMN series_revision bigint NOT NULL DEFAULT 0,
    ADD CONSTRAINT meeting_series_binding_revision CHECK (
        (binding IS NULL AND series_revision = 0)
        OR (binding IS NOT NULL AND jsonb_typeof(binding) = 'object'
            AND series_revision BETWEEN 1 AND 9007199254740991)
    );
