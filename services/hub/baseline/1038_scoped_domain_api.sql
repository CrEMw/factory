-- The domain API (tickets, fields, estimates, WSJF, plans, documents, mailbox) under mandatory circle authorization.
-- Every runtime write still goes through role hub with row-level security. New grants are narrow:
--   * an agent writes only with a membership that has both can_write and agent_write;
--   * ticket, estimate, WSJF and journal writes require graph.writable on the ticket node;
--   * the plan service (actor hub-plan, kind service:plan) sees exactly what every reader of the home circle sees and
--     writes only derived plan tables;
--   * document sync runs through a definer function bound to the registered caller of the repository, and it links
--     and writes only facts of the home circle.

-- Agent writes are an explicit membership grant, like agent reads.
ALTER TABLE graph.circle_member ADD COLUMN agent_write boolean NOT NULL DEFAULT false;

-- agentWrite is optional in a membership entry. The canonical form keeps it only when it is true, so requests recorded
-- before this field existed stay equal to their retries.
ALTER FUNCTION graph.canonical_circle_policy(jsonb) RENAME TO canonical_circle_policy_base;

CREATE FUNCTION graph.canonical_circle_policy(p_policy jsonb) RETURNS jsonb
    LANGUAGE plpgsql IMMUTABLE SET search_path TO 'pg_catalog', 'pg_temp' AS $$
DECLARE
    granted jsonb := '[]'::jsonb;
    result jsonb;
BEGIN
    IF jsonb_typeof(p_policy) = 'object' AND jsonb_typeof(p_policy->'memberships') = 'array' THEN
        IF EXISTS (SELECT FROM jsonb_array_elements(p_policy->'memberships') i(value)
                   WHERE jsonb_typeof(i.value) = 'object' AND i.value ? 'agentWrite'
                     AND (jsonb_typeof(i.value->'agentWrite') <> 'boolean'
                          OR ((i.value->>'agentWrite')::boolean AND i.value->'canWrite' IS DISTINCT FROM 'true'::jsonb))) THEN
            RAISE EXCEPTION 'invalid circle policy entry' USING ERRCODE = '22023';
        END IF;
        SELECT coalesce(jsonb_agg(jsonb_build_array(i.value->'circle', i.value->'userId')), '[]'::jsonb) INTO granted
        FROM jsonb_array_elements(p_policy->'memberships') i(value)
        WHERE jsonb_typeof(i.value) = 'object' AND i.value->'agentWrite' = 'true'::jsonb;
        p_policy := jsonb_set(p_policy, '{memberships}', (
            SELECT coalesce(jsonb_agg(CASE WHEN jsonb_typeof(i.value) = 'object' THEN i.value - 'agentWrite' ELSE i.value END
                                      ORDER BY i.n), '[]'::jsonb)
            FROM jsonb_array_elements(p_policy->'memberships') WITH ORDINALITY i(value, n)));
    END IF;
    result := graph.canonical_circle_policy_base(p_policy);
    IF jsonb_array_length(granted) > 0 THEN
        result := jsonb_set(result, '{memberships}', (
            SELECT coalesce(jsonb_agg(m.value ORDER BY m.value), '[]'::jsonb) FROM (
                SELECT CASE WHEN EXISTS (SELECT FROM jsonb_array_elements(granted) g(value)
                                         WHERE g.value = jsonb_build_array(i.value->'circle', i.value->'userId'))
                            THEN i.value || '{"agentWrite": true}'::jsonb ELSE i.value END AS value
                FROM jsonb_array_elements(result->'memberships') i(value)) m));
    END IF;
    RETURN result;
END
$$;
REVOKE ALL ON FUNCTION graph.canonical_circle_policy(jsonb) FROM PUBLIC, hub, hub_web;

-- The changes of one canonical circle policy, shared by the operator command and the `hub migrate` seed. The caller
-- validates the actor, holds the revision lock and journals the request. Returns the number of changed rows.
CREATE FUNCTION graph.apply_circle_policy_entries(policy jsonb) RETURNS integer
    LANGUAGE plpgsql SET search_path TO 'pg_catalog', 'pg_temp' AS $$
DECLARE
    instance text := public.instance_account();
    changed integer := 0;
    rows integer;
