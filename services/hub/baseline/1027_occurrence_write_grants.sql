-- Reissue seed-owned grants through the Hub. Keep an empty legacy seed harmless during a rolling upgrade.
DELETE FROM graph.meeting_knowledge_grant;
ALTER TABLE graph.meeting_knowledge_grant ADD COLUMN user_id text NOT NULL
    CHECK (user_id ~ '^[A-Za-z0-9_-]{1,128}$'),
    ADD COLUMN login_id bigint NOT NULL REFERENCES graph.person_login(id);

CREATE OR REPLACE FUNCTION graph.replace_meeting_knowledge_grants(p_grants jsonb) RETURNS void
    LANGUAGE plpgsql SECURITY DEFINER SET search_path TO 'pg_catalog', 'pg_temp' AS $$
BEGIN
    IF p_grants IS DISTINCT FROM '[]'::jsonb
       OR current_setting('hub.actor', true) IS DISTINCT FROM 'meeting-knowledge-grants'
       OR current_setting('hub.actor_kind', true) IS DISTINCT FROM 'seed' THEN
        RAISE EXCEPTION 'issue occurrence write grants through Hub' USING ERRCODE = '42501';
    END IF;
END
$$;

CREATE TABLE graph.meeting_write_grant_audit (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    account text NOT NULL DEFAULT public.instance_account(),
    meeting_id bigint NOT NULL,
    person text NOT NULL,
    user_id text NOT NULL,
    login_id bigint NOT NULL,
    enabled boolean NOT NULL,
    actor text NOT NULL,
    actor_kind text NOT NULL,
    changed_at timestamptz NOT NULL DEFAULT now(),
    meta jsonb DEFAULT nullif(current_setting('hub.actor_meta', true), '')::jsonb,
    CHECK (meta IS NULL OR (jsonb_typeof(meta) = 'object' AND octet_length(meta::text) <= 4096))
);
REVOKE ALL ON graph.meeting_write_grant_audit FROM PUBLIC, hub;
CREATE TRIGGER forbid_update BEFORE UPDATE ON graph.meeting_write_grant_audit
    FOR EACH ROW EXECUTE FUNCTION graph.forbid_update();
CREATE TRIGGER forbid_delete BEFORE DELETE ON graph.meeting_write_grant_audit
    FOR EACH ROW EXECUTE FUNCTION graph.forbid_delete();
CREATE TRIGGER forbid_truncate BEFORE TRUNCATE ON graph.meeting_write_grant_audit
    FOR EACH STATEMENT EXECUTE FUNCTION graph.forbid_delete();

CREATE FUNCTION graph.set_meeting_knowledge_grant(p_meeting bigint, p_person bigint, p_enabled boolean)
    RETURNS jsonb LANGUAGE plpgsql SECURITY DEFINER SET search_path TO 'pg_catalog', 'pg_temp' AS $$
DECLARE
    v_account text := public.instance_account();
    v_actor text := current_setting('hub.actor', true);
    v_reader text := graph.meeting_reader();
    v_series text;
    v_occurrence text;
    v_readers text[];
    v_person text;
    v_user text;
    v_login bigint;
