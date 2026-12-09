-- Graph migrations must choose runtime privileges explicitly.
ALTER DEFAULT PRIVILEGES IN SCHEMA graph REVOKE ALL ON TABLES FROM hub;

REVOKE ALL ON TABLE
    graph.event,
    graph.event_cursor_key,
    graph.node_kind,
    graph.rel_shape,
    graph.property_definition,
    graph.node_write_policy,
    graph.circle,
    graph.circle_parent,
    graph.circle_member,
    graph.property_validation_epoch
FROM hub;

-- Owner-controlled triggers and graph.publish_events() write the event log.
REVOKE ALL ON SEQUENCE graph.event_id_seq FROM hub;
GRANT SELECT ON TABLE
    graph.event,
    graph.event_cursor_key,
    graph.node_kind,
    graph.rel_shape,
    graph.property_definition,
    graph.node_write_policy
TO hub;