BEGIN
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
    INSERT INTO graph.circle_member AS m (circle, principal, can_write, agent_read, agent_write, can_schema, is_owner)
    SELECT value->>'circle', graph.circle_policy_member_principal(value->>'circle', value->>'userId'), (value->>'canWrite')::boolean,
           (value->>'agentRead')::boolean, coalesce((value->>'agentWrite')::boolean, false),
           (value->>'canSchema')::boolean, (value->>'isOwner')::boolean
    FROM jsonb_array_elements(policy->'memberships')
    ON CONFLICT (principal, circle) DO UPDATE SET (can_write, agent_read, agent_write, can_schema, is_owner) =
       (excluded.can_write, excluded.agent_read, excluded.agent_write, excluded.can_schema, excluded.is_owner)
    WHERE (m.can_write, m.agent_read, m.agent_write, m.can_schema, m.is_owner) IS DISTINCT FROM
       (excluded.can_write, excluded.agent_read, excluded.agent_write, excluded.can_schema, excluded.is_owner);
    GET DIAGNOSTICS rows = ROW_COUNT;
    changed := changed + rows;

    DELETE FROM graph.circle_member m USING jsonb_array_elements(policy->'revokeMemberships') i(value)
       WHERE (m.circle, m.principal) = (i.value->>'circle', graph.circle_policy_member_principal(i.value->>'circle', i.value->>'userId'));
    GET DIAGNOSTICS rows = ROW_COUNT;
    changed := changed + rows;

    changed := changed + graph.apply_policy_classification(instance, 'node', policy->'classifyNodes');
    changed := changed + graph.apply_policy_classification(instance, 'edge', policy->'classifyEdges');
    RETURN changed;
END
$$;
REVOKE ALL ON FUNCTION graph.apply_circle_policy_entries(jsonb) FROM PUBLIC, hub, hub_web;

CREATE OR REPLACE FUNCTION graph.apply_circle_policy(p_expected_revision integer, p_request_key text, p_policy jsonb) RETURNS jsonb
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

    changed := graph.apply_circle_policy_entries(policy);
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

CREATE OR REPLACE FUNCTION graph.check_fact_scope() RETURNS trigger
    LANGUAGE plpgsql SECURITY DEFINER SET search_path TO 'pg_catalog', 'pg_temp' AS $$
DECLARE
    labels text[];
    writer text;
    src_labels text[];
    dst_labels text[];
    src_writer text;
    dst_writer text;
    global_edge boolean;
    root text := graph.scope_writer(NULL);
    native_definition boolean := false;
    fact boolean := TG_TABLE_NAME IN ('node', 'edge');
    app_write boolean := session_user = 'hub' OR current_setting('role', true) = 'hub';
    classify boolean := false;
