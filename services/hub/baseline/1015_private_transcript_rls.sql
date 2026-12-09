ALTER TABLE graph.meeting_capture ADD COLUMN private_owner text
    CHECK (private_owner ~ '^user:[A-Za-z0-9_-]{1,128}$');
ALTER TABLE graph.meeting_capture ADD CONSTRAINT meeting_capture_private_namespace
    CHECK (private_owner IS NOT NULL OR (NOT starts_with(external_id, 'personal:') AND lower(source) <> 'personal')) NOT VALID;
ALTER TABLE graph.meeting_ticket ADD COLUMN private_owner text
    CHECK (private_owner ~ '^user:[A-Za-z0-9_-]{1,128}$');

CREATE FUNCTION graph.meeting_reader() RETURNS text
    LANGUAGE sql STABLE SET search_path TO 'pg_catalog', 'pg_temp' AS $$
    SELECT CASE WHEN current_setting('hub.actor_kind', true) IN ('human', 'agent')
        AND current_setting('hub.actor', true) ~ '^user:[A-Za-z0-9_-]{1,128}$'
        THEN substr(current_setting('hub.actor', true), 6) END
$$;

CREATE FUNCTION graph.meeting_worker() RETURNS boolean
    LANGUAGE sql STABLE SET search_path TO 'pg_catalog', 'pg_temp' AS $$
    SELECT current_setting('hub.actor_kind', true) IS NOT DISTINCT FROM 'service:hub-meetings'
       AND current_setting('hub.actor', true) IS NOT DISTINCT FROM 'hub-meetings'
$$;

CREATE FUNCTION graph.meeting_series_access(p_account text, p_series text, p_shared_writer boolean) RETURNS boolean
    LANGUAGE sql STABLE SECURITY DEFINER SET search_path TO 'pg_catalog', 'pg_temp' AS $$
    SELECT p_account = public.instance_account() AND (graph.meeting_worker() OR EXISTS (
        SELECT FROM graph.meeting_series s WHERE (s.account, s.series) = (p_account, p_series)
          AND graph.meeting_reader() = ANY(s.readers)
          AND (NOT p_shared_writer OR (s.binding IS NOT NULL AND graph.meeting_reader() = ANY(s.importers)))
    ))
$$;

-- Registration and import resolve their shared projection before inserting its parent row.
CREATE FUNCTION graph.meeting_node_bootstrap(p_account text, p_kind text, p_key text) RETURNS boolean
    LANGUAGE sql STABLE SECURITY DEFINER SET search_path TO 'pg_catalog', 'pg_temp' AS $$
    SELECT p_account = public.instance_account() AND NOT graph.scoped()
      AND current_setting('factory.graph_owned_meeting_series', true) = 'on'
      AND CASE p_kind
          WHEN 'meeting_series' THEN graph.meeting_worker()
              AND p_key ~ '^[A-Za-z0-9_.:+-]{1,120}$' AND p_key NOT IN ('.', '..')
          WHEN 'meeting' THEN p_key ~ '^import/[A-Za-z0-9_.:+-]{1,120}/[A-Za-z0-9_.:+-]{1,120}$'
              AND split_part(p_key, '/', 2) NOT IN ('.', '..') AND split_part(p_key, '/', 3) NOT IN ('.', '..')
              AND graph.meeting_series_access(p_account, split_part(p_key, '/', 2), true)
              AND EXISTS (SELECT FROM graph.meeting_series s
                          WHERE (s.account, s.series) = (p_account, split_part(p_key, '/', 2)))
          ELSE false
      END
$$;

