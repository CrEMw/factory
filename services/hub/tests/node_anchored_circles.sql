-- Run against an empty, migrated test database as the installation owner.
BEGIN;

SELECT public.seed_instance('anchor-test', 'UTC', 20, NULL, '{}');
INSERT INTO auth."user" (id, name, email, "emailVerified") VALUES
    ('anchor-operator', 'Policy operator', 'operator@example.test', true),
    ('anchor-owner', 'Personal scope owner', 'owner@example.test', true),
    ('anchor-team-member', 'Team member', 'member@example.test', true),
    ('anchor-roster-login', 'Roster login', 'roster@example.test', true),
    ('anchor-newcomer', 'New account', 'newcomer@example.test', true);
INSERT INTO graph.circle_policy_admin (user_id) VALUES ('anchor-operator');

SELECT set_config('hub.actor', 'fixture', true), set_config('hub.actor_kind', 'seed', true);
INSERT INTO graph.node_kind (kind) VALUES ('person'), ('virtual_team'), ('anchor_fixture') ON CONFLICT DO NOTHING;
INSERT INTO graph.rel_shape (rel, src_kind, dst_kind) VALUES ('anchor_relation', 'anchor_fixture', 'anchor_fixture');
-- These numbers read 7r8 to 7rf in GraphQL.
INSERT INTO graph.node (id, kind, key) VALUES
    (7944, 'person', 'owner'), (7945, 'virtual_team', 'test-team'), (7946, 'anchor_fixture', 'first'),
    (7947, 'anchor_fixture', 'second'), (7949, 'person', 'roster-person'),
    (7950, 'virtual_team', 'second-team'), (7951, 'person', 'second-person');
INSERT INTO graph.person (node_id, handle, name)
    SELECT id, key, key FROM graph.node WHERE kind = 'person' AND key IN ('owner', 'roster-person', 'second-person');
INSERT INTO graph.person_directory_identity (handle, tenant_id, object_id, registered_by, registered_kind)
    VALUES ('owner', '9d3e2cad-1d3e-4e31-b1ae-4a2398814fd0', 'b5fb85da-bcad-4c5c-bef6-98dc86998764', 'fixture', 'human'),
           ('roster-person', '9d3e2cad-1d3e-4e31-b1ae-4a2398814fd0', 'de16b78c-3beb-4262-90e0-1ae183dad125', 'fixture', 'human');
SELECT set_config('hub.actor', 'user:anchor-owner', true), set_config('hub.actor_kind', 'human', true),
    set_config('hub.fresh', 'on', true), set_config('hub.entra_tenant_id', '9d3e2cad-1d3e-4e31-b1ae-4a2398814fd0', true),
    set_config('hub.entra_object_id', 'b5fb85da-bcad-4c5c-bef6-98dc86998764', true);
INSERT INTO graph.person_login (user_id, handle) VALUES ('anchor-owner', 'owner');

SELECT set_config('hub.actor', 'fixture', true), set_config('hub.actor_kind', 'seed', true);
INSERT INTO graph.edge (src, src_kind, rel, dst, dst_kind)
    SELECT a.id, a.kind, 'anchor_relation', b.id, b.kind FROM graph.node a, graph.node b
    WHERE a.kind = 'anchor_fixture' AND a.key = 'first' AND b.kind = a.kind AND b.key = 'second';
SELECT set_config('fixture.anchor_edge', (SELECT id::text FROM graph.edge WHERE rel = 'anchor_relation'), true);

SET LOCAL ROLE hub;
SELECT set_config('hub.actor', 'user:anchor-operator', true), set_config('hub.actor_kind', 'agent', true),
    set_config('hub.actor_meta', '{"claim":{"why":"Synthetic node anchor fixture"}}', true);
DO $$ BEGIN
    IF graph.apply_circle_policy(0, 'anchor-fixture-initial', jsonb_build_object(
        'circles', '[{"id":"home","home":true},{"id":"pilot","home":false}]'::jsonb,
        'parents', '[{"child":"pilot","parent":"home"}]'::jsonb,
        'memberships', '[{"circle":"pilot","userId":"anchor-owner","canWrite":false,"agentRead":true,"canSchema":false,"isOwner":false}]'::jsonb,
        'classifyNodes', '[
            {"recordId":"7946","circleLabels":["pilot"],"writerCircle":"pilot"},
            {"recordId":"7947","circleLabels":["pilot"],"writerCircle":"pilot"}
        ]'::jsonb,
        'classifyEdges', jsonb_build_array(jsonb_build_object('recordId', current_setting('fixture.anchor_edge'),
            'circleLabels', ARRAY['home', 'pilot'], 'writerCircle', 'pilot'))
    )) IS DISTINCT FROM '{"revision":1}'::jsonb THEN
        RAISE EXCEPTION 'fixture prerequisite scope could not be initialized';
    END IF;
END $$;