BEGIN
    IF root IS NULL THEN
        IF NEW.circle_labels IS NOT NULL OR NEW.writer_circle IS NOT NULL OR (fact AND app_write) THEN
            RAISE EXCEPTION 'a home circle is required' USING ERRCODE = 'GRCIR';
        END IF;
        RETURN NEW;
    END IF;

    IF fact AND TG_OP = 'UPDATE' THEN
        IF (NEW.circle_labels, NEW.writer_circle, NEW.scope_id)
            IS DISTINCT FROM (OLD.circle_labels, OLD.writer_circle, OLD.scope_id)
        THEN
            IF app_write AND graph.policy_classification_allowed(
                TG_TABLE_NAME, NEW.account, NEW.id, NEW.circle_labels, NEW.writer_circle
            ) THEN
                app_write := false;
            END IF;
            IF app_write OR NEW.scope_id IS DISTINCT FROM OLD.scope_id OR OLD.writer_circle IS NOT NULL
                OR NEW.circle_labels IS NULL OR NEW.writer_circle IS NULL
                OR (OLD.circle_labels IS NOT NULL AND OLD.circle_labels IS DISTINCT FROM NEW.circle_labels)
            THEN
                RAISE EXCEPTION 'fact scope is immutable' USING ERRCODE = 'GRCIR';
            END IF;
            classify := true;
        END IF;
    END IF;

    IF TG_TABLE_NAME = 'node' THEN
        SELECT k.circle_labels, k.writer_circle INTO labels, writer
        FROM graph.node_kind k WHERE (k.account, k.kind) = (NEW.account, NEW.kind);
        IF TG_OP = 'INSERT' THEN
            NEW.circle_labels := coalesce(NEW.circle_labels, labels);
            NEW.writer_circle := coalesce(NEW.writer_circle, writer);
            -- Domain records written by the runtime (domain routes, document sync) have no labels of their own:
            -- they belong to the home circle. The schema owner classifies its own inserts (hub migrate seeds).
            IF NEW.circle_labels IS NULL AND (app_write OR public.document_sync_writer())
                AND NEW.kind IN ('ticket', 'project', 'person', 'component', 'document') THEN
                NEW.circle_labels := ARRAY[root];
                NEW.writer_circle := coalesce(NEW.writer_circle, root);
            END IF;
        END IF;
    ELSIF TG_TABLE_NAME = 'edge' THEN
        SELECT s.acyclic OR s.single, s.circle_labels, s.writer_circle INTO global_edge, labels, writer
        FROM graph.rel_shape s WHERE (s.account, s.rel, s.src_kind, s.dst_kind) =
            (NEW.account, NEW.rel, NEW.src_kind, NEW.dst_kind);
        -- Account-wide cycle and cardinality checks can reveal hidden facts. Only an actor who sees every circle,
        -- or the document sync of a registered repository, may write such a relation.
        IF app_write AND (global_edge OR NEW.rel IN ('assigned_to', 'part_of', 'duplicates', 'component_of'))
            AND NOT (graph.sees_every_circle() OR public.document_sync_writer()) THEN
            RAISE EXCEPTION 'fact is not writable' USING ERRCODE = 'GRDEN';
        END IF;
        SELECT n.circle_labels, n.writer_circle INTO src_labels, src_writer
        FROM graph.node n WHERE (n.account, n.id) = (NEW.account, NEW.src);
        SELECT n.circle_labels, n.writer_circle INTO dst_labels, dst_writer
        FROM graph.node n WHERE (n.account, n.id) = (NEW.account, NEW.dst);
        IF src_labels IS NULL OR dst_labels IS NULL THEN
            IF app_write OR NEW.circle_labels IS NOT NULL OR NEW.writer_circle IS NOT NULL THEN
                RAISE EXCEPTION 'both edge endpoints require classification' USING ERRCODE = 'GRCIR';
            END IF;
            RETURN NEW;
        END IF;
        IF TG_OP = 'INSERT' OR classify THEN
            labels := graph.edge_audience(NEW.account, NEW.src, NEW.rel, NEW.dst, NEW.src_kind, NEW.dst_kind);
            IF NEW.circle_labels IS NOT NULL AND (NOT NEW.circle_labels @> labels
                OR (app_write AND NOT NEW.circle_labels <@ labels)) THEN
                RAISE EXCEPTION 'edge scope must match its endpoints and type' USING ERRCODE = 'GRCIR';
            END IF;
            NEW.circle_labels := coalesce(NEW.circle_labels, labels);
            NEW.writer_circle := coalesce(NEW.writer_circle, writer,
                CASE WHEN src_writer = dst_writer THEN src_writer ELSE root END);
        END IF;
    ELSIF TG_TABLE_NAME = 'node_kind' THEN
        SELECT EXISTS (SELECT FROM graph.node_kind WHERE account = 'template' AND kind = NEW.kind)
        INTO native_definition;
    ELSIF TG_TABLE_NAME = 'rel_shape' THEN
        SELECT EXISTS (SELECT FROM graph.rel_shape WHERE account = 'template'
            AND (rel, src_kind, dst_kind) = (NEW.rel, NEW.src_kind, NEW.dst_kind)) INTO native_definition;
    ELSIF TG_TABLE_NAME = 'property_definition' THEN
        IF NEW.node_kind IS NOT NULL THEN
            SELECT k.circle_labels, k.writer_circle INTO labels, writer
            FROM graph.node_kind k WHERE (k.account, k.kind) = (NEW.account, NEW.node_kind);
        ELSE
            SELECT s.circle_labels, s.writer_circle INTO labels, writer
            FROM graph.rel_shape s WHERE (s.account, s.rel, s.src_kind, s.dst_kind) =
                (NEW.account, NEW.rel, NEW.src_kind, NEW.dst_kind);
        END IF;
        NEW.circle_labels := coalesce(NEW.circle_labels, labels);
        NEW.writer_circle := coalesce(NEW.writer_circle, writer);
        native_definition := NEW.descriptor ->> 'storage' = 'native';
    END IF;

    IF fact AND (NEW.circle_labels IS NULL OR NEW.writer_circle IS NULL) THEN
        IF app_write THEN
            RAISE EXCEPTION 'fact requires a classification and a writer circle' USING ERRCODE = 'GRCIR';
        END IF;
        IF NEW.circle_labels IS NULL AND NEW.writer_circle IS NOT NULL THEN
            RAISE EXCEPTION 'fact writer requires a classification' USING ERRCODE = 'GRCIR';
        END IF;
    END IF;

    IF cardinality(graph.scope_labels(NEW.circle_labels)) = 0
        OR EXISTS (
            SELECT FROM unnest(graph.scope_labels(NEW.circle_labels)) scope(id)
            WHERE scope.id IS NULL OR NOT EXISTS (SELECT FROM graph.circle c WHERE c.id = scope.id)
               OR NOT (root = ANY(graph.circle_ancestors(ARRAY[scope.id])))
        )
        OR NOT graph.label_covers(NEW.circle_labels, labels)
        OR NOT graph.label_covers(NEW.circle_labels, ARRAY[graph.scope_writer(NEW.writer_circle)])
        OR (native_definition AND (NOT graph.label_covers(NULL, NEW.circle_labels)
                                    OR graph.scope_writer(NEW.writer_circle) <> root))
    THEN
        RAISE EXCEPTION 'invalid fact scope' USING ERRCODE = 'GRCIR';
    END IF;

    IF fact AND app_write AND NOT graph.writable(NEW.circle_labels, NEW.writer_circle)
        AND NOT (public.document_sync_writer() AND NEW.circle_labels <@ ARRAY[root]
                 AND graph.scope_writer(NEW.writer_circle) = root) THEN
        RAISE EXCEPTION 'fact is not writable' USING ERRCODE = 'GRDEN';
    END IF;
    RETURN NEW;
