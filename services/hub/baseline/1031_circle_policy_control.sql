-- The installation owner initializes the control capability for an existing Better Auth identity.
CREATE TABLE graph.circle_policy_admin (
    user_id text PRIMARY KEY REFERENCES auth."user"(id) ON DELETE CASCADE
        CHECK (user_id ~ '^[A-Za-z0-9_-]{1,128}$')
);

CREATE TABLE graph.circle_policy_state (
    singleton boolean PRIMARY KEY DEFAULT true CHECK (singleton),
    revision integer NOT NULL DEFAULT 0 CHECK (revision >= 0)
);
INSERT INTO graph.circle_policy_state DEFAULT VALUES;

CREATE TABLE graph.circle_policy_request (
    user_id text NOT NULL,
    request_key text NOT NULL,
    expected_revision integer NOT NULL,
    revision integer NOT NULL,
    policy jsonb NOT NULL,
    actor_kind text NOT NULL CHECK (actor_kind IN ('human', 'agent')),
    actor_meta jsonb,
    applied_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    PRIMARY KEY (user_id, request_key)
);

-- A definer can present an exact authorization to the ordinary fact trigger for one update.
CREATE TABLE graph.circle_policy_classifying (
    tx xid8 NOT NULL,
    account text NOT NULL DEFAULT public.instance_account(),
    fact_kind text NOT NULL CHECK (fact_kind IN ('node', 'edge')),
    fact_id bigint NOT NULL,
    labels text[] NOT NULL,
    writer text NOT NULL,
    PRIMARY KEY (tx, fact_kind, fact_id)
);

REVOKE ALL ON graph.circle_policy_admin, graph.circle_policy_state, graph.circle_policy_request,
    graph.circle_policy_classifying FROM PUBLIC, hub, hub_web;

CREATE FUNCTION graph.circle_policy_revision() RETURNS integer
    LANGUAGE sql STABLE SECURITY DEFINER SET search_path TO 'pg_catalog', 'pg_temp' AS $$
    SELECT s.revision FROM graph.circle_policy_state s
    WHERE current_setting('hub.actor_kind', true) IN ('human', 'agent') AND EXISTS (
        SELECT FROM graph.circle_policy_admin a JOIN auth."user" u ON u.id = a.user_id
        WHERE 'user:' || u.id = current_setting('hub.actor', true)
    )
$$;

CREATE FUNCTION graph.circle_policy_bootstrap_available() RETURNS boolean
    LANGUAGE sql STABLE SECURITY DEFINER SET search_path TO 'pg_catalog', 'pg_temp' AS $$
    SELECT EXISTS (SELECT FROM graph.circle_policy_admin a JOIN auth."user" u ON u.id = a.user_id)
$$;

CREATE OR REPLACE FUNCTION graph.policy_classification_allowed(p_kind text, p_account text, p_id bigint, p_labels text[], p_writer text)
    RETURNS boolean LANGUAGE sql STABLE SET search_path TO 'pg_catalog', 'pg_temp' AS $$
    SELECT EXISTS (SELECT FROM graph.circle_policy_classifying c
        WHERE (c.tx, c.account, c.fact_kind, c.fact_id, c.labels, c.writer) =
            (pg_current_xact_id_if_assigned(), p_account, p_kind, p_id, p_labels, p_writer))
$$;

CREATE FUNCTION graph.canonical_circle_policy(p_policy jsonb) RETURNS jsonb
    LANGUAGE plpgsql IMMUTABLE SET search_path TO 'pg_catalog', 'pg_temp' AS $$
DECLARE
    fields constant jsonb := '{
      "circles":{"id":"string","home":"boolean"},
      "parents":{"child":"string","parent":"string"},
      "memberships":{"circle":"string","userId":"string","canWrite":"boolean","agentRead":"boolean","canSchema":"boolean","isOwner":"boolean"},
      "revokeMemberships":{"circle":"string","userId":"string"},
      "classifyNodes":{"recordId":"string","circleLabels":"array","writerCircle":"string"},
      "classifyEdges":{"recordId":"string","circleLabels":"array","writerCircle":"string"}
    }';
    name_pattern constant text := '^[a-z][a-z0-9_-]{0,62}$';
    section text;
    schema jsonb;
    entries jsonb;
    item jsonb;
    result jsonb := '{}'::jsonb;
