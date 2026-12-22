-- Run against an empty, migrated test database as the installation owner. The edge read policy must show the same
-- edges as before migration 1045, when graph.edge_readable() ran as the caller under the node and rel_shape policies.
BEGIN;

SELECT public.seed_instance('edge-test', 'UTC', 20, NULL, '{}');
SELECT set_config('hub.actor', 'fixture', true), set_config('hub.actor_kind', 'seed', true);

-- graph.edge_readable() applies these read policies itself: a change to them must change the function too.
DO $$
BEGIN
    IF (SELECT string_agg(tablename || '.' || policyname || ':' || permissive, ' ' ORDER BY tablename, policyname)
        FROM pg_policies WHERE schemaname = 'graph' AND tablename IN ('node', 'rel_shape') AND cmd IN ('SELECT', 'ALL'))
        IS DISTINCT FROM 'node.jira_node_read:RESTRICTIVE node.meeting_child_read:RESTRICTIVE node.node_read:PERMISSIVE '
            'node.work_node_read:RESTRICTIVE rel_shape.rel_shape_scope:PERMISSIVE' THEN
        RAISE EXCEPTION 'the node or rel_shape read policies changed: update graph.edge_readable() and this test';
    END IF;
    -- The bodies count too: graph.edge_readable() and graph.node_kind_visible() copy these conditions, so a tightened
    -- node, node_kind or rel_shape read policy must fail here until both functions follow it.
    IF (SELECT md5(string_agg(tablename || '.' || policyname || ':' || permissive || ':' || coalesce(qual, ''), ' '
            ORDER BY tablename, policyname))
        FROM pg_policies WHERE schemaname = 'graph' AND tablename IN ('node', 'node_kind', 'rel_shape')
            AND cmd IN ('SELECT', 'ALL'))
        IS DISTINCT FROM 'feae5111ff26b5c0d4b1ee4884f4d38e' THEN
        RAISE EXCEPTION 'the body of a node, node_kind or rel_shape read policy changed: update graph.edge_readable(), '
            'graph.node_kind_visible() and this test';
    END IF;
END $$;

INSERT INTO graph.circle (id, home) VALUES ('main', true), ('alpha', false), ('beta', false);
INSERT INTO graph.circle_parent (child, parent) VALUES ('alpha', 'main'), ('beta', 'main');
INSERT INTO graph.circle_member (circle, principal, can_write, agent_read) VALUES
    ('alpha', 'user:alice', true, true), ('beta', 'user:bob', true, false);
INSERT INTO graph.node_kind (kind, circle_labels) VALUES
    ('edge_alpha', ARRAY['alpha']), ('edge_beta', ARRAY['beta']), ('edge_open', NULL);
INSERT INTO graph.rel_shape (rel, src_kind, dst_kind, circle_labels)
SELECT 'edge_link', s, d, l FROM unnest(ARRAY['edge_alpha', 'edge_beta', 'edge_open']) s,
    unnest(ARRAY['edge_alpha', 'edge_beta', 'edge_open']) d, (VALUES (NULL::text[])) v(l);
INSERT INTO graph.rel_shape (rel, src_kind, dst_kind, circle_labels) VALUES
    ('edge_alpha_link', 'edge_open', 'edge_open', ARRAY['alpha']), ('edge_beta_link', 'edge_open', 'edge_open', ARRAY['beta']);
INSERT INTO graph.node (kind, key, circle_labels, writer_circle) VALUES
    ('edge_alpha', 'a1', ARRAY['alpha'], 'alpha'), ('edge_alpha', 'a2', ARRAY['alpha', 'beta'], 'alpha'),
    ('edge_beta', 'b1', ARRAY['beta'], 'beta'), ('edge_open', 'o1', ARRAY['main'], 'main'),
    ('edge_open', 'o2', ARRAY['alpha'], 'alpha'), ('edge_open', 'o3', ARRAY['beta'], 'beta'),
    ('edge_open', 'o4', ARRAY['main'], 'main'), ('edge_open', 'o5', ARRAY['alpha', 'beta'], 'beta');
-- An edge for every ordered pair of nodes and every relation shape between their kinds.
DO $$
DECLARE
    s record;
    d record;
    r text;
BEGIN
    FOR s IN SELECT id, kind FROM graph.node WHERE kind LIKE 'edge\_%' LOOP
        FOR d IN SELECT id, kind FROM graph.node WHERE kind LIKE 'edge\_%' AND id <> s.id LOOP
            FOREACH r IN ARRAY ARRAY['edge_link', 'edge_alpha_link', 'edge_beta_link'] LOOP
                CONTINUE WHEN NOT EXISTS (SELECT FROM graph.rel_shape WHERE (rel, src_kind, dst_kind) = (r, s.kind, d.kind));
                -- The edge trigger derives the labels from the endpoints and the shape.
                INSERT INTO graph.edge (src, src_kind, rel, dst, dst_kind) VALUES (s.id, s.kind, r, d.id, d.kind);
            END LOOP;
        END LOOP;
    END LOOP;
    -- Closed copies labelled only with the home circle, so the endpoint checks alone decide. The edge trigger
    -- refuses such labels; replica mode skips the triggers.
    SET LOCAL session_replication_role = replica;
    INSERT INTO graph.edge (src, src_kind, rel, dst, dst_kind, state, created_by, circle_labels, writer_circle,
        valid_to, close_reason, closed_by)
    SELECT src, src_kind, rel, dst, dst_kind, 'proposed', 'fixture', ARRAY['main'], 'main', now(), 'removed', 'fixture'
    FROM graph.edge WHERE rel LIKE 'edge\_%';
    SET LOCAL session_replication_role = origin;
    IF (SELECT count(*) FROM graph.edge WHERE rel LIKE 'edge\_%') < 100 THEN
        RAISE EXCEPTION 'the fixture has too few edges: %', (SELECT count(*) FROM graph.edge WHERE rel LIKE 'edge\_%');
    END IF;
