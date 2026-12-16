-- Opt-in adoption. Source-managed predicates cannot be extended by a circle writer.
ALTER TABLE datalog.predicate ADD COLUMN managed boolean NOT NULL DEFAULT false;
CREATE POLICY native_only ON datalog.predicate AS RESTRICTIVE FOR INSERT TO hub WITH CHECK (NOT managed);
CREATE POLICY native_only ON datalog.clause AS RESTRICTIVE FOR INSERT TO hub WITH CHECK (
    predicate IN (SELECT id FROM datalog.predicate WHERE NOT managed)
);
CREATE POLICY native_only ON datalog.fact AS RESTRICTIVE FOR INSERT TO hub WITH CHECK (
    predicate IN (SELECT id FROM datalog.predicate WHERE NOT managed)
);
CREATE POLICY native_only_delete ON datalog.fact AS RESTRICTIVE FOR DELETE TO hub USING (
    predicate IN (SELECT id FROM datalog.predicate WHERE NOT managed)
);

-- Run the same projection as the importing owner and as each reader. NULL scope
-- is unclassified, never an implicit grant to every member of the home circle.
CREATE VIEW datalog.graph_input WITH (security_invoker = true) AS
WITH nodes AS MATERIALIZED (
    SELECT n.id, n.account, n.kind, n.writer_circle, n.scope_id, datalog.public_id(n.scope_id) AS ref,
           graph.canonical_edge_labels(n.circle_labels || n.writer_circle) AS labels,
           coalesce(n.work_owner,c.private_owner) AS owner
    FROM graph.node n LEFT JOIN graph.meeting_capture c ON (n.account,n.id)=(c.account,c.node_id)
    WHERE n.account=public.instance_account() AND n.retired_at IS NULL
      AND cardinality(n.circle_labels)>0 AND n.writer_circle IS NOT NULL
      AND (n.kind <> 'transcript' OR c.node_id IS NOT NULL)
), captures AS MATERIALIZED (
    SELECT m.ref AS meeting,t.ref AS part,c.series,c.occurrence,c.external_id,c.source,c.segments,
           graph.canonical_edge_labels(s.labels || m.labels || t.labels) AS labels,
           t.writer_circle,t.owner,'legacy:graph:capture:' || t.scope_id AS src
    FROM graph.meeting_capture c
    JOIN graph.meeting_occurrence o USING (account,series,occurrence)
    JOIN graph.meeting_series r USING (account,series)
    JOIN nodes s ON s.id=r.node_id JOIN nodes m ON m.id=o.node_id JOIN nodes t ON t.id=c.node_id
    WHERE c.account=public.instance_account()
)
SELECT f.name,f.args,n.labels,n.writer_circle,n.owner AS private_owner,
       'legacy:graph:node:' || n.scope_id AS source_key
FROM nodes n CROSS JOIN LATERAL (VALUES
    ('hub_node',jsonb_build_array(n.ref)),
    ('hub_kind',jsonb_build_array(n.ref,n.kind))
) f(name,args)
UNION ALL
SELECT 'hub_edge',jsonb_build_array(datalog.public_id(e.scope_id),a.ref,e.rel,b.ref),
       graph.canonical_edge_labels(e.circle_labels || e.writer_circle || a.labels || b.labels),
       e.writer_circle,coalesce(a.owner,b.owner),'legacy:graph:edge:' || e.scope_id
FROM graph.edge e JOIN nodes a ON a.id=e.src JOIN nodes b ON b.id=e.dst
WHERE e.account=public.instance_account() AND e.state='confirmed' AND e.valid_to IS NULL
  AND cardinality(e.circle_labels)>0 AND e.writer_circle IS NOT NULL
  AND (a.owner IS NULL OR b.owner IS NULL OR a.owner=b.owner)
UNION ALL
SELECT 'hub_status',jsonb_build_array(n.ref,t.status),n.labels,n.writer_circle,n.owner,
       'legacy:graph:ticket:' || n.scope_id