END
$$;

CREATE OR REPLACE FUNCTION graph.writable(labels text[], writer text) RETURNS boolean
    LANGUAGE sql STABLE SECURITY DEFINER SET search_path TO 'pg_catalog', 'pg_temp' AS $$
    SELECT (coalesce(current_setting('hub.actor_kind', true), '') IN ('human', 'agent')
        AND graph.visible(labels)
        AND EXISTS (
            SELECT FROM graph.circle_member m
            LEFT JOIN graph.circle_node_anchor a ON a.circle = m.circle
            WHERE m.circle = graph.scope_writer(writer) AND m.can_write
              AND (current_setting('hub.actor_kind', true) = 'human' OR m.agent_write)
              AND m.principal = current_setting('hub.actor', true)
              AND (a.circle IS NULL OR m.circle = ANY(graph.visible_circles()))
        ))
        OR coalesce(writer = graph.jira_sprint_write_circle()
            AND writer = ANY(graph.scope_labels(labels)), false)
        OR EXISTS (
            SELECT FROM graph.virtual_team_registration r
            WHERE r.tx = pg_current_xact_id_if_assigned() AND r.account = public.instance_account()
              AND r.principal = current_setting('hub.actor', true)
              AND r.circle = writer AND labels = ARRAY[r.circle]
        )
$$;

-- No hidden circle can be revealed to an actor who sees every active circle.
CREATE FUNCTION graph.sees_every_circle() RETURNS boolean
    LANGUAGE sql STABLE SECURITY DEFINER SET search_path TO 'pg_catalog', 'pg_temp' AS $$
    SELECT graph.scope_ready() AND NOT EXISTS (
        SELECT FROM graph.circle c
        LEFT JOIN graph.circle_node_anchor a ON a.circle = c.id
        LEFT JOIN graph.node n ON (n.account, n.id, n.kind) = (a.account, a.node_id, a.node_kind)
        WHERE (a.circle IS NULL OR n.retired_at IS NULL)
          AND NOT c.id = ANY(graph.visible_circles())
    )
$$;
REVOKE ALL ON FUNCTION graph.sees_every_circle() FROM PUBLIC, hub_web;
GRANT EXECUTE ON FUNCTION graph.sees_every_circle() TO hub;

-- A direct member of the home circle: a human, or an agent with an agent_read grant there.
CREATE FUNCTION graph.home_member() RETURNS boolean
    LANGUAGE sql STABLE SECURITY DEFINER SET search_path TO 'pg_catalog', 'pg_temp' AS $$
    SELECT graph.scope_ready() AND EXISTS (
        SELECT FROM graph.circle_member m JOIN graph.circle c ON c.id = m.circle AND c.home
        WHERE m.principal = current_setting('hub.actor', true)
          AND (current_setting('hub.actor_kind', true) = 'human'
               OR (current_setting('hub.actor_kind', true) = 'agent' AND m.agent_read))
    )
$$;
REVOKE ALL ON FUNCTION graph.home_member() FROM PUBLIC, hub_web;
GRANT EXECUTE ON FUNCTION graph.home_member() TO hub;

-- The background plan service. Callers cannot claim this identity: their actor id is their own caller name.
CREATE FUNCTION graph.planner() RETURNS boolean
    LANGUAGE sql STABLE SET search_path TO 'pg_catalog', 'pg_temp' AS $$
    SELECT current_setting('hub.actor_kind', true) IS NOT DISTINCT FROM 'service:plan'
       AND current_setting('hub.actor', true) IS NOT DISTINCT FROM 'hub-plan'
$$;
REVOKE ALL ON FUNCTION graph.planner() FROM PUBLIC, hub_web;
GRANT EXECUTE ON FUNCTION graph.planner() TO hub;

-- The plan service reads with the view of a reader who sees only the home circle. Every fact in a derived plan is then
-- visible to every reader of the home circle, and the existing read policies apply to the plan service unchanged.
ALTER FUNCTION graph.visible_circles() RENAME TO member_visible_circles;
CREATE FUNCTION graph.visible_circles() RETURNS text[]
    LANGUAGE sql STABLE SECURITY DEFINER SET search_path TO 'pg_catalog', 'pg_temp' AS $$
    SELECT CASE WHEN NOT graph.planner() THEN graph.member_visible_circles()
                WHEN graph.scope_ready() THEN graph.scope_labels(NULL)
                ELSE ARRAY[]::text[] END
