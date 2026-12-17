-- Resolve an invitee's existing access with exactly the same active anchors and roster as a normal read.
CREATE FUNCTION graph.member_visible_circles(principal_id text, principal_kind text) RETURNS text[]
    LANGUAGE sql STABLE SECURITY DEFINER SET search_path TO 'pg_catalog', 'pg_temp' AS $$
    WITH RECURSIVE eligible AS (
        SELECT c.id, c.home, a.node_kind
        FROM graph.circle c LEFT JOIN graph.circle_node_anchor a ON a.circle = c.id
        LEFT JOIN graph.node n ON (n.account, n.id, n.kind) = (a.account, a.node_id, a.node_kind)
        WHERE a.circle IS NULL OR (a.account = public.instance_account() AND n.id IS NOT NULL AND n.retired_at IS NULL)
    ), active(id, node_kind) AS (
        SELECT e.id, e.node_kind FROM eligible e WHERE e.home AND graph.scope_ready()
        UNION
        SELECT e.id, e.node_kind FROM graph.circle_parent p
        JOIN active a ON a.id = p.parent JOIN eligible e ON e.id = p.child
    ), visible(id) AS (
        SELECT a.id FROM active a
        LEFT JOIN graph.circle_member m ON m.circle = a.id AND m.principal = ANY(
            CASE WHEN a.node_kind = 'virtual_team' THEN graph.circle_member_principals(principal_id)
                 ELSE ARRAY[principal_id] END
        )
        WHERE (principal_kind = 'human' OR
              (principal_kind = 'agent' AND m.agent_read))
          AND CASE WHEN a.node_kind = 'person' THEN graph.owns_personal_circle(a.id, principal_id)
                   ELSE m.principal IS NOT NULL END
        UNION
        SELECT p.parent FROM graph.circle_parent p JOIN visible v ON v.id = p.child
        JOIN active a ON a.id = p.parent
    )
    SELECT ARRAY(SELECT id FROM visible ORDER BY id)
$$;
REVOKE ALL ON FUNCTION graph.member_visible_circles(text,text) FROM PUBLIC, hub, hub_web;

CREATE OR REPLACE FUNCTION graph.member_visible_circles() RETURNS text[]
    LANGUAGE sql STABLE SECURITY DEFINER SET search_path TO 'pg_catalog', 'pg_temp' AS $$
    SELECT graph.member_visible_circles(current_setting('hub.actor', true), current_setting('hub.actor_kind', true))
$$;

-- A null target retains the operator path. Both paths share the lock, revision and retry journal.
CREATE FUNCTION graph.apply_circle_policy(p_expected_revision integer, p_request_key text, p_policy jsonb, target text) RETURNS jsonb
    LANGUAGE plpgsql SECURITY DEFINER SET search_path TO 'pg_catalog', 'pg_temp' AS $$
DECLARE
    actor text := current_setting('hub.actor', true);
    actor_kind text := current_setting('hub.actor_kind', true);
    meta jsonb := nullif(current_setting('hub.actor_meta', true), '')::jsonb;
    caller_id text;
    policy jsonb;
    prior graph.circle_policy_request;
    revision integer;
    changed integer := 0;
