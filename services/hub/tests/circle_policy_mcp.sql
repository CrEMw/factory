-- Run against an empty, migrated test database as the installation owner.
BEGIN;

SELECT public.seed_instance('policy-test', 'UTC', 20, NULL, '{}');
INSERT INTO auth."user" (id, name, email, "emailVerified") VALUES
    ('policy-admin', 'Policy admin', 'policy-admin@example.test', true),
    ('policy-member', 'Policy member', 'policy-member@example.test', true);
INSERT INTO graph.circle_policy_admin (user_id) VALUES ('policy-admin');
INSERT INTO graph.ontology_admin (principal) VALUES ('user:policy-member');

SELECT set_config('hub.actor', 'fixture', true), set_config('hub.actor_kind', 'seed', true);
INSERT INTO graph.node_kind (kind) VALUES ('policy_record');
INSERT INTO graph.rel_shape (rel, src_kind, dst_kind) VALUES ('policy_link', 'policy_record', 'policy_record'),
    ('policy_closed', 'policy_record', 'policy_record');
INSERT INTO graph.node (kind, key) VALUES ('policy_record', 'first'), ('policy_record', 'second'),
    ('policy_record', 'unknown');
INSERT INTO graph.edge (src, src_kind, rel, dst, dst_kind)
    SELECT a.id, a.kind, r.rel, b.id, b.kind FROM graph.node a, graph.node b, graph.rel_shape r
    WHERE a.key = 'first' AND b.key = 'second' AND r.account = public.instance_account()
      AND r.rel IN ('policy_link', 'policy_closed');
UPDATE graph.edge SET valid_to = now(), closed_by = 'fixture', close_reason = 'removed' WHERE rel = 'policy_closed';
SELECT set_config('fixture.node_id', (SELECT id::text FROM graph.node WHERE key = 'first'), true),
    set_config('fixture.node_scope', (SELECT scope_id::text FROM graph.node WHERE key = 'second'), true),
    set_config('fixture.edge_scope', (SELECT scope_id::text FROM graph.edge WHERE rel = 'policy_link'), true),
    set_config('fixture.closed_scope', (SELECT scope_id::text FROM graph.edge WHERE rel = 'policy_closed'), true);

SET LOCAL ROLE hub;
DO $$ BEGIN
    IF NOT graph.circle_policy_bootstrap_available() OR graph.circle_policy_revision() IS NOT NULL THEN
        RAISE EXCEPTION 'bootstrap startup and actor authorization were conflated';
    END IF;
END $$;

SELECT set_config('hub.actor', 'user:policy-member', true), set_config('hub.actor_kind', 'human', true);
DO $$ BEGIN
    IF graph.circle_policy_revision() IS NOT NULL THEN
        RAISE EXCEPTION 'an ontology administrator became a circle policy administrator';
    END IF;
    BEGIN
        PERFORM graph.apply_circle_policy(0, 'not-authorized', '{}');
        RAISE EXCEPTION 'ordinary actor could apply circle policy';
    EXCEPTION WHEN SQLSTATE 'GRDEN' THEN NULL;
    END;
    BEGIN
        INSERT INTO graph.circle_policy_admin (user_id) VALUES ('policy-member');
        RAISE EXCEPTION 'ordinary actor could grant policy administration';
    EXCEPTION WHEN insufficient_privilege THEN NULL;
    END;
END $$;

SELECT set_config('hub.actor', 'user:policy-admin', true), set_config('hub.actor_kind', 'agent', true),
    set_config('hub.actor_meta', '{}', true);
DO $$ BEGIN
    IF graph.circle_policy_revision() <> 0 OR graph.scope_ready() THEN
        RAISE EXCEPTION 'bootstrap policy revision or home state was incorrect';
    END IF;
    BEGIN
        PERFORM graph.apply_circle_policy(0, 'missing-claim', '{}');
        RAISE EXCEPTION 'MCP agent updated circle policy without a claim';
    EXCEPTION WHEN SQLSTATE 'GRDEN' THEN NULL;
    END;
END $$;

SELECT set_config('hub.actor_meta', '{"client":"test-client","claim":{"why":"Synthetic policy acceptance"}}', true);
SELECT set_config('fixture.policy', jsonb_build_object(
    'circles', '[{"id":"main","home":true},{"id":"review","home":false}]'::jsonb,
    'parents', '[{"child":"review","parent":"main"}]'::jsonb,
    'memberships', '[{"circle":"review","userId":"policy-member","canWrite":true,"agentRead":true,"canSchema":false,"isOwner":false}]'::jsonb,
    'classifyNodes', jsonb_build_array(
        jsonb_build_object('recordId', current_setting('fixture.node_id'), 'circleLabels', ARRAY['review'], 'writerCircle', 'review'),
        jsonb_build_object('recordId', current_setting('fixture.node_scope'), 'circleLabels', ARRAY['review'], 'writerCircle', 'review')
    ),
    'classifyEdges', jsonb_build_array(
        jsonb_build_object('recordId', current_setting('fixture.edge_scope'), 'circleLabels', ARRAY['review','main'], 'writerCircle', 'review'),
        jsonb_build_object('recordId', current_setting('fixture.closed_scope'), 'circleLabels', ARRAY['review','main'], 'writerCircle', 'review')
    )
)::text, true);