$$;
REVOKE ALL ON FUNCTION graph.visible_circles() FROM PUBLIC, hub_web;
GRANT EXECUTE ON FUNCTION graph.visible_circles() TO hub;

-- Document sync: the definer function records the verified caller for its own transaction only.
CREATE TABLE public.document_sync_grant (
    tx xid8 PRIMARY KEY,
    actor text NOT NULL,
    repo text NOT NULL
);
REVOKE ALL ON public.document_sync_grant FROM PUBLIC, hub, hub_web;

CREATE FUNCTION public.document_sync_writer() RETURNS boolean
    LANGUAGE sql STABLE SECURITY DEFINER SET search_path TO 'pg_catalog', 'pg_temp' AS $$
    SELECT EXISTS (SELECT FROM public.document_sync_grant g
                   WHERE g.tx = pg_current_xact_id_if_assigned() AND g.actor = current_setting('hub.actor', true))
$$;
REVOKE ALL ON FUNCTION public.document_sync_writer() FROM PUBLIC, hub_web;
GRANT EXECUTE ON FUNCTION public.document_sync_writer() TO hub;

CREATE FUNCTION public.sync_caller_documents(snapshot jsonb) RETURNS jsonb
    LANGUAGE plpgsql SECURITY DEFINER SET search_path TO 'pg_catalog', 'pg_temp' AS $$
DECLARE
    v_repo text := CASE WHEN jsonb_typeof(snapshot->'repo') = 'string' THEN snapshot->>'repo' END;
    v_caller text;
    v_tx xid8;
    v_result jsonb;
BEGIN
    SELECT r.caller INTO v_caller FROM public.document_repository r WHERE r.repo = v_repo;
    IF v_caller IS NULL THEN
        RAISE EXCEPTION 'unsupported document repository: %', v_repo USING ERRCODE = 'DSREP';
    END IF;
    IF v_caller NOT LIKE 'docs-%'
        OR current_setting('hub.actor', true) IS DISTINCT FROM v_caller
        OR current_setting('hub.actor_kind', true) IS DISTINCT FROM 'service:' || v_caller THEN
        RAISE EXCEPTION 'caller does not own %', v_repo USING ERRCODE = 'DSCAL';
    END IF;
    v_tx := pg_current_xact_id();
    INSERT INTO public.document_sync_grant (tx, actor, repo) VALUES (v_tx, v_caller, v_repo);
    v_result := public.sync_repository_documents(snapshot);
    DELETE FROM public.document_sync_grant WHERE tx = v_tx;
    RETURN v_result;
END
$$;
REVOKE ALL ON FUNCTION public.sync_caller_documents(jsonb) FROM PUBLIC, hub_web;
GRANT EXECUTE ON FUNCTION public.sync_caller_documents(jsonb) TO hub;

-- The definer sync reads every ticket. It links only tickets of the home circle and reports other codes as unknown, so
-- a docs caller can neither probe nor link a ticket of a narrower circle.
CREATE FUNCTION public.doc_ticket_linkable(p_seq bigint) RETURNS boolean
    LANGUAGE sql STABLE SET search_path TO 'pg_catalog', 'pg_temp' AS $$
    SELECT NOT public.document_sync_writer() OR EXISTS (
        SELECT FROM graph.ticket t JOIN graph.node n ON (n.account, n.id) = (t.account, t.node_id)
        WHERE (t.account, t.ticket_seq) = (public.instance_account(), p_seq)
          AND n.circle_labels IS NOT NULL AND n.circle_labels <@ graph.scope_labels(NULL)
    )
$$;
REVOKE ALL ON FUNCTION public.doc_ticket_linkable(bigint) FROM PUBLIC, hub_web;
GRANT EXECUTE ON FUNCTION public.doc_ticket_linkable(bigint) TO hub;

CREATE OR REPLACE FUNCTION public.doc_extract(p_repo text, p_path text, p_body text, p_known text[], p_labels jsonb) RETURNS jsonb
    LANGUAGE plpgsql STABLE
    SET search_path TO 'pg_catalog', 'pg_temp'
    AS $_$
DECLARE
    v_text text := public.doc_strip_code(p_body);
    v_repos text[] := ARRAY(SELECT repo FROM public.document_repository ORDER BY repo);
    v_tickets jsonb;
    v_refs jsonb;
    v_problems jsonb;
    v_dangling jsonb;
