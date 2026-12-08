-- A complete snapshot for each mapped Jira project. Keeping source edges outside graph.edge preserves
-- Jira relationship types, foreign endpoints and cycles without changing the scheduling graph.
CREATE TABLE sync.jira_project_graph (
    hub_project text PRIMARY KEY,
    cloud_id text NOT NULL,
    jira_project text NOT NULL,
    synced_at timestamp with time zone NOT NULL DEFAULT now(),
    graph jsonb NOT NULL CHECK (jsonb_typeof(graph) = 'object')
);

GRANT SELECT, INSERT, UPDATE ON TABLE sync.jira_project_graph TO hub;
