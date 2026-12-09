-- Source identities are account, Jira Cloud site, and the immutable numeric Jira ID.
INSERT INTO graph.node_kind (account, kind)
SELECT scopes.account, kind
FROM (SELECT 'template' AS account UNION SELECT account FROM public.instance WHERE id) scopes
CROSS JOIN (VALUES ('jira_board'), ('jira_sprint')) kinds(kind);

INSERT INTO graph.rel_shape (account, rel, src_kind, dst_kind, single, acyclic, needs_confirm)
SELECT scopes.account, rel, src_kind, dst_kind, false, false, false
FROM (SELECT 'template' AS account UNION SELECT account FROM public.instance WHERE id) scopes
CROSS JOIN (VALUES
    ('visible_on_board', 'jira_sprint', 'jira_board'),
    ('in_sprint', 'ticket', 'jira_sprint'),
    ('participates_in_sprint', 'project', 'jira_sprint'),
    ('plans_sprint', 'meeting', 'jira_sprint'),
    ('reviews_sprint', 'meeting', 'jira_sprint')
) shapes(rel, src_kind, dst_kind);

INSERT INTO graph.property_definition (account, node_kind, key, descriptor)
SELECT k.account, k.kind, properties.key, jsonb_build_object('type', properties.type, 'description', properties.description)
FROM graph.node_kind k
JOIN (VALUES
    ('jira_board', 'site', 'string', 'Jira Cloud site ID.'),
    ('jira_board', 'board_id', 'string', 'Jira board ID.'),
    ('jira_sprint', 'site', 'string', 'Jira Cloud site ID.'),
    ('jira_sprint', 'sprint_id', 'string', 'Jira sprint ID.'),
    ('jira_sprint', 'origin_board_id', 'string', 'The board where Jira created the sprint, if supplied.'),
    ('jira_sprint', 'goal', 'string', 'Sprint goal from Jira.'),
    ('jira_sprint', 'state', 'string', 'Sprint state from Jira.'),
    ('jira_sprint', 'start_date', 'datetime', 'Jira startDate.'),
    ('jira_sprint', 'end_date', 'datetime', 'Jira endDate.'),
    ('jira_sprint', 'activated_date', 'datetime', 'Jira activatedDate, if supplied.'),
    ('jira_sprint', 'complete_date', 'datetime', 'Jira completeDate, if supplied.')
) properties(kind, key, type, description) USING (kind);

INSERT INTO graph.property_definition (account, rel, src_kind, dst_kind, key, descriptor)
SELECT r.account, r.rel, r.src_kind, r.dst_kind, properties.key,
    jsonb_build_object('type', properties.type, 'description', properties.description)
FROM graph.rel_shape r
CROSS JOIN (VALUES
    ('jira_issue_id', 'string', 'Immutable Jira issue ID at this source site.'),
    ('first_observed_at', 'datetime', 'First observation of this assignment in a complete Jira snapshot.'),
    ('last_observed_at', 'datetime', 'First complete later snapshot in which this assignment was absent.')
) properties(key, type, description)
WHERE (r.rel, r.src_kind, r.dst_kind) = ('in_sprint', 'ticket', 'jira_sprint');

CREATE TABLE sync.jira_sprint_access (
    account text PRIMARY KEY DEFAULT public.instance_account(),
    site text NOT NULL CHECK (site ~ '^[0-9a-f-]{1,64}$'),
    boards bigint[] NOT NULL CHECK (cardinality(boards) BETWEEN 1 AND 50),
    projects text[] NOT NULL CHECK (cardinality(projects) > 0),
    readers text[] NOT NULL CHECK (cardinality(readers) BETWEEN 1 AND 500)
);
ALTER TABLE sync.jira_sprint_access ENABLE ROW LEVEL SECURITY;
GRANT SELECT, INSERT, UPDATE, DELETE ON sync.jira_sprint_access TO hub;
CREATE POLICY jira_sprint_access_seed ON sync.jira_sprint_access TO hub
USING (account = public.instance_account()
    AND current_setting('hub.actor', true) IS NOT DISTINCT FROM 'jira-sprint-readers'
    AND current_setting('hub.actor_kind', true) IS NOT DISTINCT FROM 'seed');

