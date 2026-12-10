-- Polling credentials authorize the importer to read Jira. A separate, expiring
-- record of each reader's Jira access is required to publish an imported fact.
CREATE TABLE sync.jira_sprint_proof (
    site text NOT NULL CHECK (site ~ '^[0-9a-f-]{1,64}$'),
    principal text NOT NULL CHECK (principal ~ '^[A-Za-z0-9_-]{1,128}$'),
    kind text NOT NULL CHECK (kind IN ('board', 'sprint', 'issue')),
    object_id text NOT NULL CHECK (object_id ~ '^[1-9][0-9]{0,29}$'),
    expires_at timestamptz NOT NULL CHECK (isfinite(expires_at)),
    PRIMARY KEY (site, principal, kind, object_id)
);

ALTER TABLE sync.jira_sprint_proof ENABLE ROW LEVEL SECURITY;
GRANT SELECT, INSERT, UPDATE, DELETE ON sync.jira_sprint_proof TO hub;
CREATE POLICY jira_sprint_proof_importer ON sync.jira_sprint_proof TO hub
USING (current_setting('hub.actor', true) IS NOT DISTINCT FROM 'service:jira-sprints'
    AND current_setting('hub.actor_kind', true) IS NOT DISTINCT FROM 'service:jira-sprints');

CREATE FUNCTION graph.jira_sprint_proven(p_site text, p_kind text, p_object_id text)
    RETURNS boolean
    LANGUAGE sql STABLE SECURITY DEFINER SET search_path TO 'pg_catalog', 'pg_temp' AS $$
    SELECT EXISTS (
        SELECT FROM sync.jira_sprint_proof p
        WHERE (p.site, p.principal, p.kind, p.object_id)
            = (p_site, graph.meeting_reader(), p_kind, p_object_id)
          AND p.expires_at > statement_timestamp()
    )
$$;
REVOKE ALL ON FUNCTION graph.jira_sprint_proven(text, text, text) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION graph.jira_sprint_proven(text, text, text) TO hub;

-- Existing Jira nodes use site/numeric-id keys. The read policy remains
-- restrictive, so these checks are additional to the graph's circle policy.
CREATE OR REPLACE FUNCTION graph.jira_sprint_reader(
    p_account text, p_site text, p_board_id bigint, p_sprint_id bigint, p_project text
) RETURNS boolean
    LANGUAGE sql STABLE SECURITY DEFINER SET search_path TO 'pg_catalog', 'pg_temp' AS $$
    SELECT p_account = public.instance_account() AND (p_board_id IS NOT NULL OR p_sprint_id IS NOT NULL) AND EXISTS (
        SELECT FROM sync.jira_sprint_access a
        WHERE (a.account, a.site) = (p_account, p_site)
          AND (p_project IS NULL OR p_project = ANY(a.projects))
          AND (p_board_id IS NULL OR (
              p_board_id = ANY(a.boards)
              AND graph.jira_sprint_proven(p_site, 'board', p_board_id::text)
          ))
          AND (p_sprint_id IS NULL OR (
              graph.jira_sprint_proven(p_site, 'sprint', p_sprint_id::text)
              AND EXISTS (
                  SELECT FROM sync.jira_board_sprint b
                  JOIN graph.node board ON (board.account, board.kind, board.key)
                      = (b.account, 'jira_board', b.site || '/' || b.board_id)
                  JOIN graph.node sprint ON (sprint.account, sprint.kind, sprint.key)
                      = (b.account, 'jira_sprint', b.site || '/' || b.sprint_id)
                  WHERE (b.account, b.site, b.sprint_id) = (p_account, p_site, p_sprint_id)
                    AND b.board_id = ANY(a.boards)
                    AND (p_board_id IS NULL OR b.board_id = p_board_id)
                    AND board.retired_at IS NULL AND sprint.retired_at IS NULL
                    AND graph.node_readable(board.account, board.kind, board.id, board.key, board.circle_labels)
                    AND graph.node_readable(sprint.account, sprint.kind, sprint.id, sprint.key, sprint.circle_labels)
                    AND graph.jira_sprint_proven(p_site, 'board', b.board_id::text)
              )
          ))
    )
$$;

ALTER POLICY jira_board_sprint_read ON sync.jira_board_sprint
    USING (graph.jira_sprint_reader(account, site, board_id, sprint_id, NULL));

ALTER POLICY jira_sprint_member_read ON sync.jira_sprint_member
    USING (graph.jira_sprint_reader(account, site, NULL, sprint_id, project || '/' || split_part(issue_key, '-', 1))
        AND graph.jira_sprint_proven(site, 'issue', issue_id));

ALTER POLICY jira_sprint_issue_read ON sync.jira_sprint_issue
    USING (account = public.instance_account() AND (
        graph.jira_sprint_ingest()
        OR (graph.ticket_visible(ticket_seq) AND EXISTS (
            SELECT FROM sync.jira_sprint_member m
            WHERE (m.account, m.site, m.issue_id)
                = (jira_sprint_issue.account, jira_sprint_issue.site, jira_sprint_issue.issue_id)
        ))
    ));

CREATE POLICY jira_sprint_edge_read ON graph.edge AS RESTRICTIVE FOR SELECT TO hub
USING (
    (src_kind, rel, dst_kind) <> ('ticket', 'in_sprint', 'jira_sprint')
    OR graph.jira_sprint_ingest()
    OR EXISTS (
        SELECT FROM graph.node n
        WHERE (n.account, n.id) = (edge.account, edge.dst)
          AND graph.jira_sprint_proven(split_part(n.key, '/', 1), 'issue', edge.properties ->> 'jira_issue_id')
    )
);

-- An invalidation currently stores its endpoints but has no edge identity or
-- Jira issue ID. Publishing these invalidations by endpoint alone would expose
-- an issue's sprint membership to readers who only have sprint access.
CREATE POLICY jira_sprint_event_read ON graph.event AS RESTRICTIVE FOR SELECT TO hub
USING (
    kind <> 'edge' OR NOT EXISTS (
        SELECT FROM graph.node src
        JOIN graph.node dst ON (dst.account, dst.id) = (event.account, event.other_node_id)
        WHERE (src.account, src.id) = (event.account, event.node_id)
          AND (src.kind, dst.kind) = ('ticket', 'jira_sprint')
    )
);
