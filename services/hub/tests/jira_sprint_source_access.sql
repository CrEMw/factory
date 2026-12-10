-- Run against an empty, migrated test database as the installation owner.
BEGIN;

SELECT public.seed_instance('sprint-test', 'UTC', 20, NULL, '{}');
SELECT set_config('hub.actor', 'fixture', true), set_config('hub.actor_kind', 'seed', true);
INSERT INTO graph.circle (id, home) VALUES ('main', true), ('alpha', false), ('beta', false);
INSERT INTO graph.circle_parent (child, parent) VALUES ('alpha', 'main'), ('beta', 'main');
INSERT INTO graph.circle_member (circle, principal, can_write, agent_read) VALUES
    ('alpha', 'user:alice', true, true),
    ('alpha', 'user:circle-only', true, true),
    ('alpha', 'user:board-only', true, true),
    ('alpha', 'user:sprint-only', true, true),
    ('beta', 'user:source-only', true, true);

INSERT INTO sync.jira_sprint_access (site, boards, projects, readers)
    VALUES ('aaaa', ARRAY[11, 12]::bigint[], ARRAY['fixture/FIX'], ARRAY['retired']);
INSERT INTO sync.jira_sprint_scope (site, observed_at) VALUES ('aaaa', now());
INSERT INTO sync.jira_board_sprint (site, board_id, sprint_id)
    VALUES ('aaaa', 11, 21), ('aaaa', 12, 22), ('aaaa', 11, 23);
INSERT INTO sync.jira_sprint_member (site, sprint_id, issue_id, issue_key, project, first_observed_at)
    VALUES ('aaaa', 21, '101', 'FIX-1', 'fixture', now()),
           ('aaaa', 21, '102', 'FIX-2', 'fixture', now());
INSERT INTO graph.node (kind, key, circle_labels, writer_circle) VALUES
    ('jira_board', 'aaaa/11', ARRAY['alpha'], 'alpha'),
    ('jira_board', 'aaaa/12', ARRAY['beta'], 'beta'),
    ('jira_sprint', 'aaaa/21', ARRAY['alpha'], 'alpha'),
    ('jira_sprint', 'aaaa/22', ARRAY['alpha'], 'alpha'),
    ('jira_sprint', 'aaaa/23', ARRAY['beta'], 'beta'),
    ('ticket', 'ticket-1', ARRAY['alpha'], 'alpha'),
    ('ticket', 'ticket-2', ARRAY['alpha'], 'alpha');

-- Seed future physical membership records to exercise the SELECT and event
-- policies through the restricted runtime role.
ALTER TABLE graph.edge DISABLE TRIGGER jira_sprint_edge_guard;
INSERT INTO graph.edge (src, src_kind, rel, dst, dst_kind, properties)
    SELECT t.id, 'ticket', 'in_sprint', s.id, 'jira_sprint', jsonb_build_object('jira_issue_id', m.issue_id)
    FROM sync.jira_sprint_member m
    JOIN graph.node t ON t.key = 'ticket-' || right(m.issue_key, 1)
    JOIN graph.node s ON s.key = m.site || '/' || m.sprint_id;
SET CONSTRAINTS ALL IMMEDIATE;
ALTER TABLE graph.edge ENABLE TRIGGER jira_sprint_edge_guard;

DO $$ BEGIN
    IF (SELECT count(*) FROM graph.edge WHERE rel = 'in_sprint') <> 2
        OR (SELECT count(*) FROM graph.event WHERE kind = 'edge') <> 2 THEN
        RAISE EXCEPTION 'membership fixtures were not seeded';
    END IF;
END $$;

SET LOCAL ROLE hub;
SELECT set_config('hub.actor', 'service:jira-sprints', true), set_config('hub.actor_kind', 'service:jira-sprints', true);
INSERT INTO sync.jira_sprint_proof (site, principal, kind, object_id, expires_at) VALUES
    ('aaaa', 'alice', 'board', '11', now() + interval '1 minute'),
    ('aaaa', 'alice', 'board', '12', now() + interval '1 minute'),
    ('aaaa', 'alice', 'sprint', '21', now() + interval '1 minute'),
    ('aaaa', 'alice', 'sprint', '22', now() + interval '1 minute'),
    ('aaaa', 'alice', 'sprint', '23', now() + interval '1 minute'),
    ('aaaa', 'alice', 'issue', '101', now() + interval '1 minute'),
    ('aaaa', 'alice', 'issue', '102', now() - interval '1 minute'),
    ('aaaa', 'board-only', 'board', '11', now() + interval '1 minute'),
    ('aaaa', 'sprint-only', 'sprint', '21', now() + interval '1 minute'),
    ('aaaa', 'source-only', 'board', '11', now() + interval '1 minute'),
    ('aaaa', 'source-only', 'sprint', '21', now() + interval '1 minute'),
    ('aaaa', 'source-only', 'issue', '101', now() + interval '1 minute'),
    ('bbbb', 'circle-only', 'board', '11', now() + interval '1 minute');

