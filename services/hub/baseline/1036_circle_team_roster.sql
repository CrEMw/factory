-- Team rosters identify existing graph people before those people have a Hub login.
ALTER TABLE graph.circle_member DROP CONSTRAINT circle_member_principal_check;
ALTER TABLE graph.circle_member ADD CONSTRAINT circle_member_principal_check CHECK (
    principal ~ '^user:[A-Za-z0-9_-]{1,128}$' OR (
        principal ~ '^person:[0-9a-hjkmnp-tv-z]{1,27}$' AND NOT (can_write OR can_schema OR is_owner)
    )
);

CREATE FUNCTION graph.circle_policy_member_principal(p_circle text, p_id text) RETURNS text
    LANGUAGE plpgsql STABLE STRICT SET search_path TO 'pg_catalog', 'pg_temp' AS $$
DECLARE
    direct_principal text := 'user:' || p_id;
    roster_principal text := 'person:' || substr(p_id, 8);
BEGIN
    IF NOT starts_with(p_id, 'person-') OR graph.circle_node_uuid('node-' || substr(p_id, 8)) IS NULL THEN
        RETURN direct_principal;
    END IF;
    IF NOT EXISTS (SELECT FROM graph.circle_node_anchor a WHERE a.circle = p_circle
                   AND a.account = public.instance_account() AND a.node_kind = 'virtual_team') THEN
        -- Preserve ordinary direct grants made before this namespace was reserved for team rosters.
        IF EXISTS (SELECT FROM auth."user" WHERE id = p_id) OR EXISTS (
            SELECT FROM graph.circle_member m WHERE (m.circle, m.principal) = (p_circle, direct_principal)
        ) THEN
            RETURN direct_principal;
        END IF;
        RAISE EXCEPTION 'a roster entry requires an anchored virtual team' USING ERRCODE = 'GRCIR';
    END IF;
    IF EXISTS (SELECT FROM auth."user" WHERE id = p_id) AND NOT EXISTS (
        SELECT FROM graph.circle_member m WHERE (m.circle, m.principal) = (p_circle, roster_principal)
    ) THEN
        RAISE EXCEPTION 'roster ID conflicts with a Hub identity' USING ERRCODE = 'GRCFL';
    END IF;
    RETURN roster_principal;
END
$$;

CREATE FUNCTION graph.check_team_circle_roster() RETURNS trigger
    LANGUAGE plpgsql SECURITY DEFINER SET search_path TO 'pg_catalog', 'pg_temp' AS $$
DECLARE
    local_account text := public.instance_account();
    person_scope uuid := graph.circle_node_uuid('node-' || substr(NEW.principal, 8));
BEGIN
    IF NOT EXISTS (
        SELECT FROM graph.circle_node_anchor a
        JOIN graph.node n ON (n.account, n.id, n.kind) = (a.account, a.node_id, a.node_kind)
        WHERE a.circle = NEW.circle AND a.account = local_account AND a.node_kind = 'virtual_team'
          AND n.retired_at IS NULL
        FOR SHARE OF n
    ) OR NOT EXISTS (
        SELECT FROM graph.node n JOIN graph.person p ON (p.account, p.node_id) = (n.account, n.id)
        WHERE n.account = local_account AND n.scope_id = person_scope AND n.kind = 'person'
          AND n.retired_at IS NULL AND NOT p.is_agent
        FOR SHARE OF n, p
    ) THEN
        RAISE EXCEPTION 'a roster entry requires an active virtual team and a local human person' USING ERRCODE = 'GRCIR';
    END IF;
    RETURN NEW;
END
$$;

CREATE TRIGGER check_team_circle_roster BEFORE INSERT OR UPDATE ON graph.circle_member
    FOR EACH ROW WHEN (starts_with(NEW.principal, 'person:')) EXECUTE FUNCTION graph.check_team_circle_roster();