BEGIN
    WITH tok AS (
        SELECT t.rel, t.token, lower(btrim(t.token)) AS low
        FROM public.doc_ticket_tokens(v_text, p_labels) AS t
    ), res AS (
        SELECT tok.rel, tok.token,
               CASE WHEN tok.low ~ '^[0-9abcdefghjkmnpqrstvwxyz]{1,4}$'
                        THEN (SELECT seq FROM public.tickets WHERE code = tok.low AND public.doc_ticket_linkable(seq))
                    ELSE (SELECT seq FROM public.tickets WHERE legacy_id = btrim(tok.token)
                                AND public.doc_ticket_linkable(seq)) END AS seq
        FROM tok
        WHERE tok.low ~ '^[0-9abcdefghjkmnpqrstvwxyz]{1,4}$' OR btrim(tok.token) ~ '^[0-9a-f]{16}$'
    ), uniq AS (
        SELECT DISTINCT rel, seq FROM res WHERE seq IS NOT NULL
    )
    SELECT coalesce((SELECT jsonb_agg(jsonb_build_object('seq', seq, 'rel', rel) ORDER BY rel, seq) FROM uniq), '[]'),
           coalesce((SELECT jsonb_agg(p ORDER BY p->>'kind', p->>'detail') FROM (
               SELECT DISTINCT jsonb_build_object('kind', 'unknown_code', 'detail', left(token, 100)) AS p
               FROM res WHERE seq IS NULL
               UNION ALL
               SELECT jsonb_build_object('kind', 'too_many_codes', 'detail', rel || ': ' || count(*))
               FROM uniq GROUP BY rel HAVING count(*) > 20
           ) x), '[]')
    INTO v_tickets, v_problems;

    -- A path without a repo that is not in the own repo but is live in exactly one other registry repo leads there:
    -- specs often link to documents of a neighbouring repo by a bare path.
    WITH raw AS (
        SELECT r.target_repo, r.target_path,
               r.target_repo = p_repo AND NOT (r.target_path = ANY (coalesce(p_known, ARRAY(
                   SELECT path FROM public.documents WHERE repo = p_repo AND retired_at IS NULL)))) AS missing
        FROM public.doc_path_refs(v_text, p_repo, p_path, v_repos) AS r
    ), fixed AS (
        SELECT CASE WHEN raw.missing AND o.n = 1 THEN o.repo ELSE raw.target_repo END AS target_repo,
               raw.target_path, raw.missing AND coalesce(o.n, 0) <> 1 AS dangling
        FROM raw
        LEFT JOIN LATERAL (
            SELECT count(*) AS n, min(d.repo) AS repo FROM public.documents d
            WHERE raw.missing AND d.path = raw.target_path AND d.repo <> p_repo AND d.retired_at IS NULL
        ) o ON true
    )
    SELECT coalesce(jsonb_agg(DISTINCT jsonb_build_object('repo', target_repo, 'path', target_path)), '[]'),
           coalesce(jsonb_agg(jsonb_build_object('kind', 'dangling_link', 'detail', left(target_path, 100))
                              ORDER BY target_path) FILTER (WHERE dangling AND p_known IS NOT NULL), '[]')
    INTO v_refs, v_dangling
    FROM fixed;
    RETURN jsonb_build_object('tickets', v_tickets, 'refs', v_refs, 'problems', v_problems || v_dangling);
END;
$_$;

-- Tickets: the actor writes a ticket whose node it may write, and creates tickets where the ticket kind lands.
CREATE FUNCTION graph.ticket_writable(p_ticket bigint) RETURNS boolean
    LANGUAGE sql STABLE SET search_path TO 'pg_catalog', 'pg_temp' AS $$
    SELECT EXISTS (
        SELECT FROM graph.ticket t JOIN graph.node n ON (n.account, n.id) = (t.account, t.node_id)
        WHERE (t.account, t.ticket_seq) = (public.instance_account(), p_ticket)
          AND n.writer_circle IS NOT NULL AND graph.writable(n.circle_labels, n.writer_circle)
    )
$$;
REVOKE ALL ON FUNCTION graph.ticket_writable(bigint) FROM PUBLIC, hub_web;
GRANT EXECUTE ON FUNCTION graph.ticket_writable(bigint) TO hub;

CREATE FUNCTION graph.ticket_creatable() RETURNS boolean
    LANGUAGE sql STABLE SET search_path TO 'pg_catalog', 'pg_temp' AS $$
    SELECT EXISTS (
        SELECT FROM graph.node_kind k WHERE (k.account, k.kind) = (public.instance_account(), 'ticket')
          AND graph.writable(coalesce(k.circle_labels, graph.scope_labels(NULL)),
                             coalesce(k.writer_circle, graph.scope_writer(NULL)))
    )
$$;
REVOKE ALL ON FUNCTION graph.ticket_creatable() FROM PUBLIC, hub_web;
GRANT EXECUTE ON FUNCTION graph.ticket_creatable() TO hub;

CREATE POLICY ticket_create ON public.tickets FOR INSERT TO hub WITH CHECK (graph.ticket_creatable());
CREATE POLICY ticket_update ON public.tickets FOR UPDATE TO hub
USING (graph.ticket_writable(seq)) WITH CHECK (graph.ticket_writable(seq));