DO $$ DECLARE
    personal constant text := '7r8';
    team constant text := '7r9';
    policy jsonb := jsonb_build_object(
        'circles', jsonb_build_array(jsonb_build_object('id', personal, 'home', false), jsonb_build_object('id', team, 'home', false)),
        'parents', jsonb_build_array(jsonb_build_object('child', personal, 'parent', 'pilot'),
            jsonb_build_object('child', team, 'parent', 'home')),
        'memberships', jsonb_build_array(
            jsonb_build_object('circle', personal, 'userId', 'anchor-owner', 'canWrite', false,
                'agentRead', true, 'canSchema', false, 'isOwner', false),
            jsonb_build_object('circle', team, 'userId', 'anchor-team-member', 'canWrite', false,
                'agentRead', true, 'canSchema', false, 'isOwner', false),
            jsonb_build_object('circle', team, 'userId', 'person-7rd', 'canWrite', false,
                'agentRead', true, 'canSchema', false, 'isOwner', false)),
        'revokeMemberships', '[{"circle":"pilot","userId":"anchor-owner"}]'::jsonb,
        'classifyNodes', jsonb_build_array(jsonb_build_object('recordId', '7945',
            'circleLabels', ARRAY[team], 'writerCircle', team))
    );
BEGIN
    IF graph.apply_circle_policy(1, 'anchor-fixture-convert', policy) IS DISTINCT FROM '{"revision":2}'::jsonb
        OR graph.apply_circle_policy(1, 'anchor-fixture-convert', policy) IS DISTINCT FROM '{"revision":2}'::jsonb THEN
        RAISE EXCEPTION 'node-anchored policy or its exact retry failed';
    END IF;
    BEGIN
        PERFORM graph.apply_circle_policy(2, 'anchor-fixture-person-descendant', jsonb_build_object(
            'parents', jsonb_build_array(jsonb_build_object('child', team, 'parent', personal))));
        RAISE EXCEPTION 'a team could inherit access to a personal scope';
    EXCEPTION WHEN SQLSTATE 'GRCIR' THEN NULL;
    END;
    BEGIN
        PERFORM graph.apply_circle_policy(2, 'anchor-fixture-invalid-kind',
            '{"circles":[{"id":"7ra","home":false}],
              "parents":[{"child":"7ra","parent":"home"}]}');
        RAISE EXCEPTION 'a regular data node could anchor a circle';
    EXCEPTION WHEN SQLSTATE 'GRCIR' THEN NULL;
    END;
    BEGIN
        PERFORM graph.apply_circle_policy(2, 'anchor-fixture-privileged-roster', jsonb_build_object(
            'memberships', jsonb_build_array(jsonb_build_object('circle', team,
                'userId', 'person-7rd', 'canWrite', true,
                'agentRead', true, 'canSchema', false, 'isOwner', false))));
        RAISE EXCEPTION 'a roster entry gained privileges beyond read access';
    EXCEPTION WHEN SQLSTATE 'GRCIR' OR SQLSTATE '22023' THEN NULL;
    END;
END $$;

SELECT set_config('hub.actor', 'user:anchor-owner', true);
DO $$ BEGIN
    IF NOT (ARRAY['home', 'pilot', '7r8'] <@ graph.visible_circles())
        OR (SELECT count(*) FROM graph.node WHERE kind = 'anchor_fixture') <> 2
        OR (SELECT count(*) FROM graph.edge WHERE rel = 'anchor_relation') <> 1
        OR EXISTS (SELECT FROM graph.node WHERE kind = 'virtual_team') THEN
        RAISE EXCEPTION 'personal scope did not preserve the records or isolate team data';
    END IF;
END $$;

SELECT set_config('hub.actor', 'user:anchor-team-member', true);
DO $$ BEGIN
    IF NOT ('7r9' = ANY(graph.visible_circles()))
        OR NOT EXISTS (SELECT FROM graph.node WHERE kind = 'virtual_team')
        OR EXISTS (SELECT FROM graph.node WHERE kind = 'anchor_fixture')
        OR EXISTS (SELECT FROM graph.edge WHERE rel = 'anchor_relation') THEN
        RAISE EXCEPTION 'team membership lost team access or widened the personal scope';
    END IF;
END $$;

SELECT set_config('hub.actor', 'user:anchor-newcomer', true);
DO $$ BEGIN
    IF cardinality(graph.visible_circles()) <> 0 OR EXISTS (SELECT FROM graph.node) THEN
        RAISE EXCEPTION 'a new account acquired an existing scope without membership';
    END IF;
END $$;

SELECT set_config('hub.actor', 'user:anchor-roster-login', true);
DO $$ BEGIN
    IF cardinality(graph.visible_circles()) <> 0 THEN
        RAISE EXCEPTION 'an account without a verified person binding acquired roster access';
    END IF;
END $$;

RESET ROLE;
SELECT set_config('hub.actor_kind', 'human', true),
    set_config('hub.entra_object_id', 'de16b78c-3beb-4262-90e0-1ae183dad125', true);