BEGIN
    IF jsonb_typeof(p_policy) IS DISTINCT FROM 'object'
        OR p_policy - ARRAY(SELECT jsonb_object_keys(fields)) <> '{}'::jsonb THEN
        RAISE EXCEPTION 'invalid circle policy' USING ERRCODE = '22023';
    END IF;

    FOR section, schema IN SELECT key, value FROM jsonb_each(fields) LOOP
        entries := coalesce(p_policy->section, '[]'::jsonb);
        IF jsonb_typeof(entries) <> 'array' THEN
            RAISE EXCEPTION 'invalid circle policy section' USING ERRCODE = '22023';
        END IF;
        FOR item IN SELECT value FROM jsonb_array_elements(entries) LOOP
            IF jsonb_typeof(item) <> 'object' OR item - ARRAY(SELECT jsonb_object_keys(schema)) <> '{}'::jsonb
                OR EXISTS (SELECT FROM jsonb_each_text(schema) f(key, type)
                           WHERE jsonb_typeof(item->f.key) IS DISTINCT FROM f.type)
                OR EXISTS (SELECT FROM jsonb_each_text(item) f(key, value)
                           WHERE f.key IN ('id', 'child', 'parent', 'circle', 'writerCircle') AND f.value !~ name_pattern)
                OR ((item ? 'userId') AND item->>'userId' !~ '^[A-Za-z0-9_-]{1,128}$')
            THEN
                RAISE EXCEPTION 'invalid circle policy entry' USING ERRCODE = '22023';
            END IF;

            IF item ? 'recordId' THEN
                IF (item->>'recordId' !~ '^[1-9][0-9]{0,18}$'
                    AND item->>'recordId' !~ '^[0-9a-fA-F]{8}-([0-9a-fA-F]{4}-){3}[0-9a-fA-F]{12}$')
                    OR jsonb_array_length(item->'circleLabels') = 0
                    OR EXISTS (SELECT FROM jsonb_array_elements(item->'circleLabels') l(value)
                               WHERE jsonb_typeof(l.value) <> 'string' OR l.value #>> '{}' !~ name_pattern)
                THEN
                    RAISE EXCEPTION 'invalid fact classification' USING ERRCODE = '22023';
                END IF;
            END IF;
        END LOOP;
        IF section IN ('classifyNodes', 'classifyEdges') THEN
            SELECT coalesce(jsonb_agg(jsonb_set(
                jsonb_set(i.value, '{recordId}', to_jsonb(lower(i.value->>'recordId'))),
                '{circleLabels}', to_jsonb(graph.canonical_edge_labels(ARRAY(SELECT jsonb_array_elements_text(i.value->'circleLabels'))))
            )), '[]'::jsonb) INTO entries FROM jsonb_array_elements(entries) i(value);
        END IF;

        IF EXISTS (
            SELECT FROM jsonb_array_elements(entries) i(value)
            GROUP BY CASE section WHEN 'circles' THEN jsonb_build_array(i.value->'id')
                WHEN 'parents' THEN jsonb_build_array(i.value->'child', i.value->'parent')
                WHEN 'memberships' THEN jsonb_build_array(i.value->'circle', i.value->'userId')
                WHEN 'revokeMemberships' THEN jsonb_build_array(i.value->'circle', i.value->'userId')
                ELSE jsonb_build_array(i.value->'recordId') END
            HAVING count(*) > 1
        ) THEN
            RAISE EXCEPTION 'duplicate circle policy entry' USING ERRCODE = '22023';
        END IF;
        result := jsonb_set(result, ARRAY[section], coalesce((
            SELECT jsonb_agg(i.value ORDER BY i.value) FROM jsonb_array_elements(entries) i(value)
        ), '[]'::jsonb));
    END LOOP;

    IF EXISTS (SELECT FROM jsonb_array_elements(result->'memberships') a(value),
                           jsonb_array_elements(result->'revokeMemberships') b(value)
               WHERE (a.value->>'circle', a.value->>'userId') = (b.value->>'circle', b.value->>'userId')) THEN
        RAISE EXCEPTION 'conflicting circle membership changes' USING ERRCODE = '22023';
    END IF;
    RETURN result;
END
$$;

REVOKE ALL ON FUNCTION graph.circle_policy_revision(), graph.circle_policy_bootstrap_available(),
    graph.policy_classification_allowed(text, text, bigint, text[], text), graph.canonical_circle_policy(jsonb)
FROM PUBLIC, hub, hub_web;
GRANT EXECUTE ON FUNCTION graph.circle_policy_revision(), graph.circle_policy_bootstrap_available() TO hub;

CREATE FUNCTION graph.apply_policy_classification(p_account text, p_kind text, p_entries jsonb) RETURNS integer
    LANGUAGE plpgsql SET search_path TO 'pg_catalog', 'pg_temp' AS $$
DECLARE
    entry jsonb;
    requested_id text;
    v_fact_id bigint;
    labels text[];
    writer text;
    old_labels text[];
    old_writer text;
    v_tx xid8;
    changed integer := 0;
BEGIN
    FOR entry IN SELECT value FROM jsonb_array_elements(p_entries) LOOP
        requested_id := entry->>'recordId';
        labels := ARRAY(SELECT jsonb_array_elements_text(entry->'circleLabels'));
        writer := entry->>'writerCircle';

        IF strpos(requested_id, '-') > 0 THEN
            EXECUTE format('SELECT id, circle_labels, writer_circle FROM graph.%I WHERE account=$1 AND scope_id=$2 FOR UPDATE', p_kind)
                INTO v_fact_id, old_labels, old_writer USING p_account, requested_id::uuid;
        ELSE
            BEGIN
                EXECUTE format('SELECT id, circle_labels, writer_circle FROM graph.%I WHERE account=$1 AND id=$2 FOR UPDATE', p_kind)
                    INTO v_fact_id, old_labels, old_writer USING p_account, requested_id::bigint;
            EXCEPTION WHEN numeric_value_out_of_range THEN
                RAISE EXCEPTION 'fact is not available for classification' USING ERRCODE = 'GRCIR';
            END;
        END IF;

        IF v_fact_id IS NULL OR (old_labels IS NOT NULL AND graph.canonical_edge_labels(old_labels) IS DISTINCT FROM labels)
            OR (old_writer IS NOT NULL AND old_writer IS DISTINCT FROM writer) THEN
            RAISE EXCEPTION 'fact is not available for classification' USING ERRCODE = 'GRCIR';
        END IF;
        IF old_labels IS NOT NULL AND old_writer = writer THEN
            CONTINUE;
        END IF;

        labels := coalesce(old_labels, labels);
        v_tx := pg_current_xact_id();
        INSERT INTO graph.circle_policy_classifying VALUES (v_tx, p_account, p_kind, v_fact_id, labels, writer);
        BEGIN
            EXECUTE format('UPDATE graph.%I SET circle_labels=$1, writer_circle=$2 WHERE account=$3 AND id=$4', p_kind)
                USING labels, writer, p_account, v_fact_id;
        EXCEPTION WHEN SQLSTATE 'GRCIR' OR foreign_key_violation OR unique_violation THEN
            RAISE EXCEPTION 'fact is not available for classification' USING ERRCODE = 'GRCIR';
        END;
        DELETE FROM graph.circle_policy_classifying c WHERE (c.tx, c.fact_kind, c.fact_id) = (v_tx, p_kind, v_fact_id);
        changed := changed + 1;
    END LOOP;
    RETURN changed;
END
$$;
REVOKE ALL ON FUNCTION graph.apply_policy_classification(text, text, jsonb) FROM PUBLIC, hub, hub_web;

CREATE FUNCTION graph.apply_circle_policy(p_expected_revision integer, p_request_key text, p_policy jsonb) RETURNS jsonb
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

    IF EXISTS (SELECT FROM jsonb_array_elements(policy->'memberships') i(value)
               WHERE NOT EXISTS (SELECT FROM auth."user" u WHERE u.id = i.value->>'userId' FOR KEY SHARE)) THEN
        RAISE EXCEPTION 'membership requires an existing Hub identity' USING ERRCODE = '22023';
    END IF;
    INSERT INTO graph.circle_member AS m (circle, principal, can_write, agent_read, can_schema, is_owner)
    SELECT value->>'circle', 'user:' || (value->>'userId'), (value->>'canWrite')::boolean,
           (value->>'agentRead')::boolean, (value->>'canSchema')::boolean, (value->>'isOwner')::boolean
    FROM jsonb_array_elements(policy->'memberships')
    ON CONFLICT (principal, circle) DO UPDATE SET (can_write, agent_read, can_schema, is_owner) =
       (excluded.can_write, excluded.agent_read, excluded.can_schema, excluded.is_owner)
    WHERE (m.can_write, m.agent_read, m.can_schema, m.is_owner) IS DISTINCT FROM
       (excluded.can_write, excluded.agent_read, excluded.can_schema, excluded.is_owner);
    GET DIAGNOSTICS rows = ROW_COUNT;
    changed := changed + rows;

    DELETE FROM graph.circle_member m USING jsonb_array_elements(policy->'revokeMemberships') i(value)
       WHERE (m.circle, m.principal) = (i.value->>'circle', 'user:' || (i.value->>'userId'));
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

REVOKE ALL ON FUNCTION graph.apply_circle_policy(integer, text, jsonb) FROM PUBLIC, hub_web;
GRANT EXECUTE ON FUNCTION graph.apply_circle_policy(integer, text, jsonb) TO hub;

-- A reviewed historical edge can receive scope metadata without rewriting the edge.
CREATE OR REPLACE FUNCTION graph.edge_guard() RETURNS trigger
    LANGUAGE plpgsql SECURITY DEFINER
    SET search_path TO 'pg_catalog', 'pg_temp'
    AS $$
BEGIN
    IF (NEW.id, NEW.account, NEW.src, NEW.src_kind, NEW.rel, NEW.dst, NEW.dst_kind, NEW.evidence,
        NEW.created_at, NEW.created_by)
       IS DISTINCT FROM (OLD.id, OLD.account, OLD.src, OLD.src_kind, OLD.rel, OLD.dst, OLD.dst_kind, OLD.evidence,
        OLD.created_at, OLD.created_by) THEN
        RAISE EXCEPTION 'edge identity is immutable' USING ERRCODE = 'GRFRB';
    END IF;
    IF OLD.valid_to IS NOT NULL AND (
        NOT graph.policy_classification_allowed('edge', NEW.account, NEW.id, NEW.circle_labels, NEW.writer_circle)
        OR (to_jsonb(NEW) - ARRAY['circle_labels', 'writer_circle'])
           IS DISTINCT FROM (to_jsonb(OLD) - ARRAY['circle_labels', 'writer_circle'])
    ) THEN
        RAISE EXCEPTION 'edge % is closed', OLD.id USING ERRCODE = 'GRFRB';
    END IF;
    IF OLD.state = 'confirmed' AND NEW.state <> 'confirmed' THEN
        RAISE EXCEPTION 'edge % is confirmed: close it instead', OLD.id USING ERRCODE = 'GRFRB';
    END IF;
    IF NEW.state = OLD.state AND (NEW.confirmed_at, NEW.confirmed_by, NEW.confirmed_kind)
       IS DISTINCT FROM (OLD.confirmed_at, OLD.confirmed_by, OLD.confirmed_kind) THEN
        RAISE EXCEPTION 'confirmation fields change only with the state' USING ERRCODE = 'GRFRB';
    END IF;
    RETURN NEW;
END;
$$;
