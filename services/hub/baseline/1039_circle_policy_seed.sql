-- `hub migrate` applies the optional seed file circle-policy.json as the schema owner. A GitOps installation
-- then gets a valid circle policy and its policy admins before the service starts, without a manual MCP command.
-- The runtime roles cannot run the seed function.

ALTER TABLE graph.circle_policy_request DROP CONSTRAINT circle_policy_request_actor_kind_check;
ALTER TABLE graph.circle_policy_request ADD CONSTRAINT circle_policy_request_actor_kind_check
    CHECK (actor_kind IN ('human', 'agent', 'seed'));

-- p_seed: {"admins": [userId...], "policy": {circles, parents, memberships}, "classifyUnlabeled": {circleLabels, writerCircle}}.
-- admins is the exact set of policy admins among existing Hub identities. A "memberships" list is the exact set of
-- memberships: memberships missing from it are revoked. Circles and parents are only added. Identities that do not
-- exist yet are skipped and reported, so a fresh installation can start before its first sign-in.
-- classifyUnlabeled labels every node without labels, then every edge without labels by its endpoints and type.
-- A run that changes nothing adds no revision. Otherwise the changes form one revision, journaled with the user
-- `seed:circle-policy` and the actor kind `seed`.
CREATE FUNCTION graph.seed_circle_policy(p_seed jsonb) RETURNS jsonb
    LANGUAGE plpgsql SET search_path TO 'pg_catalog', 'pg_temp' AS $$
DECLARE
    id_pattern constant text := '^[A-Za-z0-9_-]{1,128}$';
    instance text := public.instance_account();
    source jsonb := coalesce(p_seed->'policy', '{}'::jsonb);
    classify jsonb := p_seed->'classifyUnlabeled';
    admins text[];
    known_admins text[];
    skipped_admins text[];
    skipped_members jsonb := '[]'::jsonb;
    policy jsonb;
    edges jsonb;
    expected integer;
    revision integer;
    changed integer := 0;
    rows integer;