CREATE OR REPLACE FUNCTION graph.circle_member_principals(p_actor text) RETURNS text[]
    LANGUAGE sql STABLE SECURITY DEFINER SET search_path TO 'pg_catalog', 'pg_temp' AS $$
    SELECT array_prepend(p_actor, ARRAY(
        SELECT 'person:' || substr(graph.circle_node_ref(n.scope_id), 6)
        FROM auth."user" u
        JOIN graph.person_login l ON l.user_id = u.id
        JOIN graph.person p ON (p.account, p.handle) = (l.account, l.handle)
        JOIN graph.node n ON (n.account, n.id, n.kind) = (p.account, p.node_id, 'person')
        WHERE u.id = substr(p_actor, 6) AND p_actor = 'user:' || u.id AND u."emailVerified"
          AND current_setting('hub.actor_kind', true) IN ('human', 'agent')
          AND l.account = public.instance_account() AND l.retired_at IS NULL
          AND n.retired_at IS NULL AND NOT p.is_agent
    ))
$$;

REVOKE ALL ON FUNCTION graph.circle_policy_member_principal(text, text), graph.check_team_circle_roster(),
    graph.circle_member_principals(text) FROM PUBLIC, hub, hub_web;

CREATE OR REPLACE FUNCTION graph.apply_circle_policy(p_expected_revision integer, p_request_key text, p_policy jsonb) RETURNS jsonb
    LANGUAGE plpgsql SECURITY DEFINER SET search_path TO 'pg_catalog', 'pg_temp' AS $$
DECLARE
    actor text := current_setting('hub.actor', true);
    actor_kind text := current_setting('hub.actor_kind', true);
    meta jsonb := nullif(current_setting('hub.actor_meta', true), '')::jsonb;
    caller_id text;
    instance text;
    policy jsonb;
    prior graph.circle_policy_request;
    revision integer;
    changed integer := 0;
    rows integer;
