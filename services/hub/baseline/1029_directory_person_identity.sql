CREATE TABLE graph.person_directory_identity (
    account text NOT NULL DEFAULT public.instance_account(),
    handle text NOT NULL,
    tenant_id uuid NOT NULL CHECK (tenant_id <> '00000000-0000-0000-0000-000000000000'),
    object_id uuid NOT NULL CHECK (object_id <> '00000000-0000-0000-0000-000000000000'),
    registered_by text NOT NULL,
    registered_kind text NOT NULL CHECK (registered_kind IN ('human', 'agent')),
    registered_at timestamptz NOT NULL DEFAULT now(),
    meta jsonb DEFAULT nullif(current_setting('hub.actor_meta', true), '')::jsonb,
    PRIMARY KEY (account, handle),
    UNIQUE (account, tenant_id, object_id),
    FOREIGN KEY (account, handle) REFERENCES graph.person (account, handle),
    CHECK (meta IS NULL OR (jsonb_typeof(meta) = 'object' AND octet_length(meta::text) <= 4096))
);
REVOKE ALL ON graph.person_directory_identity FROM PUBLIC, hub, hub_web;
CREATE TRIGGER forbid_update BEFORE UPDATE ON graph.person_directory_identity
    FOR EACH ROW EXECUTE FUNCTION graph.forbid_update();
CREATE TRIGGER forbid_delete BEFORE DELETE ON graph.person_directory_identity
    FOR EACH ROW EXECUTE FUNCTION graph.forbid_delete();
CREATE TRIGGER forbid_truncate BEFORE TRUNCATE ON graph.person_directory_identity
    FOR EACH STATEMENT EXECUTE FUNCTION graph.forbid_delete();

CREATE FUNCTION graph.register_directory_person(p_tenant uuid, p_object uuid, p_name text)
    RETURNS TABLE (created boolean, id text, name text, label text, properties jsonb)
    LANGUAGE plpgsql SECURITY DEFINER SET search_path TO 'pg_catalog', 'pg_temp' AS $$
DECLARE
    v_account text := public.instance_account();
    v_actor text := current_setting('hub.actor', true);
    v_kind text := current_setting('hub.actor_kind', true);
    v_handle text;
    v_node bigint;
    v_name text;
    v_retired timestamptz;
    v_agent boolean;
BEGIN
    IF v_actor IS NULL OR v_actor !~ '^user:[A-Za-z0-9_-]{1,128}$'
       OR v_kind IS NULL OR v_kind NOT IN ('human', 'agent') THEN
        RAISE EXCEPTION 'directory registration requires a signed-in administrator' USING ERRCODE = 'GRDEN';
    END IF;
    LOCK TABLE graph.circle IN SHARE MODE;
    PERFORM FROM graph.ontology_admin WHERE principal = v_actor FOR SHARE;
    IF NOT FOUND OR EXISTS (SELECT FROM graph.circle) THEN
        RAISE EXCEPTION 'directory registration requires a global administrator' USING ERRCODE = 'GRDEN';
    END IF;
    IF p_tenant IS NULL OR p_object IS NULL OR p_name IS NULL
       OR p_tenant = '00000000-0000-0000-0000-000000000000'
       OR p_object = '00000000-0000-0000-0000-000000000000'
       OR char_length(p_name) NOT BETWEEN 1 AND 200 OR p_name <> btrim(p_name)
       OR p_name ~ '[[:cntrl:]]' THEN
        RAISE EXCEPTION 'invalid directory person' USING ERRCODE = '22023';
    END IF;

    PERFORM pg_advisory_xact_lock(hashtextextended(
        'graph.person_directory/' || v_account || '/' || p_tenant::text || '/' || p_object::text, 0));
    SELECT n.id, p.name, n.retired_at, p.is_agent INTO v_node, v_name, v_retired, v_agent
    FROM graph.person_directory_identity i
    JOIN graph.person p USING (account, handle)
    JOIN graph.node n ON (n.account, n.id) = (p.account, p.node_id)
    WHERE (i.account, i.tenant_id, i.object_id) = (v_account, p_tenant, p_object)
    FOR SHARE OF p, n;
    IF FOUND THEN
        IF v_retired IS NOT NULL OR v_agent OR v_name IS DISTINCT FROM p_name THEN
            RAISE EXCEPTION 'directory person already registered with different content' USING ERRCODE = 'GRCFL';
        END IF;
        created := false;
    ELSE
        v_handle := 'entra' || replace(gen_random_uuid()::text, '-', '');
        INSERT INTO graph.node AS n (account, kind, key)
        VALUES (v_account, 'person', v_handle)
        ON CONFLICT (account, kind, key) DO NOTHING RETURNING n.id INTO v_node;
        IF NOT FOUND THEN
            RAISE EXCEPTION 'directory person handle already exists' USING ERRCODE = 'GRCFL';
        END IF;
        INSERT INTO graph.person (account, node_id, handle, name)
        VALUES (v_account, v_node, v_handle, p_name);
        INSERT INTO graph.person_directory_identity (account, handle, tenant_id, object_id, registered_by, registered_kind)
        VALUES (v_account, v_handle, p_tenant, p_object, v_actor, v_kind);
        created := true;
    END IF;
    id := v_node::text;
    name := p_name;
    label := 'person';
    properties := '{}'::jsonb;
    RETURN NEXT;