BEGIN
    IF v_reader IS NULL OR current_setting('transaction_isolation') <> 'read committed' THEN
        RAISE EXCEPTION 'occurrence grant is not writable' USING ERRCODE = 'GRDEN';
    END IF;
    IF p_meeting IS NULL OR p_meeting <= 0 OR p_person IS NULL OR p_person <= 0 OR p_enabled IS NULL THEN
        RAISE EXCEPTION 'invalid occurrence grant' USING ERRCODE = '22023';
    END IF;

    PERFORM graph.lock_meeting_series_write();
    LOCK TABLE graph.circle IN SHARE MODE;
    PERFORM FROM graph.ontology_admin WHERE principal = v_actor FOR SHARE;
    IF NOT FOUND OR graph.scoped() THEN
        RAISE EXCEPTION 'occurrence grant is not writable' USING ERRCODE = 'GRDEN';
    END IF;
    SELECT o.series,o.occurrence,s.readers INTO v_series,v_occurrence,v_readers
    FROM graph.meeting_occurrence o JOIN graph.meeting_series s USING (account,series)
    WHERE (o.account,o.node_id) = (v_account,p_meeting) AND s.binding IS NOT NULL
      AND v_reader = ANY(s.readers) AND graph.meeting_knowledge_readable(o.account,o.node_id);
    IF NOT FOUND THEN
        RAISE EXCEPTION 'occurrence grant is not writable' USING ERRCODE = 'GRDEN';
    END IF;

    IF p_enabled THEN
        SELECT p.handle,l.user_id,l.id INTO v_person,v_user,v_login FROM graph.person p
        JOIN graph.node n ON (n.account,n.id) = (p.account,p.node_id)
        JOIN graph.person_login l ON (l.account,l.handle) = (p.account,p.handle)
        WHERE (p.account,p.node_id) = (v_account,p_person) AND NOT p.is_agent
          AND n.retired_at IS NULL AND l.retired_at IS NULL AND l.user_id = ANY(v_readers)
        FOR SHARE OF p,n,l;
        IF NOT FOUND THEN
            RAISE EXCEPTION 'an active registered meeting reader is required' USING ERRCODE = 'P0002';
        END IF;
        INSERT INTO graph.meeting_knowledge_grant AS g (account,series,occurrence,person,user_id,login_id)
        VALUES (v_account,v_series,v_occurrence,v_person,v_user,v_login)
        ON CONFLICT (account,series,occurrence,person) DO UPDATE SET user_id = excluded.user_id, login_id = excluded.login_id
        WHERE (g.user_id,g.login_id) IS DISTINCT FROM (excluded.user_id,excluded.login_id);
        IF NOT FOUND THEN RETURN jsonb_build_object('enabled',true,'changed',false); END IF;
    ELSE
        DELETE FROM graph.meeting_knowledge_grant g USING graph.person p
        WHERE (g.account,g.series,g.occurrence) = (v_account,v_series,v_occurrence)
          AND (p.account,p.handle,p.node_id) = (g.account,g.person,p_person)
        RETURNING g.person,g.user_id,g.login_id INTO v_person,v_user,v_login;
        IF NOT FOUND THEN RETURN jsonb_build_object('enabled',false,'changed',false); END IF;
    END IF;
    INSERT INTO graph.meeting_write_grant_audit (account,meeting_id,person,user_id,login_id,enabled,actor,actor_kind)
    VALUES (v_account,p_meeting,v_person,v_user,v_login,p_enabled,v_actor,current_setting('hub.actor_kind', true));
    RETURN jsonb_build_object('enabled',p_enabled,'changed',true);
END
$$;
REVOKE ALL ON FUNCTION graph.set_meeting_knowledge_grant(bigint,bigint,boolean) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION graph.set_meeting_knowledge_grant(bigint,bigint,boolean) TO hub;

CREATE OR REPLACE FUNCTION graph.meeting_knowledge_authorized(p_account text, p_parent bigint) RETURNS boolean
    LANGUAGE sql STABLE SECURITY DEFINER SET search_path TO 'pg_catalog', 'pg_temp' AS $$
    SELECT NOT graph.scoped() AND p_account = public.instance_account() AND graph.meeting_reader() IS NOT NULL
      AND graph.meeting_knowledge_readable(p_account,p_parent) AND EXISTS (
        SELECT FROM graph.meeting_occurrence o JOIN graph.meeting_series s USING (account,series)
        JOIN graph.meeting_knowledge_grant g USING (account,series,occurrence)
        JOIN graph.person p ON (p.account,p.handle) = (g.account,g.person)
        JOIN graph.node n ON (n.account,n.id) = (p.account,p.node_id)
        JOIN graph.person_login l ON (l.account,l.handle,l.user_id,l.id) = (g.account,g.person,g.user_id,g.login_id)
        WHERE (o.account,o.node_id) = (p_account,p_parent) AND s.binding IS NOT NULL
          AND NOT p.is_agent AND n.retired_at IS NULL AND l.retired_at IS NULL
          AND g.user_id = graph.meeting_reader() AND g.user_id = ANY(s.readers)
      )
$$;