SELECT set_config('hub.actor', 'user:alice', true), set_config('hub.actor_kind', 'human', true);
DO $$ BEGIN
    IF (SELECT array_agg(key ORDER BY key) FROM graph.node WHERE kind IN ('jira_board', 'jira_sprint'))
        IS DISTINCT FROM ARRAY['aaaa/11', 'aaaa/21']
        OR (SELECT array_agg(sprint_id) FROM sync.jira_board_sprint) IS DISTINCT FROM ARRAY[21]::bigint[]
        OR (SELECT array_agg(issue_id) FROM sync.jira_sprint_member) IS DISTINCT FROM ARRAY['101']
        OR (SELECT array_agg(properties ->> 'jira_issue_id') FROM graph.edge WHERE rel = 'in_sprint')
            IS DISTINCT FROM ARRAY['101']
        OR EXISTS (SELECT FROM graph.event WHERE kind = 'edge')
        OR EXISTS (SELECT FROM sync.jira_sprint_proof) THEN
        RAISE EXCEPTION 'source and circle scopes did not intersect';
    END IF;
    BEGIN
        INSERT INTO sync.jira_sprint_proof VALUES ('aaaa', 'alice', 'issue', '102', now() + interval '1 minute');
        RAISE EXCEPTION 'a reader issued their own source proof';
    EXCEPTION WHEN insufficient_privilege THEN
        NULL;
    END;
END $$;

SELECT set_config('hub.actor', 'user:circle-only', true);
DO $$ BEGIN
    IF EXISTS (SELECT FROM graph.node WHERE kind IN ('jira_board', 'jira_sprint'))
        OR EXISTS (SELECT FROM sync.jira_board_sprint) OR EXISTS (SELECT FROM sync.jira_sprint_member) THEN
        RAISE EXCEPTION 'circle access alone exposed Jira data';
    END IF;
END $$;

SELECT set_config('hub.actor', 'user:source-only', true);
DO $$ BEGIN
    IF EXISTS (SELECT FROM graph.node WHERE kind IN ('jira_board', 'jira_sprint'))
        OR EXISTS (SELECT FROM graph.edge WHERE rel = 'in_sprint') THEN
        RAISE EXCEPTION 'source access alone exposed graph data in another circle';
    END IF;
END $$;

SELECT set_config('hub.actor', 'user:board-only', true);
DO $$ BEGIN
    IF NOT EXISTS (SELECT FROM graph.node WHERE key = 'aaaa/11')
        OR EXISTS (SELECT FROM graph.node WHERE kind = 'jira_sprint')
        OR EXISTS (SELECT FROM sync.jira_board_sprint) THEN
        RAISE EXCEPTION 'board access alone exposed sprint data';
    END IF;
END $$;

SELECT set_config('hub.actor', 'user:sprint-only', true);
DO $$ BEGIN
    IF EXISTS (SELECT FROM graph.node WHERE kind IN ('jira_board', 'jira_sprint'))
        OR EXISTS (SELECT FROM sync.jira_board_sprint) OR EXISTS (SELECT FROM sync.jira_sprint_member) THEN
        RAISE EXCEPTION 'sprint proof without an authorized board exposed sprint data';
    END IF;
END $$;

SELECT set_config('hub.actor', 'service:jira-sprints', true), set_config('hub.actor_kind', 'service:jira-sprints', true);
DELETE FROM sync.jira_sprint_proof WHERE (site, principal, kind, object_id) = ('aaaa', 'alice', 'issue', '101');
SELECT set_config('hub.actor', 'user:alice', true), set_config('hub.actor_kind', 'agent', true);
DO $$ BEGIN
    IF (SELECT count(*) FROM graph.node WHERE key IN ('aaaa/21', 'ticket-1')) <> 2
        OR EXISTS (SELECT FROM sync.jira_sprint_member) OR EXISTS (SELECT FROM graph.edge WHERE rel = 'in_sprint') THEN
        RAISE EXCEPTION 'revoking source proof did not hide membership with visible endpoints';
    END IF;
END $$;

ROLLBACK;
