-- Compute the actor's visible circles once per statement instead of once per row.
--
-- Row policies call graph.visible_circles() for every row they check (graph.visible, graph.fact_visible,
-- graph.node_readable, graph.writable). Each call walks the circle tree and the memberships, about 1 ms on a
-- small installation, so a page that reads a few thousand nodes spends seconds in it. A STABLE function may
-- return the same result for the whole statement, but PostgreSQL does not cache it across rows.
--
-- The function now keeps its last result in two transaction-local settings. The key is the actor, the actor
-- kind, the statement start time and a circle epoch. Statement triggers raise the epoch after any write to the
-- tables the result depends on, so a policy change inside a statement is seen by the next call. The settings
-- disappear at the end of the transaction.
CREATE OR REPLACE FUNCTION graph.visible_circles() RETURNS text[]
    LANGUAGE plpgsql STABLE SECURITY DEFINER SET search_path TO 'pg_catalog', 'pg_temp' AS $$
DECLARE
    memo_key text := concat_ws(E'\x1f', current_setting('hub.actor', true), current_setting('hub.actor_kind', true),
        statement_timestamp()::text, current_setting('hub.circle_epoch', true));
    result text[];
BEGIN
    IF current_setting('hub.visible_circles_key', true) IS NOT DISTINCT FROM memo_key THEN
        RETURN current_setting('hub.visible_circles', true)::text[];
    END IF;
    result := CASE WHEN NOT graph.planner() THEN graph.member_visible_circles()
                   WHEN graph.scope_ready() THEN graph.scope_labels(NULL)
                   ELSE ARRAY[]::text[] END;
    PERFORM set_config('hub.visible_circles', result::text, true), set_config('hub.visible_circles_key', memo_key, true);
    RETURN result;
END
$$;

-- Raise the circle epoch of the transaction: the next graph.visible_circles() call computes its result again.
CREATE FUNCTION graph.bump_circle_epoch() RETURNS trigger
    LANGUAGE plpgsql SET search_path TO 'pg_catalog', 'pg_temp' AS $$
BEGIN
    PERFORM set_config('hub.circle_epoch',
        (coalesce(nullif(current_setting('hub.circle_epoch', true), ''), '0')::bigint + 1)::text, true);
    RETURN NULL;
END
$$;
REVOKE ALL ON FUNCTION graph.bump_circle_epoch() FROM PUBLIC;

-- Every table that graph.member_visible_circles(), graph.scope_ready(), graph.circle_member_principals() and
-- graph.owns_personal_circle() read in the graph schema.
CREATE TRIGGER circle_epoch AFTER INSERT OR UPDATE OR DELETE OR TRUNCATE ON graph.circle
    FOR EACH STATEMENT EXECUTE FUNCTION graph.bump_circle_epoch();
CREATE TRIGGER circle_epoch AFTER INSERT OR UPDATE OR DELETE OR TRUNCATE ON graph.circle_parent
    FOR EACH STATEMENT EXECUTE FUNCTION graph.bump_circle_epoch();
CREATE TRIGGER circle_epoch AFTER INSERT OR UPDATE OR DELETE OR TRUNCATE ON graph.circle_member
    FOR EACH STATEMENT EXECUTE FUNCTION graph.bump_circle_epoch();
CREATE TRIGGER circle_epoch AFTER INSERT OR UPDATE OR DELETE OR TRUNCATE ON graph.circle_node_anchor
    FOR EACH STATEMENT EXECUTE FUNCTION graph.bump_circle_epoch();
CREATE TRIGGER circle_epoch AFTER INSERT OR UPDATE OR DELETE OR TRUNCATE ON graph.node
    FOR EACH STATEMENT EXECUTE FUNCTION graph.bump_circle_epoch();
CREATE TRIGGER circle_epoch AFTER INSERT OR UPDATE OR DELETE OR TRUNCATE ON graph.person
    FOR EACH STATEMENT EXECUTE FUNCTION graph.bump_circle_epoch();
CREATE TRIGGER circle_epoch AFTER INSERT OR UPDATE OR DELETE OR TRUNCATE ON graph.person_login
    FOR EACH STATEMENT EXECUTE FUNCTION graph.bump_circle_epoch();
