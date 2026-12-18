-- Keep the existing active-anchor, personal, roster and agent checks in one place.
-- A direct membership may also be reached through one or more children.
CREATE FUNCTION graph.member_paths(principal_id text, principal_kind text) RETURNS TABLE(circle_id text, direct boolean)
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
    ), visible(id, direct) AS (
        SELECT a.id, true FROM active a
        LEFT JOIN graph.circle_member m ON m.circle = a.id AND m.principal = ANY(
            CASE WHEN a.node_kind = 'virtual_team' THEN graph.circle_member_principals(principal_id)
                 ELSE ARRAY[principal_id] END
        )
        WHERE (principal_kind = 'human' OR
              (principal_kind = 'agent' AND m.agent_read))
          AND CASE WHEN a.node_kind = 'person' THEN graph.owns_personal_circle(a.id, principal_id)
                   ELSE m.principal IS NOT NULL END
        UNION
        SELECT p.parent, false FROM graph.circle_parent p JOIN visible v ON v.id = p.child
        JOIN active a ON a.id = p.parent
    )
    SELECT id, bool_or(direct) FROM visible GROUP BY id
$$;
REVOKE ALL ON FUNCTION graph.member_paths(text,text) FROM PUBLIC, hub, hub_web;

CREATE OR REPLACE FUNCTION graph.member_visible_circles(principal_id text, principal_kind text) RETURNS text[]
    LANGUAGE sql STABLE SECURITY DEFINER SET search_path TO 'pg_catalog', 'pg_temp' AS $$
    SELECT ARRAY(SELECT circle_id FROM graph.member_paths(principal_id,principal_kind) ORDER BY circle_id)
$$;

-- No target identity parameter. Ordinary queries cannot enumerate the roster.
CREATE FUNCTION datalog.my_circles() RETURNS TABLE(member_of text[], parents jsonb)
    LANGUAGE sql STABLE SECURITY DEFINER SET search_path TO 'pg_catalog', 'pg_temp' AS $$
    WITH allowed AS MATERIALIZED (
        SELECT * FROM graph.member_paths(current_setting('hub.actor',true),current_setting('hub.actor_kind',true))
        WHERE current_setting('hub.actor_kind',true) IN ('human','agent')
    )
    SELECT ARRAY(SELECT circle_id FROM allowed WHERE direct ORDER BY circle_id),
        (SELECT jsonb_agg(jsonb_build_array(child,parent) ORDER BY child,parent)
         FROM graph.circle_parent WHERE child IN (SELECT circle_id FROM allowed)
             AND parent IN (SELECT circle_id FROM allowed))
$$;
REVOKE ALL ON FUNCTION datalog.my_circles() FROM PUBLIC,hub_web;
GRANT EXECUTE ON FUNCTION datalog.my_circles() TO hub;

-- Expose the responsible circle with the same source, owner and RLS as the status.
CREATE OR REPLACE VIEW datalog.graph_rows WITH (security_invoker=true) AS
SELECT p.id AS predicate,v.args,i.labels AS circle_labels,i.writer_circle,i.private_owner,i.source_key
FROM datalog.graph_input i CROSS JOIN LATERAL (
    SELECT i.name,i.args
    UNION ALL SELECT 'hub_ticket_circle',jsonb_build_array(i.args->0,i.writer_circle) WHERE i.name='hub_status'
) v JOIN datalog.predicate p ON p.name=v.name AND p.managed
UNION ALL TABLE datalog.dispatch_rows
UNION ALL TABLE datalog.plan_rows;