CREATE FUNCTION graph.meeting_capture_access(
    p_account text, p_series text, p_occurrence text, p_node bigint, p_owner text, p_write boolean
) RETURNS boolean
    LANGUAGE sql STABLE SECURITY DEFINER SET search_path TO 'pg_catalog', 'pg_temp' AS $$
    SELECT p_account = public.instance_account()
       AND (graph.meeting_series_access(p_account, p_series, p_owner IS NULL AND p_write)
           -- shortcut: remove after every supported Hub version sets the worker actor in read transactions.
           OR (NOT graph.scoped() AND p_owner IS NULL AND NOT p_write
               AND nullif(current_setting('hub.actor', true), '') IS NULL
               AND nullif(current_setting('hub.actor_kind', true), '') IS NULL
               AND current_setting('transaction_isolation') = 'repeatable read'
               AND current_setting('transaction_read_only') = 'on'))
       AND (p_owner IS NULL OR (
           graph.meeting_reader() IS NOT NULL AND p_owner = current_setting('hub.actor', true)
           AND current_setting('factory.graph_owned_meeting_series', true) IS DISTINCT FROM 'on'))
       AND (NOT graph.scoped() OR EXISTS (
           SELECT FROM graph.meeting_occurrence o
           JOIN graph.meeting_series s USING (account, series)
           JOIN graph.node sn ON (sn.account, sn.id) = (s.account, s.node_id)
           JOIN graph.node mn ON (mn.account, mn.id) = (o.account, o.node_id)
           JOIN graph.node tn ON (tn.account, tn.id) = (o.account, p_node)
           WHERE (o.account, o.series, o.occurrence) = (p_account, p_series, p_occurrence)
             AND graph.visible(sn.circle_labels) AND graph.visible(mn.circle_labels) AND graph.visible(tn.circle_labels)
           )
       )
$$;

CREATE FUNCTION graph.node_readable(p_account text, p_kind text, p_id bigint, p_key text, p_labels text[]) RETURNS boolean
    LANGUAGE sql STABLE SECURITY DEFINER SET search_path TO 'pg_catalog', 'pg_temp' AS $$
    SELECT p_account = public.instance_account() AND graph.visible(p_labels)
      AND EXISTS (SELECT FROM graph.node_kind k WHERE (k.account, k.kind) = (p_account, p_kind) AND graph.visible(k.circle_labels))
      AND (CASE p_kind
          WHEN 'meeting_series' THEN EXISTS (
              SELECT FROM graph.meeting_series s WHERE (s.account, s.node_id) = (p_account, p_id)
                AND graph.meeting_series_access(s.account, s.series, false)
          )
          WHEN 'meeting' THEN coalesce((
              SELECT graph.visible(sn.circle_labels) AND graph.meeting_series_access(o.account, o.series, false)
              FROM graph.meeting_occurrence o
              JOIN graph.meeting_series s USING (account, series)
              JOIN graph.node sn ON (sn.account, sn.id) = (s.account, s.node_id)
              WHERE (o.account, o.node_id) = (p_account, p_id)
          ), NOT starts_with(p_key, 'import/'))
          WHEN 'transcript' THEN (graph.meeting_worker() OR graph.meeting_reader() IS NOT NULL) AND EXISTS (
              SELECT FROM graph.meeting_capture c WHERE (c.account, c.node_id) = (p_account, p_id)
                AND graph.meeting_capture_access(c.account, c.series, c.occurrence, c.node_id, c.private_owner, false)
          )
          ELSE true
      END OR (p_key IS NOT NULL AND graph.meeting_node_bootstrap(p_account, p_kind, p_key)))
$$;

CREATE FUNCTION graph.node_runtime_writable(p_account text, p_kind text, p_labels text[], p_writer text) RETURNS boolean
    LANGUAGE sql STABLE SET search_path TO 'pg_catalog', 'pg_temp' AS $$
    SELECT p_account = public.instance_account() AND p_kind NOT IN ('meeting_series', 'meeting', 'transcript')
      AND graph.writable(p_labels, p_writer)
      AND EXISTS (SELECT FROM graph.node_kind k WHERE (k.account, k.kind) = (p_account, p_kind) AND graph.visible(k.circle_labels))
$$;

