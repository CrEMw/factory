-- Run against an empty, migrated test database as the installation owner.
BEGIN;

SELECT public.seed_instance('team-registration-test', 'UTC', 20, NULL, '{}');
INSERT INTO auth."user" (id, name, email, "emailVerified") VALUES
    ('team-admin', 'Policy administrator', 'team-admin@example.test', true),
    ('team-reader', 'Team reader', 'team-reader@example.test', true);
INSERT INTO graph.circle_policy_admin (user_id) VALUES ('team-admin');

SET LOCAL ROLE hub;
SELECT set_config('hub.actor', 'user:team-admin', true), set_config('hub.actor_kind', 'agent', true),
    set_config('hub.actor_meta', '{"claim":{"why":"Synthetic virtual team fixture"}}', true);
SELECT graph.apply_circle_policy(0, 'team-registration-fixture', '{
    "circles":[{"id":"home","home":true},{"id":"reviewed-team","home":false},{"id":"other","home":false}],
    "parents":[{"child":"reviewed-team","parent":"home"},{"child":"other","parent":"home"}],
    "memberships":[
        {"circle":"reviewed-team","userId":"team-admin","canWrite":false,"agentRead":true,"canSchema":false,"isOwner":false},
        {"circle":"reviewed-team","userId":"team-reader","canWrite":false,"agentRead":true,"canSchema":false,"isOwner":false}
    ]
}');

SELECT set_config('hub.actor', 'user:team-reader', true);
DO $$ BEGIN
    BEGIN
        PERFORM graph.register_virtual_team('example', 'Example team', 'reviewed-team');
        RAISE EXCEPTION 'a reader registered a virtual team';
    EXCEPTION WHEN SQLSTATE 'GRDEN' THEN NULL;
    END;
END $$;

SELECT set_config('hub.actor', 'user:team-admin', true), set_config('hub.actor_meta', '{}', true);
DO $$ BEGIN
    BEGIN
        PERFORM graph.register_virtual_team('example', 'Example team', 'reviewed-team');
        RAISE EXCEPTION 'a policy administrator agent registered a team without a claim';
    EXCEPTION WHEN SQLSTATE 'GRDEN' THEN NULL;
    END;
END $$;

SELECT set_config('hub.actor_meta', '{"claim":{"why":"Synthetic virtual team registration"}}', true);
DO $$ DECLARE first_registration record; retry record;
BEGIN
    BEGIN
        PERFORM graph.register_virtual_team('example', 'Example team', 'other');
        RAISE EXCEPTION 'a policy administrator registered a team into an invisible circle';
    EXCEPTION WHEN SQLSTATE 'GRDEN' THEN NULL;
    END;
    SELECT * INTO STRICT first_registration FROM graph.register_virtual_team('example', 'Example team', 'reviewed-team');
    SELECT * INTO STRICT retry FROM graph.register_virtual_team('example', 'Example team', 'reviewed-team');
    IF NOT first_registration.created OR retry.created OR first_registration.id IS DISTINCT FROM retry.id
        OR first_registration.label <> 'virtual_team' OR (SELECT count(*) FROM graph.node WHERE kind = 'virtual_team') <> 1
        OR graph.writable(ARRAY['reviewed-team'], 'reviewed-team') THEN
        RAISE EXCEPTION 'team registration duplicated a node or left ordinary writes enabled';
    END IF;
END $$;

ROLLBACK;