END;
$$;
REVOKE ALL ON FUNCTION graph.register_directory_person(uuid, uuid, text) FROM PUBLIC, hub_web;
GRANT EXECUTE ON FUNCTION graph.register_directory_person(uuid, uuid, text) TO hub;

CREATE OR REPLACE FUNCTION graph.person_login_guard() RETURNS trigger
    LANGUAGE plpgsql SECURITY DEFINER SET search_path TO 'pg_catalog', 'pg_temp' AS $$
DECLARE
    v_actor text := graph.require_fresh_human();
    v_person record;
BEGIN
    IF TG_OP = 'INSERT' THEN
        IF NEW.account IS DISTINCT FROM public.instance_account() OR v_actor IS DISTINCT FROM 'user:' || NEW.user_id THEN
            RAISE EXCEPTION 'a login is bound only by its own user' USING ERRCODE = 'GRLGN';
        END IF;
        SELECT p.is_agent, n.retired_at, i.tenant_id, i.object_id INTO v_person
        FROM graph.person p
        JOIN graph.node n ON (n.account, n.id) = (p.account, p.node_id)
        LEFT JOIN graph.person_directory_identity i ON (i.account, i.handle) = (p.account, p.handle)
        WHERE (p.account, p.handle) = (NEW.account, NEW.handle)
        FOR SHARE OF p, n;
        IF NOT FOUND OR v_person.tenant_id IS NULL OR v_person.object_id IS NULL
           OR v_person.tenant_id::text IS DISTINCT FROM current_setting('hub.entra_tenant_id', true)
           OR v_person.object_id::text IS DISTINCT FROM current_setting('hub.entra_object_id', true) THEN
            RAISE EXCEPTION 'verified sign-in does not match the directory person' USING ERRCODE = 'GRLGN';
        END IF;
        IF v_person.retired_at IS NOT NULL THEN
            RAISE EXCEPTION 'person is retired' USING ERRCODE = 'GRRET';
        END IF;
        IF v_person.is_agent THEN
            RAISE EXCEPTION 'a login binds to a human' USING ERRCODE = 'GRLGN';
        END IF;
        NEW.actor := v_actor;
        NEW.actor_kind := 'human';
        NEW.created_at := now();
        NEW.retired_at := NULL;
        NEW.retired_by := NULL;
        RETURN NEW;
    END IF;
    IF OLD.account IS DISTINCT FROM public.instance_account() OR v_actor IS DISTINCT FROM 'user:' || OLD.user_id THEN
        RAISE EXCEPTION 'a login is retired only by its own user' USING ERRCODE = 'GRLGN';
    END IF;
    IF OLD.retired_at IS NOT NULL OR NEW.retired_at IS NULL
       OR (to_jsonb(NEW) - 'retired_at' - 'retired_by') IS DISTINCT FROM (to_jsonb(OLD) - 'retired_at' - 'retired_by') THEN
        RAISE EXCEPTION 'graph.person_login: a login is only retired, once' USING ERRCODE = 'GRFRB';
    END IF;
    NEW.retired_at := now();
    NEW.retired_by := v_actor;
    RETURN NEW;
END;
$$;