BEGIN
    IF actor IS NULL OR actor !~ '^user:[A-Za-z0-9_-]{1,128}$'
        OR actor_kind IS NULL OR actor_kind NOT IN ('human', 'agent')
        OR (actor_kind = 'agent' AND (jsonb_typeof(meta->'claim'->'why') IS DISTINCT FROM 'string'
                                    OR meta->'claim'->>'why' !~ '[^[:space:]]')) THEN
        RAISE EXCEPTION 'circle policy is not writable' USING ERRCODE = 'GRDEN';
    END IF;

    SELECT a.user_id INTO caller_id FROM graph.circle_policy_admin a JOIN auth."user" u ON u.id = a.user_id
    WHERE a.user_id = substr(actor, 6) FOR SHARE OF a, u;
    IF NOT FOUND THEN
        RAISE EXCEPTION 'circle policy is not writable' USING ERRCODE = 'GRDEN';
    END IF;

    IF current_setting('transaction_isolation') <> 'read committed'
        OR p_expected_revision IS NULL OR p_expected_revision < 0 OR p_request_key IS NULL
        OR p_request_key !~ '^[A-Za-z0-9][A-Za-z0-9._:-]{0,127}$' THEN
        RAISE EXCEPTION 'invalid circle policy request' USING ERRCODE = '22023';
    END IF;

    policy := graph.canonical_circle_policy(p_policy);
    instance := public.instance_account();
    SELECT s.revision INTO revision FROM graph.circle_policy_state s WHERE s.singleton FOR UPDATE;
    SELECT r.* INTO prior FROM graph.circle_policy_request r
    WHERE r.user_id = caller_id AND r.request_key = p_request_key;
    IF FOUND THEN
        IF (prior.expected_revision, prior.policy) IS DISTINCT FROM (p_expected_revision, policy) THEN
            RAISE EXCEPTION 'circle policy request conflicts with its recorded request' USING ERRCODE = 'GRCFL';
        END IF;
        RETURN jsonb_build_object('revision', prior.revision);
    END IF;
    IF p_expected_revision IS DISTINCT FROM revision THEN
        RAISE EXCEPTION 'circle policy revision conflict' USING ERRCODE = 'GRCFL';
    END IF;

    LOCK TABLE graph.circle, graph.circle_parent, graph.circle_member IN SHARE ROW EXCLUSIVE MODE;

    IF EXISTS (SELECT FROM jsonb_array_elements(policy->'circles') i(value) JOIN graph.circle c ON c.id = i.value->>'id'
               WHERE c.home IS DISTINCT FROM (i.value->>'home')::boolean) THEN
        RAISE EXCEPTION 'circle identity is immutable' USING ERRCODE = 'GRCFL';
    END IF;
    INSERT INTO graph.circle(id, home)
    SELECT value->>'id', (value->>'home')::boolean FROM jsonb_array_elements(policy->'circles')
    ON CONFLICT (id) DO NOTHING;
    GET DIAGNOSTICS rows = ROW_COUNT;
    changed := changed + rows;

    INSERT INTO graph.circle_parent(child, parent)
    SELECT value->>'child', value->>'parent' FROM jsonb_array_elements(policy->'parents')
    ON CONFLICT DO NOTHING;
    GET DIAGNOSTICS rows = ROW_COUNT;
    changed := changed + rows;

    IF NOT graph.scope_ready() THEN
        RAISE EXCEPTION 'invalid circle topology' USING ERRCODE = 'GRCIR';
    END IF;

    -- Validate roster revocations even when the target row is already absent.
    PERFORM graph.circle_policy_member_principal(i.value->>'circle', i.value->>'userId')
    FROM jsonb_array_elements(policy->'revokeMemberships') i(value)
    WHERE starts_with(i.value->>'userId', 'person-');

    IF EXISTS (SELECT FROM jsonb_array_elements(policy->'memberships') i(value)
               WHERE starts_with(graph.circle_policy_member_principal(i.value->>'circle', i.value->>'userId'), 'user:')
                 AND NOT EXISTS (SELECT FROM auth."user" u WHERE u.id = i.value->>'userId' FOR KEY SHARE)) THEN
        RAISE EXCEPTION 'membership requires an existing Hub identity' USING ERRCODE = '22023';
    END IF;
    INSERT INTO graph.circle_member AS m (circle, principal, can_write, agent_read, can_schema, is_owner)
    SELECT value->>'circle', graph.circle_policy_member_principal(value->>'circle', value->>'userId'), (value->>'canWrite')::boolean,
           (value->>'agentRead')::boolean, (value->>'canSchema')::boolean, (value->>'isOwner')::boolean
    FROM jsonb_array_elements(policy->'memberships')
    ON CONFLICT (principal, circle) DO UPDATE SET (can_write, agent_read, can_schema, is_owner) =
       (excluded.can_write, excluded.agent_read, excluded.can_schema, excluded.is_owner)
    WHERE (m.can_write, m.agent_read, m.can_schema, m.is_owner) IS DISTINCT FROM
       (excluded.can_write, excluded.agent_read, excluded.can_schema, excluded.is_owner);
    GET DIAGNOSTICS rows = ROW_COUNT;
    changed := changed + rows;

    DELETE FROM graph.circle_member m USING jsonb_array_elements(policy->'revokeMemberships') i(value)
       WHERE (m.circle, m.principal) = (i.value->>'circle', graph.circle_policy_member_principal(i.value->>'circle', i.value->>'userId'));
    GET DIAGNOSTICS rows = ROW_COUNT;
    changed := changed + rows;

    changed := changed + graph.apply_policy_classification(instance, 'node', policy->'classifyNodes');
    changed := changed + graph.apply_policy_classification(instance, 'edge', policy->'classifyEdges');
    IF changed > 0 THEN
        UPDATE graph.circle_policy_state s SET revision = s.revision + 1 WHERE s.singleton RETURNING s.revision INTO revision;
    END IF;
    INSERT INTO graph.circle_policy_request (user_id, request_key, expected_revision, revision, policy, actor_kind, actor_meta)
    VALUES (caller_id, p_request_key, p_expected_revision, revision, policy, actor_kind, meta);
    RETURN jsonb_build_object('revision', revision);
EXCEPTION WHEN foreign_key_violation OR check_violation OR unique_violation THEN
    RAISE EXCEPTION 'invalid circle policy' USING ERRCODE = 'GRCIR';
END
$$;