CREATE TABLE sync.jira_sprint_scope (
    account text NOT NULL DEFAULT public.instance_account(),
    site text NOT NULL,
    observed_at timestamptz NOT NULL,
    PRIMARY KEY (account, site)
);

CREATE TABLE sync.jira_board_sprint (
    account text NOT NULL DEFAULT public.instance_account(),
    site text NOT NULL,
    board_id bigint NOT NULL CHECK (board_id > 0),
    sprint_id bigint NOT NULL CHECK (sprint_id > 0),
    PRIMARY KEY (account, site, board_id, sprint_id),
    FOREIGN KEY (account, site) REFERENCES sync.jira_sprint_scope (account, site)
);

CREATE TABLE sync.jira_sprint_issue (
    account text NOT NULL DEFAULT public.instance_account(),
    site text NOT NULL,
    issue_id text NOT NULL CHECK (issue_id ~ '^[1-9][0-9]{0,29}$'),
    ticket_seq bigint NOT NULL REFERENCES public.tickets (seq),
    PRIMARY KEY (account, site, issue_id),
    UNIQUE (account, ticket_seq),
    FOREIGN KEY (account, site) REFERENCES sync.jira_sprint_scope (account, site)
);

CREATE TABLE sync.jira_sprint_member (
    account text NOT NULL DEFAULT public.instance_account(),
    site text NOT NULL,
    sprint_id bigint NOT NULL CHECK (sprint_id > 0),
    issue_id text NOT NULL CHECK (issue_id ~ '^[1-9][0-9]{0,29}$'),
    issue_key text NOT NULL,
    project text NOT NULL,
    first_observed_at timestamptz NOT NULL,
    last_observed_at timestamptz,
    PRIMARY KEY (account, site, sprint_id, issue_id, first_observed_at),
    FOREIGN KEY (account, site) REFERENCES sync.jira_sprint_scope (account, site),
    CHECK (last_observed_at IS NULL OR first_observed_at < last_observed_at)
);

CREATE UNIQUE INDEX jira_sprint_member_open
ON sync.jira_sprint_member (account, site, sprint_id, issue_id) WHERE last_observed_at IS NULL;
CREATE INDEX jira_sprint_member_issue ON sync.jira_sprint_member (account, site, issue_id);

CREATE FUNCTION graph.jira_sprint_ingest() RETURNS boolean
LANGUAGE sql STABLE SET search_path TO 'pg_catalog', 'pg_temp' AS $$
    SELECT NOT graph.scoped()
        AND current_setting('hub.actor', true) IS NOT DISTINCT FROM 'service:jira-sprints'
        AND current_setting('hub.actor_kind', true) IS NOT DISTINCT FROM 'service:jira-sprints'
$$;

REVOKE ALL ON FUNCTION graph.jira_sprint_ingest() FROM PUBLIC;
GRANT EXECUTE ON FUNCTION graph.jira_sprint_ingest() TO hub;

CREATE FUNCTION graph.jira_sprint_reader(
    p_account text, p_site text, p_board_id bigint, p_sprint_id bigint, p_project text
) RETURNS boolean
LANGUAGE sql STABLE SECURITY DEFINER SET search_path TO 'pg_catalog', 'pg_temp' AS $$
    SELECT p_account = public.instance_account() AND NOT graph.scoped() AND EXISTS (
        SELECT FROM sync.jira_sprint_access a
        WHERE (a.account, a.site) = (p_account, p_site)
          AND graph.meeting_reader() = ANY(a.readers)
          AND (p_board_id IS NULL OR p_board_id = ANY(a.boards))
          AND (p_project IS NULL OR p_project = ANY(a.projects))
          AND (p_sprint_id IS NULL OR EXISTS (
              SELECT FROM sync.jira_board_sprint b
              WHERE (b.account, b.site, b.sprint_id) = (p_account, p_site, p_sprint_id)
                AND b.board_id = ANY(a.boards)
          ))
    )
$$;

REVOKE ALL ON FUNCTION graph.jira_sprint_reader(text, text, bigint, bigint, text) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION graph.jira_sprint_reader(text, text, bigint, bigint, text) TO hub;