CREATE POLICY ticket_projection_create ON graph.ticket FOR INSERT TO hub
WITH CHECK (EXISTS (SELECT FROM graph.node n
    WHERE (n.account, n.id, n.kind, n.key) = (ticket.account, ticket.node_id, 'ticket', ticket.ticket_seq::text)
      AND n.writer_circle IS NOT NULL AND graph.writable(n.circle_labels, n.writer_circle)));

-- The creation journal row comes after the ticket projection, so that its policy finds the ticket node.
ALTER TRIGGER ticket_created ON public.tickets RENAME TO ticket_node_created;

CREATE POLICY ticket_estimate_write ON plan.ticket_estimate FOR INSERT TO hub
WITH CHECK (account = public.instance_account() AND graph.ticket_writable(ticket_seq));
CREATE POLICY ticket_estimate_close ON plan.ticket_estimate FOR UPDATE TO hub
USING (account = public.instance_account() AND graph.ticket_writable(ticket_seq))
WITH CHECK (account = public.instance_account() AND graph.ticket_writable(ticket_seq));
CREATE POLICY ticket_wsjf_write ON plan.ticket_wsjf FOR INSERT TO hub
WITH CHECK (account = public.instance_account() AND graph.ticket_writable(ticket_seq));
CREATE POLICY ticket_wsjf_close ON plan.ticket_wsjf FOR UPDATE TO hub
USING (account = public.instance_account() AND graph.ticket_writable(ticket_seq))
WITH CHECK (account = public.instance_account() AND graph.ticket_writable(ticket_seq));

-- Plans follow their root ticket: whoever sees the root reads its scope, plan, baseline, fever points and queue entry.
-- The plan service alone writes derived plans, from the home view only. A baseline is approved only from a view that
-- adds nothing beyond the root ticket's labels, so every reader of the root sees every fact behind it.
CREATE FUNCTION graph.home_visible() RETURNS boolean
    LANGUAGE sql STABLE SET search_path TO 'pg_catalog', 'pg_temp' AS $$
    SELECT coalesce(graph.scope_writer(NULL) = ANY(graph.visible_circles()), false)
$$;
REVOKE ALL ON FUNCTION graph.home_visible() FROM PUBLIC, hub_web;
GRANT EXECUTE ON FUNCTION graph.home_visible() TO hub;

CREATE POLICY plan_read ON plan.scope FOR SELECT TO hub
USING (account = public.instance_account() AND graph.ticket_visible(root_seq));
CREATE POLICY plan_read ON plan.current FOR SELECT TO hub
USING (account = public.instance_account() AND graph.ticket_visible(root_seq));
CREATE POLICY plan_read ON plan.baseline FOR SELECT TO hub
USING (account = public.instance_account() AND graph.ticket_visible(root_seq));
CREATE POLICY plan_read ON plan.fever_point FOR SELECT TO hub
USING (account = public.instance_account() AND graph.ticket_visible(root_seq));
CREATE POLICY plan_read ON plan.dirty FOR SELECT TO hub
USING (account = public.instance_account() AND graph.ticket_visible(root_seq));

CREATE POLICY scope_write ON plan.scope FOR INSERT TO hub
WITH CHECK (account = public.instance_account() AND graph.home_visible() AND graph.ticket_writable(root_seq));
CREATE POLICY scope_close ON plan.scope FOR UPDATE TO hub
USING (account = public.instance_account() AND graph.home_visible() AND graph.ticket_writable(root_seq))
WITH CHECK (account = public.instance_account() AND graph.home_visible() AND graph.ticket_writable(root_seq));
-- Every planning relation the invoker sees around the scope stays within the root ticket's labels.
CREATE FUNCTION plan.scope_within_root(p_root bigint) RETURNS boolean
    LANGUAGE sql STABLE SET search_path TO 'pg_catalog', 'pg_temp' AS $$
    WITH RECURSIVE root AS (
        SELECT n.id, n.circle_labels FROM graph.ticket t JOIN graph.node n ON (n.account, n.id) = (t.account, t.node_id)
        WHERE (t.account, t.ticket_seq) = (public.instance_account(), p_root)
    ), down(id) AS (
        SELECT id FROM root
        UNION
        SELECT e.src FROM down JOIN graph.edge e ON e.dst = down.id AND e.rel = 'part_of'
            AND e.state = 'confirmed' AND e.valid_to IS NULL
    )
    SELECT EXISTS (SELECT FROM root) AND NOT EXISTS (
        SELECT FROM graph.edge e CROSS JOIN root
        WHERE e.account = public.instance_account() AND e.valid_to IS NULL
          AND e.rel IN ('part_of', 'duplicates', 'assigned_to', 'blocks', 'requires_resource')
          AND (e.src IN (SELECT id FROM down) OR e.dst IN (SELECT id FROM down))
          AND NOT graph.label_covers(root.circle_labels, e.circle_labels)
    )