BEGIN
    IF jsonb_typeof(p_seed) IS DISTINCT FROM 'object'
        OR p_seed - ARRAY['admins', 'policy', 'classifyUnlabeled'] <> '{}'::jsonb
        OR jsonb_typeof(p_seed->'admins') IS DISTINCT FROM 'array'
        OR EXISTS (SELECT FROM jsonb_array_elements(p_seed->'admins') a(value)
                   WHERE jsonb_typeof(a.value) <> 'string' OR a.value #>> '{}' !~ id_pattern) THEN
        RAISE EXCEPTION 'circle-policy.json: "admins" must be a list of Hub user IDs' USING ERRCODE = '22023';
    END IF;
    admins := ARRAY(SELECT DISTINCT jsonb_array_elements_text(p_seed->'admins'));
    IF cardinality(admins) = 0 THEN
        RAISE EXCEPTION 'circle-policy.json: "admins" must not be empty' USING ERRCODE = '22023';
    END IF;
    IF jsonb_typeof(source) <> 'object' OR source - ARRAY['circles', 'parents', 'memberships'] <> '{}'::jsonb THEN
        RAISE EXCEPTION 'circle-policy.json: "policy" takes only circles, parents and memberships' USING ERRCODE = '22023';
    END IF;
    IF classify IS NOT NULL AND (jsonb_typeof(classify) <> 'object'
        OR classify - ARRAY['circleLabels', 'writerCircle'] <> '{}'::jsonb
        OR NOT classify ? 'circleLabels' OR NOT classify ? 'writerCircle') THEN
        RAISE EXCEPTION 'circle-policy.json: "classifyUnlabeled" takes circleLabels and writerCircle' USING ERRCODE = '22023';
    END IF;

    PERFORM set_config('hub.actor', 'seed:circle-policy', true), set_config('hub.actor_kind', 'seed', true);
    SELECT s.revision INTO expected FROM graph.circle_policy_state s WHERE s.singleton FOR UPDATE;
    revision := expected;
    LOCK TABLE graph.circle_policy_admin, graph.circle, graph.circle_parent, graph.circle_member
        IN SHARE ROW EXCLUSIVE MODE;

    -- Admins: the exact set among existing identities.
    known_admins := ARRAY(SELECT u.id FROM auth."user" u WHERE u.id = ANY(admins) ORDER BY u.id FOR KEY SHARE);
    skipped_admins := ARRAY(SELECT a FROM unnest(admins) a WHERE a <> ALL(known_admins) ORDER BY a);
    IF cardinality(known_admins) = 0 AND EXISTS (SELECT FROM graph.circle_policy_admin) THEN
        RAISE EXCEPTION 'circle-policy.json: no listed admin has a Hub identity, refusing to remove every admin'
            USING ERRCODE = '22023';
    END IF;
    DELETE FROM graph.circle_policy_admin a WHERE a.user_id <> ALL(known_admins);
    GET DIAGNOSTICS rows = ROW_COUNT;
    changed := changed + rows;
    INSERT INTO graph.circle_policy_admin (user_id) SELECT unnest(known_admins) ON CONFLICT DO NOTHING;
    GET DIAGNOSTICS rows = ROW_COUNT;
    changed := changed + rows;

    -- Memberships of identities that do not exist yet wait for a later run. Roster entries (person-) stay.
    policy := graph.canonical_circle_policy(source);
    SELECT coalesce(jsonb_agg(m.value), '[]'::jsonb) INTO skipped_members
    FROM jsonb_array_elements(policy->'memberships') m(value)
    WHERE NOT starts_with(m.value->>'userId', 'person-')
      AND NOT EXISTS (SELECT FROM auth."user" u WHERE u.id = m.value->>'userId');
    policy := jsonb_set(policy, '{memberships}', (
        SELECT coalesce(jsonb_agg(m.value), '[]'::jsonb) FROM jsonb_array_elements(policy->'memberships') m(value)
        WHERE NOT skipped_members @> jsonb_build_array(m.value)));

    -- A memberships list is the exact set: memberships missing from it are revoked.
    IF source ? 'memberships' THEN
        policy := jsonb_set(policy, '{revokeMemberships}', coalesce((
            SELECT jsonb_agg(jsonb_build_object('circle', m.circle, 'userId',
                       CASE WHEN starts_with(m.principal, 'person:') THEN 'person-' || substr(m.principal, 8)
                            ELSE substr(m.principal, 6) END))
            FROM graph.circle_member m
            WHERE NOT EXISTS (SELECT FROM jsonb_array_elements(policy->'memberships') d(value)
                              WHERE d.value->>'circle' = m.circle
                                AND graph.circle_policy_member_principal(m.circle, d.value->>'userId') = m.principal)
        ), '[]'::jsonb));
    END IF;

    IF classify IS NOT NULL THEN
        -- Validate the classification even when no node waits for it.
        PERFORM graph.canonical_circle_policy(jsonb_build_object('classifyNodes', jsonb_build_array(
            jsonb_build_object('recordId', '1', 'circleLabels', classify->'circleLabels', 'writerCircle', classify->'writerCircle'))));
        policy := jsonb_set(policy, '{classifyNodes}', coalesce((
            SELECT jsonb_agg(jsonb_build_object('recordId', n.id::text, 'circleLabels', classify->'circleLabels',
                                                'writerCircle', classify->'writerCircle'))
            FROM graph.node n WHERE n.account = instance AND n.circle_labels IS NULL AND n.writer_circle IS NULL
        ), '[]'::jsonb));
    END IF;
    policy := graph.canonical_circle_policy(policy);

    changed := changed + graph.apply_circle_policy_entries(policy);

    -- Edges after their endpoints: the labels follow from the endpoints and the edge type.
    IF classify IS NOT NULL THEN
        SELECT coalesce(jsonb_agg(jsonb_build_object('recordId', e.id::text,
                   'circleLabels', graph.edge_audience(e.account, e.src, e.rel, e.dst, e.src_kind, e.dst_kind),
                   'writerCircle', classify->'writerCircle') ORDER BY e.id), '[]'::jsonb) INTO edges
        FROM graph.edge e WHERE e.account = instance AND e.circle_labels IS NULL AND e.writer_circle IS NULL
          AND graph.edge_audience(e.account, e.src, e.rel, e.dst, e.src_kind, e.dst_kind) IS NOT NULL;
        policy := jsonb_set(policy, '{classifyEdges}',
                            graph.canonical_circle_policy(jsonb_build_object('classifyEdges', edges))->'classifyEdges');
        changed := changed + graph.apply_policy_classification(instance, 'edge', policy->'classifyEdges');
    END IF;

    IF changed > 0 THEN
        UPDATE graph.circle_policy_state s SET revision = s.revision + 1 WHERE s.singleton RETURNING s.revision INTO revision;
        INSERT INTO graph.circle_policy_request (user_id, request_key, expected_revision, revision, policy, actor_kind, actor_meta)
        VALUES ('seed:circle-policy', 'revision-' || revision, expected, revision, policy, 'seed',
                jsonb_build_object('admins', to_jsonb(known_admins)));
    END IF;
    RETURN jsonb_build_object('revision', revision, 'changed', changed, 'skippedAdmins', to_jsonb(skipped_admins),
                              'skippedMemberships', skipped_members);
END
$$;
REVOKE ALL ON FUNCTION graph.seed_circle_policy(jsonb) FROM PUBLIC, hub, hub_web;