BEGIN
    IF actor IS NULL OR actor !~ '^user:[A-Za-z0-9_-]{1,128}$'
        OR actor_kind IS NULL OR actor_kind NOT IN ('human', 'agent')
        OR (actor_kind = 'agent' AND (jsonb_typeof(meta->'claim'->'why') IS DISTINCT FROM 'string'
                                    OR meta->'claim'->>'why' !~ '[^[:space:]]')) THEN
        RAISE EXCEPTION 'circle policy is not writable' USING ERRCODE = 'GRDEN';
    END IF;

    IF target IS NOT NULL THEN
        SELECT u.id INTO caller_id FROM auth."user" u
        WHERE u.id = substr(actor, 6) AND u."emailVerified" FOR SHARE;
    ELSE
        SELECT a.user_id INTO caller_id FROM graph.circle_policy_admin a JOIN auth."user" u ON u.id = a.user_id
        WHERE a.user_id = substr(actor, 6) FOR SHARE OF a, u;
    END IF;
    IF NOT FOUND THEN
        RAISE EXCEPTION 'circle policy is not writable' USING ERRCODE = 'GRDEN';
    END IF;

    IF current_setting('transaction_isolation') <> 'read committed'
        OR p_expected_revision IS NULL OR p_expected_revision < 0 OR p_request_key IS NULL
        OR p_request_key !~ '^[A-Za-z0-9][A-Za-z0-9._:-]{0,127}$' THEN
        RAISE EXCEPTION 'invalid circle policy request' USING ERRCODE = '22023';
    END IF;

    policy := graph.canonical_circle_policy(p_policy);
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

    IF target IS NOT NULL THEN
        LOCK TABLE graph.circle, graph.circle_parent, graph.circle_member IN SHARE ROW EXCLUSIVE MODE;
        IF jsonb_array_length(policy->'circles') > 0 THEN
            -- Only a fresh, unanchored sibling under the home. No joining existing teams by name.
            IF starts_with(target, 'node-') OR EXISTS (SELECT FROM graph.circle WHERE id = target)
                OR NOT EXISTS (SELECT FROM graph.circle c WHERE c.home AND c.id = ANY(graph.visible_circles())
                  AND policy = graph.canonical_circle_policy(jsonb_build_object(
                    'circles', jsonb_build_array(jsonb_build_object('id', target, 'home', false)),
                    'parents', jsonb_build_array(jsonb_build_object('child', target, 'parent', c.id)),
                    'memberships', jsonb_build_array(jsonb_build_object('circle', target, 'userId', caller_id,
                        'isOwner', true, 'canWrite', true, 'canSchema', true, 'agentRead', true, 'agentWrite', true)))))
            THEN
                RAISE EXCEPTION 'invalid circle creation' USING ERRCODE = 'GRDEN';
            END IF;
        ELSIF NOT EXISTS (
            SELECT FROM graph.circle_member m JOIN graph.circle c ON c.id = m.circle
            WHERE m.circle = target AND m.principal = actor AND m.is_owner AND NOT c.home
              AND m.circle = ANY(graph.visible_circles())
              AND (actor_kind = 'human' OR (m.can_write AND m.agent_read AND m.agent_write))
              AND NOT EXISTS (SELECT FROM graph.circle_node_anchor WHERE circle = target AND node_kind = 'person')
        ) OR policy->'parents' <> '[]' OR policy->'classifyNodes' <> '[]' OR policy->'classifyEdges' <> '[]'
          OR jsonb_array_length(policy->'memberships') + jsonb_array_length(policy->'revokeMemberships') <> 1
          OR EXISTS (SELECT FROM jsonb_array_elements((policy->'memberships') || (policy->'revokeMemberships')) i
                     WHERE i->>'circle' <> target OR starts_with(i->>'userId', 'person-')
                        OR ((i->>'isOwner')::boolean AND NOT (i->>'canWrite')::boolean)
                        OR ((i->>'agentWrite')::boolean AND NOT (i->>'agentRead')::boolean))
        THEN
            RAISE EXCEPTION 'circle ownership required' USING ERRCODE = 'GRDEN';
        END IF;
    END IF;
    -- A membership also exposes ancestors. Only an installation operator can expand that audience.
    IF target IS NOT NULL AND EXISTS (
        SELECT FROM jsonb_array_elements(policy->'memberships') i
        WHERE NOT graph.circle_ancestors(ARRAY(SELECT parent FROM graph.circle_parent WHERE child = target))
            <@ graph.member_visible_circles('user:' || (i->>'userId'),
                CASE WHEN (i->>'agentRead')::boolean THEN 'agent' ELSE 'human' END)
    ) THEN
        RAISE EXCEPTION 'parent access required' USING ERRCODE = 'GRDEN';
    END IF;
    changed := graph.apply_circle_policy_entries(policy);
    IF target IS NOT NULL THEN
        INSERT INTO graph.circle_ontology(circle,namespace)
        VALUES (target, 'c' || translate(left(md5(target),20),'0123456789','ghijklmnop'))
        ON CONFLICT (circle) DO NOTHING;
    END IF;
    IF target IS NOT NULL AND NOT EXISTS (
        SELECT FROM graph.circle_member WHERE circle = target AND is_owner AND can_write AND principal LIKE 'user:%'
    ) THEN
        RAISE EXCEPTION 'circle requires an owner' USING ERRCODE = 'GRDEN';
    END IF;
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

REVOKE ALL ON FUNCTION graph.apply_circle_policy(integer,text,jsonb,text) FROM PUBLIC, hub_web;
GRANT EXECUTE ON FUNCTION graph.apply_circle_policy(integer,text,jsonb,text) TO hub;

CREATE OR REPLACE FUNCTION graph.apply_circle_policy(p_expected_revision integer, p_request_key text, p_policy jsonb)
RETURNS jsonb LANGUAGE sql SECURITY DEFINER SET search_path TO 'pg_catalog', 'pg_temp' AS $$
    SELECT graph.apply_circle_policy($1,$2,$3,NULL)
$$;

CREATE FUNCTION graph.member_policy_revision() RETURNS integer
LANGUAGE sql STABLE SECURITY DEFINER SET search_path TO 'pg_catalog', 'pg_temp' AS $$
    SELECT revision FROM graph.circle_policy_state WHERE singleton AND cardinality(graph.visible_circles()) > 0
$$;
REVOKE ALL ON FUNCTION graph.member_policy_revision() FROM PUBLIC, hub_web;
GRANT EXECUTE ON FUNCTION graph.member_policy_revision() TO hub;

-- Allocate once, including existing teams. Never rename an installation's namespace.
INSERT INTO graph.circle_ontology(circle,namespace)
SELECT DISTINCT m.circle, 'c' || translate(left(md5(m.circle),20),'0123456789','ghijklmnop')
FROM graph.circle_member m JOIN graph.circle c ON c.id = m.circle
WHERE m.is_owner AND NOT c.home
  AND NOT EXISTS (SELECT FROM graph.circle_node_anchor a WHERE a.circle = c.id AND a.node_kind = 'person')
ON CONFLICT (circle) DO NOTHING;