END $$;

-- graph.edge_readable() before migration 1045: it runs as the caller, so the node and rel_shape policies apply.
CREATE FUNCTION pg_temp.edge_readable_before(
    p_account text, p_relation text, p_src_kind text, p_dst_kind text, p_src bigint, p_dst bigint, p_labels text[]
) RETURNS boolean LANGUAGE sql STABLE AS $$
    SELECT p_account = public.instance_account() AND graph.fact_visible(p_labels)
      AND EXISTS (SELECT FROM graph.rel_shape r
                  WHERE (r.account, r.rel, r.src_kind, r.dst_kind) = (p_account, p_relation, p_src_kind, p_dst_kind)
                    AND graph.visible(r.circle_labels))
      AND EXISTS (SELECT FROM graph.node n WHERE (n.account, n.id) = (p_account, p_src))
      AND EXISTS (SELECT FROM graph.node n WHERE (n.account, n.id) = (p_account, p_dst))
$$;
CREATE TEMP TABLE edge_all AS SELECT * FROM graph.edge;
CREATE TEMP TABLE node_all AS SELECT * FROM graph.node;
GRANT SELECT ON edge_all, node_all TO hub;

SET LOCAL ROLE hub;
DO $$
DECLARE
    a text[];
    diff bigint;
    seen bigint;
    total bigint := 0;
BEGIN
    FOREACH a SLICE 1 IN ARRAY ARRAY[['user:alice', 'human'], ['user:alice', 'agent'], ['user:bob', 'human'],
        ['user:bob', 'agent'], ['user:nobody', 'human'], ['service:jira-sprints', 'service:jira-sprints'],
        ['bot:ci', 'service'], ['', '']] LOOP
        PERFORM set_config('hub.actor', a[1], true), set_config('hub.actor_kind', a[2], true);
        SELECT count(*) INTO diff FROM (
            (SELECT id FROM graph.edge
             EXCEPT SELECT id FROM edge_all e
             WHERE pg_temp.edge_readable_before(e.account, e.rel, e.src_kind, e.dst_kind, e.src, e.dst, e.circle_labels))
            UNION ALL
            (SELECT id FROM edge_all e
             WHERE pg_temp.edge_readable_before(e.account, e.rel, e.src_kind, e.dst_kind, e.src, e.dst, e.circle_labels)
             EXCEPT SELECT id FROM graph.edge)) d;
        IF diff <> 0 THEN
            RAISE EXCEPTION '% (%) sees % edges that differ from the caller-side check', a[1], a[2], diff;
        END IF;
        -- Migration 1056 wrote graph.node_readable() into the node policy. No fixture node has a restrictive case.
        SELECT count(*) INTO diff FROM (
            (SELECT id FROM graph.node
             EXCEPT SELECT id FROM node_all n WHERE graph.node_readable(n.account, n.kind, n.id, n.key, n.circle_labels))
            UNION ALL
            (SELECT id FROM node_all n WHERE graph.node_readable(n.account, n.kind, n.id, n.key, n.circle_labels)
             EXCEPT SELECT id FROM graph.node)) d;
        IF diff <> 0 THEN
            RAISE EXCEPTION '% (%) sees % nodes that differ from graph.node_readable()', a[1], a[2], diff;
        END IF;
        SELECT count(*) INTO seen FROM graph.edge;
        total := total + seen;
    END LOOP;
    -- The member of alpha sees only edges between nodes of alpha and main, and the non-members see none.
    PERFORM set_config('hub.actor', 'user:alice', true), set_config('hub.actor_kind', 'human', true);
    IF NOT EXISTS (SELECT FROM graph.edge) OR EXISTS (
        SELECT FROM graph.edge e JOIN edge_all x USING (id)
        WHERE NOT x.circle_labels <@ ARRAY['main', 'alpha']) THEN
        RAISE EXCEPTION 'the member of alpha does not see exactly the edges of alpha and main';
    END IF;
    PERFORM set_config('hub.actor', 'user:nobody', true);
    IF EXISTS (SELECT FROM graph.edge) THEN
        RAISE EXCEPTION 'a non-member sees edges';
    END IF;
    IF total = 0 THEN
        RAISE EXCEPTION 'no actor sees an edge';
    END IF;
END $$;

ROLLBACK;
