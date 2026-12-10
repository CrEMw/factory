CREATE TABLE graph.virtual_team_registration (
    tx xid8 PRIMARY KEY,
    account text NOT NULL DEFAULT public.instance_account(),
    principal text NOT NULL,
    circle text NOT NULL REFERENCES graph.circle(id),
    node_key text NOT NULL
);
REVOKE ALL ON graph.virtual_team_registration FROM PUBLIC, hub, hub_web;

CREATE OR REPLACE FUNCTION graph.writable(labels text[], writer text) RETURNS boolean
    LANGUAGE sql STABLE SECURITY DEFINER SET search_path TO 'pg_catalog', 'pg_temp' AS $$
    SELECT (current_setting('hub.actor_kind', true) IS NOT DISTINCT FROM 'human'
        AND graph.visible(labels)
        AND EXISTS (
            SELECT FROM graph.circle_member m
            LEFT JOIN graph.circle_node_anchor a ON a.circle = m.circle
            WHERE m.circle = graph.scope_writer(writer) AND m.can_write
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

CREATE FUNCTION graph.check_virtual_team_registration() RETURNS trigger
    LANGUAGE plpgsql SECURITY DEFINER SET search_path TO 'pg_catalog', 'pg_temp' AS $$
BEGIN
    IF (session_user = 'hub' OR current_setting('role', true) = 'hub') AND NOT EXISTS (
        SELECT FROM graph.virtual_team_registration r
        WHERE (r.tx, r.account, r.principal, r.circle, r.node_key) = (
            pg_current_xact_id_if_assigned(), NEW.account, current_setting('hub.actor', true), NEW.writer_circle, NEW.key
        ) AND NEW.circle_labels = ARRAY[r.circle]
    ) THEN
        RAISE EXCEPTION 'virtual team registration is not authorized' USING ERRCODE = 'GRDEN';
    END IF;
    RETURN NEW;
END
$$;

CREATE TRIGGER check_virtual_team_registration BEFORE INSERT ON graph.node
    FOR EACH ROW WHEN (NEW.kind = 'virtual_team') EXECUTE FUNCTION graph.check_virtual_team_registration();
REVOKE ALL ON FUNCTION graph.check_virtual_team_registration() FROM PUBLIC, hub, hub_web;

CREATE FUNCTION graph.register_virtual_team(p_key text, p_name text, p_circle text)
    RETURNS TABLE (created boolean, id text, name text, label text, properties jsonb)
    LANGUAGE plpgsql SECURITY DEFINER SET search_path TO 'pg_catalog', 'pg_temp' AS $$
DECLARE
    actor text := current_setting('hub.actor', true);
    actor_kind text := current_setting('hub.actor_kind', true);
    meta jsonb := nullif(current_setting('hub.actor_meta', true), '')::jsonb;
    instance text := public.instance_account();
    team_key text := 'record:' || p_circle || ':' || lower(p_key COLLATE "C");
    team_name text := btrim(p_name);
    team_id uuid;
    request_tx xid8;
BEGIN
    IF actor IS NULL OR actor !~ '^user:[A-Za-z0-9_-]{1,128}$'
        OR actor_kind IS NULL OR actor_kind NOT IN ('human', 'agent')
        OR (actor_kind = 'agent' AND (jsonb_typeof(meta->'claim'->'why') IS DISTINCT FROM 'string'
                                    OR meta->'claim'->>'why' !~ '[^[:space:]]')) THEN
        RAISE EXCEPTION 'virtual team registration is not authorized' USING ERRCODE = 'GRDEN';
    END IF;
    PERFORM FROM graph.circle_policy_admin a JOIN auth."user" u ON u.id = a.user_id
    WHERE a.user_id = substr(actor, 6) AND u."emailVerified" FOR SHARE OF a, u;
    IF NOT FOUND THEN
        RAISE EXCEPTION 'virtual team registration is not authorized' USING ERRCODE = 'GRDEN';
    END IF;
    IF p_key IS NULL OR p_key !~ '^[A-Za-z0-9._:+-]{1,128}$' OR p_key IN ('.', '..')
        OR p_name IS NULL OR octet_length(team_name) NOT BETWEEN 1 AND 512 OR p_name ~ '[[:cntrl:]]'
        OR p_circle IS NULL OR p_circle !~ '^[a-z][a-z0-9_-]{0,62}$' THEN
        RAISE EXCEPTION 'invalid virtual team registration' USING ERRCODE = '22023';
    END IF;

    -- Keep policy membership and the write in the same authorization window.
    PERFORM FROM graph.circle_policy_state WHERE singleton FOR SHARE;
    IF NOT coalesce(p_circle = ANY(graph.visible_circles()), false) OR NOT EXISTS (
        SELECT FROM graph.node_kind k
        WHERE (k.account, k.kind) = (instance, 'virtual_team') AND graph.visible(k.circle_labels)
    ) THEN
        RAISE EXCEPTION 'virtual team registration is not authorized' USING ERRCODE = 'GRDEN';
    END IF;

    request_tx := pg_current_xact_id();
    INSERT INTO graph.virtual_team_registration VALUES (request_tx, instance, actor, p_circle, team_key);
    INSERT INTO graph.node AS n (account, kind, key, name, circle_labels, writer_circle)
    VALUES (instance, 'virtual_team', team_key, team_name, ARRAY[p_circle], p_circle)
    ON CONFLICT ON CONSTRAINT node_account_kind_key_key DO NOTHING RETURNING n.scope_id INTO team_id;
    created := FOUND;
    DELETE FROM graph.virtual_team_registration WHERE tx = request_tx;

    IF NOT created THEN
        SELECT n.scope_id INTO team_id FROM graph.node n
        WHERE (n.account, n.kind, n.key) = (instance, 'virtual_team', team_key)
          AND n.retired_at IS NULL AND (n.circle_labels, n.writer_circle) = (ARRAY[p_circle], p_circle)
          AND n.name = team_name AND n.properties = '{}'::jsonb;
        IF NOT FOUND THEN
            RAISE EXCEPTION 'virtual team key already exists with different content or scope' USING ERRCODE = 'GRCFL';
        END IF;
    END IF;

    id := team_id::text;
    name := team_name;
    label := 'virtual_team';
    properties := '{}'::jsonb;
    RETURN NEXT;
END
$$;

REVOKE ALL ON FUNCTION graph.register_virtual_team(text, text, text) FROM PUBLIC, hub_web;
GRANT EXECUTE ON FUNCTION graph.register_virtual_team(text, text, text) TO hub;
