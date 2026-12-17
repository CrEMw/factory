-- Check the node kinds of a relation shape with one primary key lookup instead of a scan of all node kinds.
--
-- graph.edge_readable() runs as the caller, so its lookup of graph.rel_shape applies the rel_shape_scope policy for
-- every edge row. That policy checked both node kinds with EXISTS subqueries under the node_kind_scope policy. The
-- planner turned each of them into a hashed subplan that scans every node kind and calls graph.visible() for each one.
-- One edge row cost about 80 graph.visible() calls, so a list of a few thousand edges took seconds.
--
-- graph.node_kind_visible() returns the same answer as the node_kind_scope policy for one kind. It runs as the owner,
-- so it reads the row by its key and applies the policy conditions itself, like graph.node_readable().
CREATE FUNCTION graph.node_kind_visible(p_account text, p_kind text) RETURNS boolean
    LANGUAGE sql STABLE SECURITY DEFINER SET search_path TO 'pg_catalog', 'pg_temp' AS $$
    SELECT p_account = public.instance_account()
      AND EXISTS (SELECT FROM graph.node_kind k WHERE (k.account, k.kind) = (p_account, p_kind) AND graph.visible(k.circle_labels))
$$;
REVOKE ALL ON FUNCTION graph.node_kind_visible(text, text) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION graph.node_kind_visible(text, text) TO hub;

ALTER POLICY rel_shape_scope ON graph.rel_shape
USING (account = public.instance_account() AND graph.visible(circle_labels)
    AND graph.node_kind_visible(account, src_kind) AND graph.node_kind_visible(account, dst_kind));
