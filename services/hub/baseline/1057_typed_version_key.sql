-- A new version closes the live one by its key. The key was compared as text, so no index could serve it, and row
-- security checked the right to write on every live row of the table. The key keeps its own type now.
CREATE OR REPLACE FUNCTION plan.version_guard() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path TO 'pg_catalog', 'pg_temp'
    AS $_$
DECLARE
    v_who text[] := plan.require_actor(string_to_array(TG_ARGV[1], ','));
BEGIN
    IF TG_OP = 'INSERT' THEN
        NEW.valid_from := now();
        NEW.valid_to := NULL;
        NEW.closed_by := NULL;
        NEW.actor := v_who[1];
        NEW.actor_kind := v_who[2];
        PERFORM set_config('plan.closing', '1', true);
        EXECUTE format('UPDATE %1$I.%2$I SET valid_to = now() WHERE account = ($1).account AND %3$I = ($1).%3$I AND valid_to IS NULL',
                       TG_TABLE_SCHEMA, TG_TABLE_NAME, TG_ARGV[0])
            USING NEW;
        PERFORM set_config('plan.closing', '', true);
        RETURN NEW;
    END IF;
    IF OLD.valid_to IS NOT NULL OR NEW.valid_to IS NULL
       OR (to_jsonb(NEW) - 'valid_to' - 'closed_by') IS DISTINCT FROM (to_jsonb(OLD) - 'valid_to' - 'closed_by') THEN
        RAISE EXCEPTION '%.%: a version is only closed, once', TG_TABLE_SCHEMA, TG_TABLE_NAME USING ERRCODE = 'GRFRB';
    END IF;
    IF coalesce(current_setting('plan.closing', true), '') <> '1' AND v_who[2] <> 'human' THEN
        RAISE EXCEPTION '%.%: only a human closes a version without a new one', TG_TABLE_SCHEMA, TG_TABLE_NAME
            USING ERRCODE = 'GRFRB';
    END IF;
    NEW.valid_to := now();
    NEW.closed_by := v_who[1];
    RETURN NEW;
END;
$_$;
