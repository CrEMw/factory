-- A reserved circle ID names the same immutable scope ID used by the public graph node.
CREATE FUNCTION graph.circle_node_ref(p_scope_id uuid) RETURNS text
    LANGUAGE plpgsql IMMUTABLE STRICT SET search_path TO 'pg_catalog', 'pg_temp' AS $$
DECLARE
    alphabet constant text := '0123456789abcdefghjkmnpqrstvwxyz';
    bytes bytea := decode(replace(p_scope_id::text, '-', ''), 'hex');
    number numeric := 0;
    encoded text := '';
BEGIN
    FOR i IN 0..15 LOOP
        number := number * 256 + get_byte(bytes, i);
    END LOOP;
    LOOP
        encoded := substr(alphabet, mod(number, 32)::integer + 1, 1) || encoded;
        number := div(number, 32);
        EXIT WHEN number = 0;
    END LOOP;
    -- Match the public UUID codec's leading-zero escape for an RFC 4648 alias.
    IF encoded ~ '^[a-z2-7]{25}[aeimquy4]$' THEN
        encoded := '0' || encoded;
    END IF;
    RETURN 'node-' || encoded;
END
$$;

CREATE FUNCTION graph.circle_node_uuid(p_circle text) RETURNS uuid
    LANGUAGE plpgsql IMMUTABLE STRICT SET search_path TO 'pg_catalog', 'pg_temp' AS $$
DECLARE
    alphabet constant text := '0123456789abcdefghjkmnpqrstvwxyz';
    hex_alphabet constant text := '0123456789abcdef';
    number numeric := 0;
    digits text := substr(p_circle, 6);
    hex text := '';
    scope_id uuid;
BEGIN
    IF p_circle !~ '^node-[0-9a-hjkmnp-tv-z]{1,27}$' THEN
        RETURN NULL;
    END IF;
    FOR i IN 1..length(digits) LOOP
        number := number * 32 + strpos(alphabet, substr(digits, i, 1)) - 1;
    END LOOP;
    IF number > 340282366920938463463374607431768211455 THEN
        RETURN NULL;
    END IF;
    FOR i IN 1..32 LOOP
        hex := substr(hex_alphabet, mod(number, 16)::integer + 1, 1) || hex;
        number := div(number, 16);
    END LOOP;
    scope_id := hex::uuid;
    RETURN CASE WHEN graph.circle_node_ref(scope_id) = p_circle THEN scope_id END;
END
$$;

CREATE TABLE graph.circle_node_anchor (
    circle text PRIMARY KEY REFERENCES graph.circle(id),
    account text NOT NULL DEFAULT public.instance_account(),
    node_id bigint NOT NULL,
    node_kind text NOT NULL CHECK (node_kind IN ('person', 'virtual_team')),
    UNIQUE (account, node_id),
    FOREIGN KEY (account, node_id, node_kind) REFERENCES graph.node (account, id, kind)
);

REVOKE ALL ON graph.circle_node_anchor FROM PUBLIC, hub, hub_web;
CREATE TRIGGER forbid_update BEFORE UPDATE ON graph.circle_node_anchor
    FOR EACH ROW EXECUTE FUNCTION graph.forbid_update();
CREATE TRIGGER forbid_delete BEFORE DELETE ON graph.circle_node_anchor
    FOR EACH ROW EXECUTE FUNCTION graph.forbid_delete();
CREATE TRIGGER forbid_truncate BEFORE TRUNCATE ON graph.circle_node_anchor
    FOR EACH STATEMENT EXECUTE FUNCTION graph.forbid_delete();

CREATE FUNCTION graph.bind_circle_node() RETURNS trigger
    LANGUAGE plpgsql SECURITY DEFINER SET search_path TO 'pg_catalog', 'pg_temp' AS $$
DECLARE
    bound record;
BEGIN
    IF TG_WHEN = 'BEFORE' THEN
        -- Reject attempts to reinterpret a preexisting legacy circle, even on a no-op insert.
        IF EXISTS (SELECT FROM graph.circle WHERE id = NEW.id)
            AND NOT EXISTS (SELECT FROM graph.circle_node_anchor WHERE circle = NEW.id) THEN
            RAISE EXCEPTION 'circle ID is already in use by a legacy circle' USING ERRCODE = 'GRCFL';
        END IF;
        RETURN NEW;
    END IF;

    IF NEW.home THEN
        RAISE EXCEPTION 'an anchored circle cannot be the installation home' USING ERRCODE = 'GRCIR';
    END IF;
    SELECT n.account, n.id, n.kind INTO bound
    FROM graph.node n
    WHERE n.account = public.instance_account()
      AND n.scope_id = graph.circle_node_uuid(NEW.id)
      AND n.retired_at IS NULL
      AND (n.kind = 'virtual_team' OR (n.kind = 'person' AND EXISTS (
          SELECT FROM graph.person p WHERE (p.account, p.node_id) = (n.account, n.id) AND NOT p.is_agent
      )))
    FOR SHARE OF n;
    IF NOT FOUND THEN
        RAISE EXCEPTION 'circle requires an active person or virtual team node' USING ERRCODE = 'GRCIR';
    END IF;
    INSERT INTO graph.circle_node_anchor (circle, account, node_id, node_kind)
    VALUES (NEW.id, bound.account, bound.id, bound.kind);
    RETURN NEW;
END
$$;

CREATE TRIGGER check_circle_node_collision BEFORE INSERT ON graph.circle
    FOR EACH ROW WHEN (starts_with(NEW.id, 'node-')) EXECUTE FUNCTION graph.bind_circle_node();
