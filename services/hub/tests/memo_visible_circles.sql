-- Run against an empty, migrated test database as the installation owner. The statements share one statement
-- start time when they arrive in one message, so only the actor and the circle epoch separate the memo keys.
BEGIN;

SELECT public.seed_instance('memo-test', 'UTC', 20, NULL, '{}');
INSERT INTO auth."user" (id, name, email, "emailVerified") VALUES
    ('memo-admin', 'Policy administrator', 'memo-admin@example.test', true),
    ('memo-reader', 'Reader', 'memo-reader@example.test', true);
INSERT INTO graph.circle_policy_admin (user_id) VALUES ('memo-admin');

SET LOCAL ROLE hub;
SELECT set_config('hub.actor', 'user:memo-admin', true), set_config('hub.actor_kind', 'agent', true),
    set_config('hub.actor_meta', '{"claim":{"why":"Synthetic memo fixture"}}', true);
SELECT graph.apply_circle_policy(0, 'memo-grant', '{
    "circles":[{"id":"home","home":true},{"id":"side","home":false}],
    "parents":[{"child":"side","parent":"home"}],
    "memberships":[{"circle":"side","userId":"memo-reader","canWrite":false,"agentRead":true,"canSchema":false,"isOwner":false}]
}');
DO $$ BEGIN
    IF graph.visible_circles() <> ARRAY[]::text[] THEN
        RAISE EXCEPTION 'the admin without memberships sees %', graph.visible_circles();
    END IF;
END $$;

-- Another actor gets its own result, not the memo of the previous one.
SELECT set_config('hub.actor', 'user:memo-reader', true);
DO $$ BEGIN
    IF graph.visible_circles() <> ARRAY['home', 'side'] THEN
        RAISE EXCEPTION 'the reader sees %', graph.visible_circles();
    END IF;
    IF current_setting('hub.visible_circles_key', true) IS NULL THEN
        RAISE EXCEPTION 'the result was not kept';
    END IF;
END $$;

-- A policy change in the same transaction raises the circle epoch: the reader's agent loses read access at once.
SELECT set_config('hub.actor', 'user:memo-admin', true);
SELECT graph.apply_circle_policy(1, 'memo-revoke', '{
    "circles":[{"id":"home","home":true},{"id":"side","home":false}],
    "parents":[{"child":"side","parent":"home"}],
    "memberships":[{"circle":"side","userId":"memo-reader","canWrite":false,"agentRead":false,"canSchema":false,"isOwner":false}]
}');
SELECT set_config('hub.actor', 'user:memo-reader', true);
DO $$ BEGIN
    IF graph.visible_circles() <> ARRAY[]::text[] THEN
        RAISE EXCEPTION 'the reader''s agent still sees %', graph.visible_circles();
    END IF;
END $$;

ROLLBACK;