DO $$ DECLARE policy jsonb := current_setting('fixture.policy')::jsonb;
BEGIN
    IF graph.apply_circle_policy(0, 'bootstrap', policy) IS DISTINCT FROM '{"revision":1}'::jsonb THEN
        RAISE EXCEPTION 'reviewed bootstrap failed';
    END IF;
    policy := jsonb_set(policy, '{circles}', jsonb_build_array(policy->'circles'->1, policy->'circles'->0));
    IF graph.apply_circle_policy(0, 'bootstrap', policy) IS DISTINCT FROM '{"revision":1}'::jsonb THEN
        RAISE EXCEPTION 'a canonical bootstrap retry changed its result';
    END IF;
    BEGIN
        PERFORM graph.apply_circle_policy(0, 'bootstrap', '{}');
        RAISE EXCEPTION 'a mismatched retry reused a request key';
    EXCEPTION WHEN SQLSTATE 'GRCFL' THEN NULL;
    END;
    BEGIN
        PERFORM graph.apply_circle_policy(0, 'stale-revision', '{}');
        RAISE EXCEPTION 'a stale request could overwrite policy';
    EXCEPTION WHEN SQLSTATE 'GRCFL' THEN NULL;
    END;
    BEGIN
        PERFORM graph.apply_circle_policy(1, 'orphan', '{"circles":[{"id":"orphan","home":false}]}');
        RAISE EXCEPTION 'a policy left a circle disconnected';
    EXCEPTION WHEN SQLSTATE 'GRCIR' THEN NULL;
    END;
    BEGIN
        PERFORM graph.apply_circle_policy(1, 'relabeled', jsonb_build_object('classifyNodes', jsonb_build_array(
            jsonb_build_object('recordId', current_setting('fixture.node_id'), 'circleLabels', ARRAY['main'], 'writerCircle', 'main')
        )));
        RAISE EXCEPTION 'reviewed classification could be widened';
    EXCEPTION WHEN SQLSTATE 'GRCIR' THEN NULL;
    END;
    IF graph.circle_policy_revision() <> 1 OR NOT graph.scope_ready() OR EXISTS (SELECT FROM graph.node) THEN
        RAISE EXCEPTION 'control capability altered data visibility';
    END IF;
END $$;

SELECT set_config('hub.actor', 'user:policy-member', true);
DO $$ BEGIN
    IF (SELECT count(*) FROM graph.node) <> 2 OR (SELECT count(*) FROM graph.edge) <> 2
        OR (SELECT count(*) FROM graph.edge_v) <> 1
        OR NOT EXISTS (SELECT FROM graph.node WHERE id::text = current_setting('fixture.node_id'))
        OR NOT EXISTS (SELECT FROM graph.edge WHERE scope_id::text = current_setting('fixture.edge_scope'))
        OR NOT EXISTS (SELECT FROM graph.edge WHERE scope_id::text = current_setting('fixture.closed_scope') AND valid_to IS NOT NULL) THEN
        RAISE EXCEPTION 'classification did not preserve stable IDs and quarantine unknown facts';
    END IF;
END $$;

SELECT set_config('hub.actor', 'user:policy-admin', true);
DO $$ BEGIN
    IF graph.apply_circle_policy(1, 'revoke-member',
       '{"revokeMemberships":[{"circle":"review","userId":"policy-member"}]}')
       IS DISTINCT FROM '{"revision":2}'::jsonb THEN
        RAISE EXCEPTION 'explicit membership revocation failed';
    END IF;
END $$;

SELECT set_config('hub.actor', 'user:policy-member', true);
DO $$ BEGIN
    IF EXISTS (SELECT FROM graph.node) OR EXISTS (SELECT FROM graph.edge) THEN
        RAISE EXCEPTION 'membership revocation left classified facts visible';
    END IF;
END $$;

RESET ROLE;
DELETE FROM graph.circle_policy_admin WHERE user_id = 'policy-admin';
SET LOCAL ROLE hub;
SELECT set_config('hub.actor', 'user:policy-admin', true);
DO $$ BEGIN
    IF graph.circle_policy_bootstrap_available() OR graph.circle_policy_revision() IS NOT NULL THEN
        RAISE EXCEPTION 'revoked administrator retained circle policy authority';
    END IF;
END $$;

ROLLBACK;