$$;
REVOKE ALL ON FUNCTION plan.scope_within_root(bigint) FROM PUBLIC, hub_web;
GRANT EXECUTE ON FUNCTION plan.scope_within_root(bigint) TO hub;

CREATE POLICY baseline_write ON plan.baseline FOR INSERT TO hub
WITH CHECK (account = public.instance_account() AND graph.home_visible() AND graph.ticket_writable(root_seq)
            AND plan.scope_within_root(root_seq));

CREATE POLICY planner_write ON plan.current FOR ALL TO hub
USING (account = public.instance_account() AND graph.planner())
WITH CHECK (account = public.instance_account() AND graph.planner());
CREATE POLICY planner_write ON plan.fever_point FOR ALL TO hub
USING (account = public.instance_account() AND graph.planner())
WITH CHECK (account = public.instance_account() AND graph.planner());

-- The plan service reads graph facts through the ordinary policies with its home view (graph.visible_circles).
-- Project schedules have no labels: projects belong to the home circle.
CREATE POLICY planner_read ON plan.project_schedule FOR SELECT TO hub USING (graph.planner());

-- People, components and login bindings: projection rows follow the node the actor may write. A login is bound and
-- retired only by its own user, for a person the user sees.
CREATE POLICY person_create ON graph.person FOR INSERT TO hub
WITH CHECK (EXISTS (SELECT FROM graph.node n
    WHERE (n.account, n.id, n.kind, n.key) = (person.account, person.node_id, 'person', person.handle)
      AND n.writer_circle IS NOT NULL AND graph.writable(n.circle_labels, n.writer_circle)));
CREATE POLICY component_create ON graph.component FOR INSERT TO hub
WITH CHECK (EXISTS (SELECT FROM graph.node n
    WHERE (n.account, n.id, n.kind, n.key) = (component.account, component.node_id, 'component', component.slug)
      AND n.writer_circle IS NOT NULL AND graph.writable(n.circle_labels, n.writer_circle)));
CREATE POLICY person_login_bind ON graph.person_login FOR INSERT TO hub
WITH CHECK ('user:' || user_id = current_setting('hub.actor', true)
    AND current_setting('hub.actor_kind', true) = 'human'
    AND EXISTS (SELECT FROM graph.person p WHERE (p.account, p.handle) = (person_login.account, person_login.handle)));
CREATE POLICY person_login_retire ON graph.person_login FOR UPDATE TO hub
USING ('user:' || user_id = current_setting('hub.actor', true) AND current_setting('hub.actor_kind', true) = 'human')
WITH CHECK ('user:' || user_id = current_setting('hub.actor', true));

-- The repository registry and its sync state describe documents of the home circle.
CREATE POLICY document_repository_read ON public.document_repository FOR SELECT TO hub USING (graph.home_visible());
CREATE POLICY repository_sync_state_read ON public.repository_document_sync_state FOR SELECT TO hub
USING (graph.home_visible());

-- The dirty queue is internal bookkeeping: writers mark scopes without reading the queue.
ALTER FUNCTION plan.flush(text, bigint, bigint) SECURITY DEFINER;

-- Mailbox owner checks read other logins' bindings, which row security hides from the actor.
ALTER FUNCTION mailbox.review_key(text, text) SECURITY DEFINER;

CREATE FUNCTION mailbox.login_owner(p_handle text) RETURNS TABLE (own text, taken boolean)
    LANGUAGE sql STABLE SECURITY DEFINER SET search_path TO 'pg_catalog', 'pg_temp' AS $$
    SELECT (SELECT l.handle FROM graph.person_login l
            WHERE l.account = public.instance_account() AND 'user:' || l.user_id = current_setting('hub.actor', true)
              AND l.retired_at IS NULL),
           EXISTS (SELECT FROM graph.person_login l
                   WHERE l.account = public.instance_account() AND l.handle = p_handle
                     AND 'user:' || l.user_id <> current_setting('hub.actor', true) AND l.retired_at IS NULL)
    WHERE graph.home_member()
$$;
REVOKE ALL ON FUNCTION mailbox.login_owner(text) FROM PUBLIC, hub_web;
GRANT EXECUTE ON FUNCTION mailbox.login_owner(text) TO hub;

CREATE FUNCTION mailbox.handle_bound(p_handle text) RETURNS boolean
    LANGUAGE sql STABLE SECURITY DEFINER SET search_path TO 'pg_catalog', 'pg_temp' AS $$
    SELECT graph.home_member() AND EXISTS (
        SELECT FROM graph.person_login l
        WHERE l.account = public.instance_account() AND l.handle = p_handle AND l.retired_at IS NULL)
$$;
REVOKE ALL ON FUNCTION mailbox.handle_bound(text) FROM PUBLIC, hub_web;
GRANT EXECUTE ON FUNCTION mailbox.handle_bound(text) TO hub;