CREATE FUNCTION graph.edge_readable(
    p_account text, p_relation text, p_src_kind text, p_dst_kind text, p_src bigint, p_dst bigint, p_labels text[]
) RETURNS boolean
    LANGUAGE sql STABLE SET search_path TO 'pg_catalog', 'pg_temp' AS $$
    SELECT p_account = public.instance_account() AND graph.visible(p_labels)
      AND EXISTS (SELECT FROM graph.rel_shape r
                  WHERE (r.account, r.rel, r.src_kind, r.dst_kind) = (p_account, p_relation, p_src_kind, p_dst_kind)
                    AND graph.visible(r.circle_labels))
      AND EXISTS (SELECT FROM graph.node n WHERE (n.account, n.id) = (p_account, p_src))
      AND EXISTS (SELECT FROM graph.node n WHERE (n.account, n.id) = (p_account, p_dst))
$$;

CREATE FUNCTION graph.meeting_evidence_access(
    p_account text, p_series text, p_occurrence text, p_capture text, p_ticket bigint, p_write boolean
) RETURNS boolean
    LANGUAGE sql STABLE SET search_path TO 'pg_catalog', 'pg_temp' AS $$
    SELECT EXISTS (SELECT FROM graph.meeting_capture c
        WHERE (c.account, c.series, c.occurrence, c.external_id) = (p_account, p_series, p_occurrence, p_capture)
          AND (NOT p_write OR graph.meeting_capture_access(c.account, c.series, c.occurrence, c.node_id, c.private_owner, true)))
      AND (p_ticket IS NULL OR EXISTS (SELECT FROM graph.ticket t JOIN graph.node n ON (n.account, n.id) = (t.account, t.node_id)
                                    WHERE (t.account, t.ticket_seq) = (p_account, p_ticket)))
$$;

-- The capture's transcript projection is created before the capture is visible under RLS.
ALTER FUNCTION graph.link_transcript_node() SECURITY DEFINER;
REVOKE ALL ON FUNCTION graph.link_transcript_node() FROM PUBLIC;

CREATE FUNCTION graph.guard_capture_owner() RETURNS trigger
    LANGUAGE plpgsql SET search_path TO 'pg_catalog', 'pg_temp' AS $$
BEGIN
    IF NEW.private_owner IS DISTINCT FROM OLD.private_owner THEN
        RAISE EXCEPTION 'capture ownership is immutable' USING ERRCODE = 'GRDEN';
    END IF;
    RETURN NEW;
END;
$$;

CREATE TRIGGER guard_capture_owner BEFORE UPDATE ON graph.meeting_capture
FOR EACH ROW EXECUTE FUNCTION graph.guard_capture_owner();

CREATE FUNCTION graph.stamp_meeting_ticket_owner() RETURNS trigger
    LANGUAGE plpgsql SECURITY DEFINER SET search_path TO 'pg_catalog', 'pg_temp' AS $$
BEGIN
    IF TG_OP = 'UPDATE' THEN
        IF (NEW.account, NEW.series, NEW.occurrence, NEW.capture_id, NEW.private_owner)
            IS DISTINCT FROM (OLD.account, OLD.series, OLD.occurrence, OLD.capture_id, OLD.private_owner)
        THEN
            RAISE EXCEPTION 'meeting evidence ownership is immutable' USING ERRCODE = 'GRDEN';
        END IF;
        RETURN NEW;
    END IF;
    SELECT c.private_owner INTO NEW.private_owner FROM graph.meeting_capture c
    WHERE (c.account, c.series, c.occurrence, c.external_id) = (NEW.account, NEW.series, NEW.occurrence, NEW.capture_id);
    RETURN NEW;
END;
$$;

CREATE TRIGGER stamp_meeting_ticket_owner BEFORE INSERT OR UPDATE ON graph.meeting_ticket
FOR EACH ROW EXECUTE FUNCTION graph.stamp_meeting_ticket_owner();