CREATE TRIGGER bind_circle_node AFTER INSERT ON graph.circle
    FOR EACH ROW WHEN (starts_with(NEW.id, 'node-')) EXECUTE FUNCTION graph.bind_circle_node();

CREATE FUNCTION graph.check_personal_circle_parent() RETURNS trigger
    LANGUAGE plpgsql SECURITY DEFINER SET search_path TO 'pg_catalog', 'pg_temp' AS $$
BEGIN
    IF EXISTS (SELECT FROM graph.circle_node_anchor WHERE circle = NEW.parent AND node_kind = 'person') THEN
        RAISE EXCEPTION 'a personal circle cannot be a parent' USING ERRCODE = 'GRCIR';
    END IF;
    RETURN NEW;
END
$$;

CREATE TRIGGER check_personal_circle_parent BEFORE INSERT OR UPDATE ON graph.circle_parent
    FOR EACH ROW EXECUTE FUNCTION graph.check_personal_circle_parent();

CREATE FUNCTION graph.owns_personal_circle(p_circle text, p_principal text) RETURNS boolean
    LANGUAGE sql STABLE SECURITY DEFINER SET search_path TO 'pg_catalog', 'pg_temp' AS $$
    SELECT EXISTS (
        SELECT FROM graph.circle_node_anchor a
        JOIN graph.node n ON (n.account, n.id, n.kind) = (a.account, a.node_id, a.node_kind)
        JOIN graph.person p ON (p.account, p.node_id) = (a.account, a.node_id)
        JOIN graph.person_login l ON (l.account, l.handle) = (p.account, p.handle)
        JOIN auth."user" u ON u.id = l.user_id
        WHERE a.circle = p_circle AND a.account = public.instance_account() AND a.node_kind = 'person'
          AND n.retired_at IS NULL AND NOT p.is_agent AND l.retired_at IS NULL
          AND p_principal = 'user:' || u.id AND u."emailVerified"
    )
$$;

CREATE FUNCTION graph.check_personal_circle_grant() RETURNS trigger
    LANGUAGE plpgsql SECURITY DEFINER SET search_path TO 'pg_catalog', 'pg_temp' AS $$
BEGIN
    IF EXISTS (SELECT FROM graph.circle_node_anchor WHERE circle = NEW.circle AND node_kind = 'person')
        AND NOT graph.owns_personal_circle(NEW.circle, NEW.principal) THEN
        RAISE EXCEPTION 'personal circle rights require its verified owner' USING ERRCODE = 'GRCIR';
    END IF;
    RETURN NEW;
END
$$;

CREATE TRIGGER check_personal_circle_grant BEFORE INSERT OR UPDATE ON graph.circle_member
    FOR EACH ROW EXECUTE FUNCTION graph.check_personal_circle_grant();

REVOKE ALL ON FUNCTION graph.circle_node_ref(uuid), graph.circle_node_uuid(text), graph.bind_circle_node(),
    graph.check_personal_circle_parent(), graph.owns_personal_circle(text, text),
    graph.check_personal_circle_grant() FROM PUBLIC, hub, hub_web;

CREATE FUNCTION graph.circle_member_principals(p_actor text) RETURNS text[]
    LANGUAGE sql STABLE SET search_path TO 'pg_catalog', 'pg_temp' AS $$
    SELECT ARRAY[p_actor]
$$;
REVOKE ALL ON FUNCTION graph.circle_member_principals(text) FROM PUBLIC, hub, hub_web;

CREATE OR REPLACE FUNCTION graph.visible_circles() RETURNS text[]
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
            CASE WHEN a.node_kind = 'virtual_team' THEN graph.circle_member_principals(current_setting('hub.actor', true))
                 ELSE ARRAY[current_setting('hub.actor', true)] END
        )
        WHERE (current_setting('hub.actor_kind', true) = 'human' OR
              (current_setting('hub.actor_kind', true) = 'agent' AND m.agent_read))
          AND CASE WHEN a.node_kind = 'person' THEN graph.owns_personal_circle(a.id, current_setting('hub.actor', true))
                   ELSE m.principal IS NOT NULL END
        UNION
        SELECT p.parent FROM graph.circle_parent p JOIN visible v ON v.id = p.child
        JOIN active a ON a.id = p.parent
    )
    SELECT ARRAY(SELECT id FROM visible ORDER BY id)
$$;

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
$$;

-- Team nodes are installation-defined facts. Their lifecycle does not grant circle memberships.
CREATE FUNCTION graph.install_virtual_team_kind(p_account text) RETURNS void
    LANGUAGE sql SET search_path TO 'pg_catalog', 'pg_temp' AS $$
    WITH installed AS (
        INSERT INTO graph.node_kind (account, kind) VALUES (p_account, 'virtual_team')
        ON CONFLICT DO NOTHING RETURNING account, kind
    )
    INSERT INTO graph.node_write_policy (account, kind) SELECT account, kind FROM installed
$$;

CREATE FUNCTION graph.install_virtual_team_catalog() RETURNS trigger
    LANGUAGE plpgsql SET search_path TO 'pg_catalog', 'pg_temp' AS $$
BEGIN
    PERFORM graph.install_virtual_team_kind(NEW.account);
    RETURN NULL;
END
$$;

REVOKE ALL ON FUNCTION graph.install_virtual_team_kind(text), graph.install_virtual_team_catalog() FROM PUBLIC;
CREATE TRIGGER install_virtual_team_catalog AFTER INSERT ON public.instance
    FOR EACH ROW EXECUTE FUNCTION graph.install_virtual_team_catalog();
SELECT graph.install_virtual_team_kind(account) FROM public.instance WHERE id;