INSERT INTO graph.person_login (user_id, handle) VALUES ('anchor-roster-login', 'roster-person');
SET LOCAL ROLE hub;
SELECT set_config('hub.actor_kind', 'agent', true);
DO $$ BEGIN
    IF NOT ('7r9' = ANY(graph.visible_circles()))
        OR NOT EXISTS (SELECT FROM graph.node WHERE kind = 'virtual_team')
        OR EXISTS (SELECT FROM graph.node WHERE kind = 'anchor_fixture') THEN
        RAISE EXCEPTION 'the verified login of a frozen roster person did not get exactly team access';
    END IF;
END $$;

SELECT set_config('hub.actor', 'user:anchor-operator', true);
DO $$ DECLARE other text; BEGIN
    IF graph.apply_circle_policy(2, 'anchor-fixture-revoke-roster', '{"revokeMemberships":[
        {"circle":"7r9","userId":"person-7rd"}]}'::jsonb)
        IS DISTINCT FROM '{"revision":3}'::jsonb THEN
        RAISE EXCEPTION 'roster revocation failed';
    END IF;
    IF graph.apply_circle_policy(3, 'anchor-fixture-numbers', '{
        "circles":[{"id":"7re","home":false}],"parents":[{"child":"7re","parent":"home"}],
        "memberships":[{"circle":"7re","userId":"person-7rf","canWrite":false,"agentRead":true,
            "canSchema":false,"isOwner":false}]}') IS DISTINCT FROM '{"revision":4}'::jsonb THEN
        RAISE EXCEPTION 'a node number did not anchor a circle';
    END IF;
    -- Any other spelling is refused, also in a revocation, where a silent no-op would look successful.
    FOR other IN SELECT unnest(ARRAY['7950', '07re', '7rg', '55a48g00008008000000000001']) LOOP
        BEGIN
            PERFORM graph.apply_circle_policy(4, 'anchor-fixture-spelling', jsonb_build_object(
                'circles', jsonb_build_array(jsonb_build_object('id', other, 'home', false)),
                'parents', jsonb_build_array(jsonb_build_object('child', other, 'parent', 'home'))));
            RAISE EXCEPTION 'spelling % anchored a circle', other;
        EXCEPTION WHEN SQLSTATE 'GRCIR' THEN NULL;
        END;
        BEGIN
            PERFORM graph.apply_circle_policy(4, 'anchor-fixture-spelling', jsonb_build_object('revokeMemberships',
                jsonb_build_array(jsonb_build_object('circle', '7re', 'userId', 'person-' || other))));
            RAISE EXCEPTION 'spelling % named a roster entry', other;
        EXCEPTION WHEN SQLSTATE 'GRCIR' THEN NULL;
        END;
    END LOOP;
    BEGIN
        PERFORM graph.apply_circle_policy(4, 'anchor-fixture-prefix',
            '{"circles":[{"id":"node-7re","home":false}],"parents":[{"child":"node-7re","parent":"home"}]}');
        RAISE EXCEPTION 'the old prefix created an ordinary circle';
    EXCEPTION WHEN SQLSTATE 'GRCIR' THEN NULL;
    END;
    BEGIN
        PERFORM graph.apply_circle_policy(4, 'anchor-fixture-uuid', '{"classifyNodes":[{"circleLabels":["home"],
            "recordId":"a5533300-0000-4000-8000-000000000003","writerCircle":"home"}]}');
        RAISE EXCEPTION 'a UUID named a record';
    EXCEPTION WHEN SQLSTATE '22023' THEN NULL;
    END;
END $$;
RESET ROLE;
DO $$ BEGIN
    IF NOT EXISTS (SELECT FROM graph.circle_node_anchor WHERE (circle, node_id) = ('7re', 7950))
        OR NOT EXISTS (SELECT FROM graph.circle_member WHERE (circle, principal) = ('7re', 'person:7rf'))
        OR (SELECT array_agg(graph.short_id(n)) FROM unnest(ARRAY[1, 10, 32, 5998, 9223372036854775807]) n)
            <> ARRAY['1', 'a', '010', '5ve', '7zzzzzzzzzzzz'] THEN
        RAISE EXCEPTION 'a node number did not name its circle and roster entry';
    END IF;
END $$;
SET LOCAL ROLE hub;
SELECT set_config('hub.actor', 'user:anchor-roster-login', true);
DO $$ BEGIN
    IF cardinality(graph.visible_circles()) <> 0 THEN
        RAISE EXCEPTION 'revoked roster access remained active';
    END IF;
END $$;

RESET ROLE;
SELECT set_config('hub.actor', 'user:anchor-owner', true), set_config('hub.actor_kind', 'human', true);
UPDATE graph.person_login SET retired_at = now(), retired_by = 'user:anchor-owner' WHERE user_id = 'anchor-owner';
SET LOCAL ROLE hub;
SELECT set_config('hub.actor_kind', 'agent', true);
DO $$ BEGIN
    IF cardinality(graph.visible_circles()) <> 0 OR EXISTS (SELECT FROM graph.node) OR EXISTS (SELECT FROM graph.edge) THEN
        RAISE EXCEPTION 'a retired person login retained personal scope through a stale explicit grant';
    END IF;
END $$;

ROLLBACK;
