-- Occurrence records keep the parent ACL. Installation-defined writable kinds
-- may opt into the same scope as the existing meeting item and material kinds.
CREATE FUNCTION graph.node_parent_writable_kind(p_account text, p_kind text) RETURNS boolean
    LANGUAGE sql STABLE SET search_path TO 'pg_catalog', 'pg_temp' AS $$
    SELECT p_account = public.instance_account() AND NOT graph.scoped()
      AND p_kind <> 'handoff'
      AND (p_kind IN ('meeting_action', 'meeting_decision', 'meeting_proposal', 'document') OR EXISTS (
          SELECT FROM graph.node_write_policy w WHERE (w.account, w.kind) = (p_account, p_kind)
      ))
$$;

REVOKE ALL ON FUNCTION graph.node_parent_writable_kind(text, text) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION graph.node_parent_writable_kind(text, text) TO hub;

ALTER TABLE graph.node DROP CONSTRAINT node_meeting_child_kind;
ALTER POLICY meeting_child_create ON graph.node WITH CHECK (
    CASE WHEN meeting_parent_id IS NULL THEN kind NOT IN ('meeting_action', 'meeting_decision', 'meeting_proposal')
        ELSE graph.node_parent_writable_kind(account, kind) AND graph.meeting_knowledge_writable(account, meeting_parent_id)
    END
);
