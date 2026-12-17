-- Check the endpoints of an edge with one statement instead of two full passes of the node row policies.
--
-- graph.edge_readable() ran as the caller. Its lookups of graph.rel_shape and of both endpoint nodes applied the row
-- policies of those tables, so every edge row ran the node_kind check of its source and target kind twice and called
-- graph.node_readable() once per endpoint. Reading a few thousand edges took more than a second.
--
-- The function now runs as the owner and applies the same conditions itself:
-- - the rel_shape_scope policy: the account, the labels of the shape and graph.node_kind_visible() of both kinds;
-- - the node read policies (node_read, meeting_child_read, work_node_read, jira_node_read) on each endpoint row.
--   The foreign keys (account, src, src_kind) and (account, dst, dst_kind) make the kind of an endpoint row equal to
--   the edge kind, so node_read reduces to graph.fact_visible() for kinds without a special case: the account and the
--   node kind are already checked above. Kinds with a special case still call graph.node_readable().
-- services/hub/tests/edge_endpoint_visible.sql compares the result with the caller-side check under the row policies
-- and fails when a node, node_kind or rel_shape read policy changes (name or body), so this function changes with them.
CREATE OR REPLACE FUNCTION graph.edge_readable(
    p_account text, p_relation text, p_src_kind text, p_dst_kind text, p_src bigint, p_dst bigint, p_labels text[]
) RETURNS boolean LANGUAGE sql STABLE SECURITY DEFINER SET search_path TO 'pg_catalog', 'pg_temp' AS $$
    SELECT p_account = public.instance_account() AND graph.fact_visible(p_labels)
      AND graph.node_kind_visible(p_account, p_src_kind) AND graph.node_kind_visible(p_account, p_dst_kind)
      AND EXISTS (SELECT FROM graph.rel_shape r
                  WHERE (r.account, r.rel, r.src_kind, r.dst_kind) = (p_account, p_relation, p_src_kind, p_dst_kind)
                    AND graph.visible(r.circle_labels))
      AND (SELECT count(*) FROM graph.node n
           WHERE n.account = p_account AND (n.id, n.kind) IN ((p_src, p_src_kind), (p_dst, p_dst_kind))
             AND CASE WHEN n.kind IN ('meeting_series', 'meeting', 'transcript')
                      THEN graph.node_readable(n.account, n.kind, n.id, n.key, n.circle_labels)
                      ELSE graph.fact_visible(n.circle_labels) END
             AND (n.meeting_parent_id IS NULL OR graph.meeting_knowledge_readable(n.account, n.meeting_parent_id))
             AND (n.work_owner IS NULL
                  OR (n.work_owner = graph.work_principal() AND graph.work_ticket_readable(n.account, n.work_ticket)))
             AND CASE n.kind
                 WHEN 'jira_board' THEN graph.jira_sprint_ingest() OR graph.jira_sprint_reader(
                     n.account, split_part(n.key, '/', 1), split_part(n.key, '/', 2)::bigint, NULL, NULL)
                 WHEN 'jira_sprint' THEN graph.jira_sprint_ingest() OR graph.jira_sprint_reader(
                     n.account, split_part(n.key, '/', 1), NULL, split_part(n.key, '/', 2)::bigint, NULL)
                 ELSE true END) = 2
$$;

-- Compute the scope labels once instead of twice per call.
CREATE OR REPLACE FUNCTION graph.visible(labels text[]) RETURNS boolean
    LANGUAGE sql STABLE SECURITY DEFINER SET search_path TO 'pg_catalog', 'pg_temp' AS $$
    SELECT cardinality(s) > 0 AND s <@ graph.visible_circles() FROM graph.scope_labels(labels) s
$$;