REVOKE ALL ON FUNCTION graph.meeting_reader(), graph.meeting_worker(), graph.meeting_series_access(text, text, boolean),
    graph.meeting_capture_access(text, text, text, bigint, text, boolean), graph.node_readable(text, text, bigint, text, text[]),
    graph.node_runtime_writable(text, text, text[], text), graph.edge_readable(text, text, text, text, bigint, bigint, text[]),
    graph.meeting_evidence_access(text, text, text, text, bigint, boolean), graph.meeting_node_bootstrap(text, text, text),
    graph.guard_capture_owner(), graph.stamp_meeting_ticket_owner() FROM PUBLIC;
GRANT EXECUTE ON FUNCTION graph.meeting_worker(), graph.meeting_capture_access(text, text, text, bigint, text, boolean),
    graph.node_readable(text, text, bigint, text, text[]), graph.node_runtime_writable(text, text, text[], text),
    graph.edge_readable(text, text, text, text, bigint, bigint, text[]),
    graph.meeting_evidence_access(text, text, text, text, bigint, boolean), graph.meeting_node_bootstrap(text, text, text) TO hub;

ALTER TABLE graph.node ENABLE ROW LEVEL SECURITY;
CREATE POLICY node_read ON graph.node FOR SELECT TO hub
USING (graph.node_readable(account, kind, id, key, circle_labels));
CREATE POLICY node_create ON graph.node FOR INSERT TO hub
WITH CHECK (graph.node_runtime_writable(account, kind, circle_labels, writer_circle)
            OR graph.meeting_node_bootstrap(account, kind, key));
CREATE POLICY node_update ON graph.node FOR UPDATE TO hub
USING (graph.node_runtime_writable(account, kind, circle_labels, writer_circle)
       OR (kind = 'meeting_series' AND graph.meeting_worker() AND graph.node_readable(account, kind, id, NULL, circle_labels)))
WITH CHECK (graph.node_runtime_writable(account, kind, circle_labels, writer_circle)
            OR (kind = 'meeting_series' AND graph.meeting_worker() AND graph.node_readable(account, kind, id, NULL, circle_labels)));
CREATE POLICY node_delete ON graph.node FOR DELETE TO hub
USING (graph.node_runtime_writable(account, kind, circle_labels, writer_circle));

ALTER TABLE graph.edge ENABLE ROW LEVEL SECURITY;
CREATE POLICY edge_read ON graph.edge FOR SELECT TO hub
USING (graph.edge_readable(account, rel, src_kind, dst_kind, src, dst, circle_labels));
CREATE POLICY edge_create ON graph.edge FOR INSERT TO hub
WITH CHECK (graph.edge_readable(account, rel, src_kind, dst_kind, src, dst, circle_labels)
            AND graph.writable(circle_labels, writer_circle));
CREATE POLICY edge_update ON graph.edge FOR UPDATE TO hub
USING (graph.edge_readable(account, rel, src_kind, dst_kind, src, dst, circle_labels)
       AND graph.writable(circle_labels, writer_circle))
WITH CHECK (graph.edge_readable(account, rel, src_kind, dst_kind, src, dst, circle_labels)
            AND graph.writable(circle_labels, writer_circle));
CREATE POLICY edge_delete ON graph.edge FOR DELETE TO hub
USING (graph.edge_readable(account, rel, src_kind, dst_kind, src, dst, circle_labels)
       AND graph.writable(circle_labels, writer_circle));

-- Parent deletes would cascade to captures without applying their runtime RLS policy.
REVOKE DELETE ON graph.meeting_series, graph.meeting_occurrence FROM hub;
ALTER TABLE graph.meeting_capture ENABLE ROW LEVEL SECURITY;
CREATE POLICY capture_read ON graph.meeting_capture FOR SELECT TO hub
USING (graph.meeting_capture_access(account, series, occurrence, node_id, private_owner, false));
CREATE POLICY capture_create ON graph.meeting_capture FOR INSERT TO hub
WITH CHECK (graph.meeting_capture_access(account, series, occurrence, node_id, private_owner, true));
CREATE POLICY capture_update ON graph.meeting_capture FOR UPDATE TO hub
USING (graph.meeting_capture_access(account, series, occurrence, node_id, private_owner, true))
WITH CHECK (graph.meeting_capture_access(account, series, occurrence, node_id, private_owner, true));
CREATE POLICY capture_delete ON graph.meeting_capture FOR DELETE TO hub
USING (graph.meeting_capture_access(account, series, occurrence, node_id, private_owner, true));