FROM nodes n JOIN graph.ticket g ON g.node_id=n.id JOIN public.tickets t ON t.seq=g.ticket_seq
UNION ALL
SELECT 'hub_capture',jsonb_build_array(meeting,part,source,external_id),labels,writer_circle,owner,src
FROM captures
UNION ALL
SELECT 'hub_segment',jsonb_build_array(part,idx-1,cue->'start_ms',cue->'end_ms'),labels,writer_circle,owner,src
FROM captures CROSS JOIN LATERAL jsonb_array_elements(segments) WITH ORDINALITY AS segment(cue,idx)
UNION ALL
SELECT 'hub_evidence',jsonb_build_array(n.ref,c.part,e.segment_index,e.relation),
       graph.canonical_edge_labels(c.labels || n.labels),c.writer_circle,c.owner,c.src
FROM captures c JOIN graph.meeting_ticket e ON (e.series,e.occurrence,e.capture_id)=(c.series,c.occurrence,c.external_id)
JOIN graph.ticket g ON (g.account,g.ticket_seq)=(e.account,e.ticket_seq) JOIN nodes n ON n.id=g.node_id
WHERE e.account=public.instance_account() AND e.segment_index >= 0 AND e.segment_index < jsonb_array_length(c.segments);

-- Compare the complete tuple, not just its UUID. A changed value or revoked
-- source access hides old data and old journal payloads before the next refresh.
CREATE VIEW datalog.graph_rows WITH (security_invoker = true) AS
SELECT p.id AS predicate,i.args,i.labels AS circle_labels,i.writer_circle,i.private_owner,i.source_key
FROM datalog.graph_input i JOIN datalog.predicate p ON p.name=i.name AND p.managed;
REVOKE ALL ON datalog.graph_input,datalog.graph_rows FROM PUBLIC,hub_web;
GRANT SELECT ON datalog.graph_input,datalog.graph_rows TO hub;

ALTER POLICY audience ON datalog.fact USING (
    datalog.visible(circle_labels,private_owner) AND predicate IN (SELECT id FROM datalog.predicate)
    AND CASE WHEN starts_with(source_key,'legacy:graph:') THEN
        (predicate,args,circle_labels,writer_circle,coalesce(private_owner,''),source_key) IN
        (SELECT predicate,args,circle_labels,writer_circle,coalesce(private_owner,''),source_key FROM datalog.graph_rows)
    ELSE datalog.source_visible(source_key,private_owner) END
);
ALTER POLICY read ON datalog.event USING (
    datalog.visible(circle_labels,private_owner) AND predicate IN (SELECT id FROM datalog.predicate)
    AND CASE WHEN starts_with(source_key,'legacy:graph:') THEN
        (predicate,payload,circle_labels,coalesce(private_owner,''),source_key) IN
        (SELECT predicate,args,circle_labels,coalesce(private_owner,''),source_key FROM datalog.graph_rows)
    ELSE datalog.source_visible(source_key,private_owner) END
);

-- A policy operator can classify an imported link once. Only the delivery
-- importer can change its source evidence or lifecycle.
CREATE OR REPLACE FUNCTION graph.delivery_edge_guard() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path TO 'pg_catalog', 'pg_temp'
    AS $$
BEGIN
    IF (NEW.src_kind, NEW.rel, NEW.dst_kind) = ('repository', 'in_project', 'project') THEN
        RETURN NEW;
    END IF;
    IF TG_OP = 'UPDATE' AND OLD.circle_labels IS NULL AND OLD.writer_circle IS NULL
        AND NEW.circle_labels IS NOT NULL AND NEW.writer_circle IS NOT NULL
        AND (to_jsonb(NEW) - ARRAY['circle_labels','writer_circle']) =
            (to_jsonb(OLD) - ARRAY['circle_labels','writer_circle'])
        AND graph.policy_classification_allowed('edge',NEW.account,NEW.id,NEW.circle_labels,NEW.writer_circle)
    THEN
        RETURN NEW;
    END IF;
    IF current_setting('hub.actor_kind', true) IS DISTINCT FROM 'seed'
        OR current_setting('hub.actor', true) IS DISTINCT FROM 'seed:delivery' THEN
        RAISE EXCEPTION 'delivery_seed_required' USING ERRCODE = 'GRDEL';
    END IF;
    RETURN NEW;
END;
$$;