ALTER TABLE sync.jira_sprint_scope ENABLE ROW LEVEL SECURITY;
ALTER TABLE sync.jira_board_sprint ENABLE ROW LEVEL SECURITY;
ALTER TABLE sync.jira_sprint_issue ENABLE ROW LEVEL SECURITY;
ALTER TABLE sync.jira_sprint_member ENABLE ROW LEVEL SECURITY;
GRANT SELECT, INSERT, UPDATE, DELETE ON
    sync.jira_sprint_scope, sync.jira_board_sprint, sync.jira_sprint_member TO hub;
GRANT SELECT, INSERT ON sync.jira_sprint_issue TO hub;

CREATE POLICY jira_sprint_scope_ingest ON sync.jira_sprint_scope TO hub
USING (account = public.instance_account() AND graph.jira_sprint_ingest());
CREATE POLICY jira_board_sprint_read ON sync.jira_board_sprint FOR SELECT TO hub
USING (graph.jira_sprint_reader(account, site, board_id, NULL, NULL));
CREATE POLICY jira_board_sprint_ingest ON sync.jira_board_sprint TO hub
USING (account = public.instance_account() AND graph.jira_sprint_ingest());
CREATE POLICY jira_sprint_issue_read ON sync.jira_sprint_issue FOR SELECT TO hub
USING (account = public.instance_account() AND (
    graph.jira_sprint_ingest() OR EXISTS (
        SELECT FROM sync.jira_sprint_member m
        WHERE (m.account, m.site, m.issue_id) = (jira_sprint_issue.account, jira_sprint_issue.site, jira_sprint_issue.issue_id)
    )
));
CREATE POLICY jira_sprint_issue_ingest ON sync.jira_sprint_issue FOR INSERT TO hub
WITH CHECK (account = public.instance_account() AND graph.jira_sprint_ingest());
CREATE POLICY jira_sprint_member_read ON sync.jira_sprint_member FOR SELECT TO hub
USING (graph.jira_sprint_reader(account, site, NULL, sprint_id, project || '/' || split_part(issue_key, '-', 1)));
CREATE POLICY jira_sprint_member_ingest ON sync.jira_sprint_member TO hub
USING (account = public.instance_account() AND graph.jira_sprint_ingest());

-- These facts are read from Jira or trusted meeting source records, including on legacy graph write paths.
CREATE POLICY jira_node_read ON graph.node AS RESTRICTIVE FOR SELECT TO hub
USING (CASE kind
    WHEN 'jira_board' THEN graph.jira_sprint_ingest() OR
        graph.jira_sprint_reader(account, split_part(key, '/', 1), split_part(key, '/', 2)::bigint, NULL, NULL)
    WHEN 'jira_sprint' THEN graph.jira_sprint_ingest() OR
        graph.jira_sprint_reader(account, split_part(key, '/', 1), NULL, split_part(key, '/', 2)::bigint, NULL)
    ELSE true
END);
CREATE POLICY jira_node_create ON graph.node AS RESTRICTIVE FOR INSERT TO hub
WITH CHECK (kind NOT IN ('jira_board', 'jira_sprint') OR graph.jira_sprint_ingest());
CREATE POLICY jira_node_update ON graph.node AS RESTRICTIVE FOR UPDATE TO hub
USING (kind NOT IN ('jira_board', 'jira_sprint') OR graph.jira_sprint_ingest());

CREATE FUNCTION graph.jira_sprint_edge_guard() RETURNS trigger
LANGUAGE plpgsql SET search_path TO 'pg_catalog', 'pg_temp' AS $$
BEGIN
    RAISE EXCEPTION 'Jira sprint relationships are source-owned' USING ERRCODE = 'GRJIR';
END;
$$;

REVOKE ALL ON FUNCTION graph.jira_sprint_edge_guard() FROM PUBLIC;
GRANT EXECUTE ON FUNCTION graph.jira_sprint_edge_guard() TO hub;

CREATE TRIGGER jira_sprint_edge_guard BEFORE INSERT OR UPDATE ON graph.edge FOR EACH ROW
WHEN ((NEW.src_kind, NEW.rel, NEW.dst_kind) IN (
    ('jira_sprint', 'visible_on_board', 'jira_board'),
    ('ticket', 'in_sprint', 'jira_sprint'),
    ('project', 'participates_in_sprint', 'jira_sprint'),
    ('meeting', 'plans_sprint', 'jira_sprint'),
    ('meeting', 'reviews_sprint', 'jira_sprint')
)) EXECUTE FUNCTION graph.jira_sprint_edge_guard();