ALTER TABLE graph.meeting_ticket ENABLE ROW LEVEL SECURITY;
CREATE POLICY meeting_ticket_read ON graph.meeting_ticket FOR SELECT TO hub
USING (graph.meeting_evidence_access(account, series, occurrence, capture_id, ticket_seq, false));
CREATE POLICY meeting_ticket_create ON graph.meeting_ticket FOR INSERT TO hub
WITH CHECK (graph.meeting_evidence_access(account, series, occurrence, capture_id, ticket_seq, true));
CREATE POLICY meeting_ticket_update ON graph.meeting_ticket FOR UPDATE TO hub
USING (graph.meeting_evidence_access(account, series, occurrence, capture_id, ticket_seq, true))
WITH CHECK (graph.meeting_evidence_access(account, series, occurrence, capture_id, ticket_seq, true));
CREATE POLICY meeting_ticket_delete ON graph.meeting_ticket FOR DELETE TO hub
USING (graph.meeting_evidence_access(account, series, occurrence, capture_id, ticket_seq, true));

ALTER TABLE graph.meeting_ticket_mention ENABLE ROW LEVEL SECURITY;
CREATE POLICY mention_read ON graph.meeting_ticket_mention FOR SELECT TO hub
USING (graph.meeting_evidence_access(account, series, occurrence, capture_id, ticket_seq, false));
CREATE POLICY mention_create ON graph.meeting_ticket_mention FOR INSERT TO hub
WITH CHECK (graph.meeting_evidence_access(account, series, occurrence, capture_id, ticket_seq, true));
GRANT DELETE ON graph.meeting_ticket_mention TO hub;
CREATE POLICY mention_delete ON graph.meeting_ticket_mention FOR DELETE TO hub
USING (graph.meeting_evidence_access(account, series, occurrence, capture_id, ticket_seq, true) AND EXISTS (
    SELECT FROM graph.meeting_capture c
    WHERE (c.account, c.series, c.occurrence, c.external_id) =
        (meeting_ticket_mention.account, meeting_ticket_mention.series, meeting_ticket_mention.occurrence, meeting_ticket_mention.capture_id)
      AND c.private_owner = current_setting('hub.actor', true)
));

-- Apply invoker policies to explicit edges and both projected endpoints of legacy edges.
CREATE OR REPLACE VIEW graph.edge_v WITH (security_invoker = true) AS
SELECT e.account, e.id AS edge_id, e.src, e.src_kind, e.rel, e.dst, e.dst_kind, e.state, 'edge'::text AS source
FROM graph.edge e WHERE e.valid_to IS NULL
UNION ALL
SELECT gt.account, NULL::bigint, gt.node_id, 'ticket'::text, 'in_project'::text, p.id, 'project'::text,
       'confirmed'::text, 'tickets.project'::text
FROM public.tickets t JOIN graph.ticket gt ON gt.ticket_seq = t.seq
JOIN graph.node src ON (src.account, src.id) = (gt.account, gt.node_id)
JOIN graph.node p ON (p.account, p.kind, p.key) = (gt.account, 'project', t.project)
UNION ALL
SELECT gd.account, NULL::bigint, gd.node_id, 'document'::text, l.rel, gt.node_id, 'ticket'::text,
       'confirmed'::text, 'ticket_documents'::text
FROM public.ticket_documents l JOIN graph.document gd ON (gd.repo, gd.path) = (l.repo, l.path)
JOIN graph.ticket gt ON (gt.ticket_seq, gt.account) = (l.ticket_seq, gd.account)
JOIN graph.node src ON (src.account, src.id) = (gd.account, gd.node_id)
JOIN graph.node dst ON (dst.account, dst.id) = (gt.account, gt.node_id)
WHERE l.valid_to IS NULL;
