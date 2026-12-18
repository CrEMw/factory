-- Direct memberships that the caller may see: their own, and everyone's in a circle they own.
-- An agent sees only what a membership with agent_read shows. A roster row keeps its person principal.
CREATE FUNCTION datalog.circle_members() RETURNS TABLE(principal text, circle text, rights text[])
    LANGUAGE sql STABLE SECURITY DEFINER SET search_path TO 'pg_catalog', 'pg_temp' AS $$
    SELECT m.principal, m.circle, array_remove(ARRAY[
        CASE WHEN m.can_write THEN 'write' END, CASE WHEN m.agent_read THEN 'agent_read' END,
        CASE WHEN m.agent_write THEN 'agent_write' END, CASE WHEN m.can_schema THEN 'schema' END,
        CASE WHEN m.is_owner THEN 'owner' END], NULL)
    FROM graph.circle_member m
    JOIN graph.member_paths(current_setting('hub.actor', true), current_setting('hub.actor_kind', true)) p ON p.circle_id = m.circle
    WHERE current_setting('hub.actor_kind', true) IN ('human', 'agent') AND EXISTS (
        SELECT FROM graph.circle_member o
        WHERE o.circle = m.circle AND (o.agent_read OR current_setting('hub.actor_kind', true) = 'human')
          AND o.principal = ANY (graph.circle_member_principals(current_setting('hub.actor', true)))
          AND (o.principal = m.principal OR o.is_owner))
    ORDER BY m.circle, m.principal
$$;
REVOKE ALL ON FUNCTION datalog.circle_members() FROM PUBLIC, hub_web;
GRANT EXECUTE ON FUNCTION datalog.circle_members() TO hub;
