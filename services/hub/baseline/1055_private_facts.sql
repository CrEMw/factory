-- A private fact belongs to its author. It needs no right in the circle of its predicate.
CREATE FUNCTION datalog.owned(owner_principal text) RETURNS boolean
    LANGUAGE sql STABLE SET search_path TO 'pg_catalog', 'pg_temp' AS $$
    SELECT coalesce(current_setting('hub.actor_kind', true) IN ('human', 'agent')
        AND owner_principal = current_setting('hub.actor', true), false)
$$;
REVOKE ALL ON FUNCTION datalog.owned(text) FROM PUBLIC, hub_web;
GRANT EXECUTE ON FUNCTION datalog.owned(text) TO hub;

-- Every signed-in person reads the declarations that ship with the Hub. They name no data of the installation.
-- The views behind them keep the row security of their tables.
ALTER POLICY read ON datalog.predicate USING (graph.fact_visible(circle_labels)
    OR ((managed OR name = 'hub_note') AND current_setting('hub.actor_kind', true) IN ('human', 'agent')));

ALTER POLICY audience ON datalog.fact USING (
    CASE WHEN private_owner IS NULL THEN graph.fact_visible(circle_labels) ELSE datalog.owned(private_owner) END
    AND predicate IN (SELECT id FROM datalog.predicate));
-- The restrictive policy above has no WITH CHECK, so it also refuses a new fact of another owner.
ALTER POLICY assert ON datalog.fact WITH CHECK (private_owner IS NOT NULL OR graph.writable(circle_labels, writer_circle));
ALTER POLICY retract ON datalog.fact USING (private_owner IS NOT NULL OR graph.writable(circle_labels, writer_circle));
-- The journal may still hold private entries of managed predicates. They keep the check of their circle.
ALTER POLICY read ON datalog.event USING (
    (datalog.visible(circle_labels, private_owner) AND predicate IN (SELECT id FROM datalog.predicate))
    OR (datalog.owned(private_owner) AND predicate IN (SELECT id FROM datalog.predicate WHERE NOT managed)));

-- A person registered by the Hub itself starts outside every circle, so nobody sees them until they are classified.
-- Only a function of the schema owner passes: for a statement of the service current_user is hub.
DROP TRIGGER check_fact_scope ON graph.node;
CREATE TRIGGER check_fact_scope BEFORE UPDATE ON graph.node
FOR EACH ROW EXECUTE FUNCTION graph.check_fact_scope();
CREATE TRIGGER check_new_fact_scope BEFORE INSERT ON graph.node
FOR EACH ROW WHEN (current_user = 'hub' OR NEW.kind <> 'person'
    OR NEW.circle_labels IS NOT NULL OR NEW.writer_circle IS NOT NULL)
EXECUTE FUNCTION graph.check_fact_scope();

-- Bind the signed-in person to the directory identity that Hub Web verified, and register them on the first sign-in.
-- It grants no circle. An existing binding stays, but a binding of another directory identity refuses the sign-in:
-- the account is found by email, and an address can pass to somebody else.
CREATE FUNCTION graph.bind_directory_login(p_name text) RETURNS text
    LANGUAGE plpgsql SECURITY DEFINER SET search_path TO 'pg_catalog', 'pg_temp' AS $$
DECLARE
    v_account text := public.instance_account();
    v_actor text := graph.require_fresh_human();
    v_user text := substr(v_actor, 6);
    v_tenant uuid := nullif(current_setting('hub.entra_tenant_id', true), '')::uuid;
    v_object uuid := nullif(current_setting('hub.entra_object_id', true), '')::uuid;
    v_handle text;
    v_node bigint;
BEGIN
    IF v_actor !~ '^user:[A-Za-z0-9_-]{1,128}$' OR v_tenant IS NULL OR v_object IS NULL THEN
        RAISE EXCEPTION 'a verified directory sign-in is required' USING ERRCODE = 'GRLGN';
    END IF;
    IF p_name IS NULL OR char_length(p_name) NOT BETWEEN 1 AND 200 OR p_name <> btrim(p_name) OR p_name ~ '[[:cntrl:]]' THEN
        RAISE EXCEPTION 'invalid directory person' USING ERRCODE = '22023';
    END IF;
    -- The lock of graph.register_directory_person: two sign-ins register one person.
    PERFORM pg_advisory_xact_lock(hashtextextended(
        'graph.person_directory/' || v_account || '/' || v_tenant::text || '/' || v_object::text, 0));
    SELECT handle INTO v_handle FROM graph.person_login
    WHERE account = v_account AND user_id = v_user AND retired_at IS NULL;
    IF FOUND THEN
        IF EXISTS (SELECT FROM graph.person_directory_identity WHERE (account, handle) = (v_account, v_handle)
                   AND (tenant_id, object_id) IS DISTINCT FROM (v_tenant, v_object)) THEN
            RAISE EXCEPTION 'the account belongs to another directory identity' USING ERRCODE = 'GRLGN';
        END IF;
        RETURN v_handle;
    END IF;
    -- A person who retired their own link links again by hand.
    IF EXISTS (SELECT FROM graph.person_login WHERE account = v_account AND user_id = v_user) THEN
        RETURN NULL;
    END IF;
    SELECT handle INTO v_handle FROM graph.person_directory_identity
    WHERE (account, tenant_id, object_id) = (v_account, v_tenant, v_object);
    IF NOT FOUND THEN
        -- A new person changes the owner of a mailbox key, so somebody who already has one links by hand.
        IF EXISTS (SELECT FROM mailbox.keys WHERE id = v_actor) THEN
            RETURN NULL;
        END IF;
        -- A person added earlier without a directory identity is not duplicated, and an email does not prove who they are.
        IF EXISTS (SELECT FROM graph.person p JOIN auth."user" u ON lower(u.email) = lower(p.email)
                   WHERE p.account = v_account AND u.id = v_user
                     AND NOT EXISTS (SELECT FROM graph.person_directory_identity i
                                     WHERE (i.account, i.handle) = (p.account, p.handle))) THEN
            RETURN NULL;
        END IF;
        v_handle := 'entra' || replace(gen_random_uuid()::text, '-', '');
        INSERT INTO graph.node (account, kind, key) VALUES (v_account, 'person', v_handle) RETURNING id INTO v_node;
        INSERT INTO graph.person (account, node_id, handle, name) VALUES (v_account, v_node, v_handle, p_name);
        INSERT INTO graph.person_directory_identity (account, handle, tenant_id, object_id, registered_by, registered_kind)
        VALUES (v_account, v_handle, v_tenant, v_object, v_actor, 'human');
    END IF;
    INSERT INTO graph.person_login (user_id, handle) VALUES (v_user, v_handle);
    RETURN v_handle;
END
$$;
REVOKE ALL ON FUNCTION graph.bind_directory_login(text) FROM PUBLIC, hub_web;
GRANT EXECUTE ON FUNCTION graph.bind_directory_login(text) TO hub;

-- Hub Web links a directory identity to one account, and an account to one directory identity.
CREATE UNIQUE INDEX account_entra_identity ON auth.account ("accountId") WHERE "providerId" = 'entra';
CREATE UNIQUE INDEX account_entra_user ON auth.account ("userId") WHERE "providerId" = 'entra';

-- People see and retire their own link even while their person has no circle.
ALTER POLICY person_login_scope ON graph.person_login USING ('user:' || user_id = current_setting('hub.actor', true));
