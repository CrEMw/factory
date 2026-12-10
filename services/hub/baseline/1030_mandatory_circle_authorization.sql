-- Circle filtering is an invariant, including when an older Hub reads this database.
CREATE OR REPLACE FUNCTION graph.scoped() RETURNS boolean
    LANGUAGE sql STABLE SECURITY DEFINER SET search_path TO 'pg_catalog', 'pg_temp' AS $$
    SELECT true
$$;

CREATE FUNCTION graph.scope_ready() RETURNS boolean
    LANGUAGE sql STABLE SECURITY DEFINER SET search_path TO 'pg_catalog', 'pg_temp' AS $$
    WITH RECURSIVE reachable(id) AS (
        SELECT id FROM graph.circle WHERE home
        UNION
        SELECT p.child FROM graph.circle_parent p JOIN reachable r ON r.id = p.parent
    )
    SELECT (SELECT count(*) FROM graph.circle WHERE home) = 1
      AND NOT EXISTS (SELECT FROM graph.circle c WHERE NOT EXISTS (SELECT FROM reachable r WHERE r.id = c.id))
$$;
REVOKE ALL ON FUNCTION graph.scope_ready() FROM PUBLIC;
GRANT EXECUTE ON FUNCTION graph.scope_ready() TO hub;

CREATE OR REPLACE FUNCTION graph.visible_circles() RETURNS text[]
    LANGUAGE sql STABLE SECURITY DEFINER SET search_path TO 'pg_catalog', 'pg_temp' AS $$
    SELECT CASE WHEN graph.scope_ready() THEN graph.circle_ancestors(ARRAY(
        SELECT m.circle FROM graph.circle_member m
        WHERE m.principal = current_setting('hub.actor', true)
          AND (current_setting('hub.actor_kind', true) = 'human'
               OR (current_setting('hub.actor_kind', true) = 'agent' AND m.agent_read))
    )) ELSE ARRAY[]::text[] END
$$;

-- NULL keeps its installation-wide meaning for catalog declarations only.
CREATE OR REPLACE FUNCTION graph.visible(labels text[]) RETURNS boolean
    LANGUAGE sql STABLE SECURITY DEFINER SET search_path TO 'pg_catalog', 'pg_temp' AS $$
    SELECT cardinality(graph.scope_labels(labels)) > 0 AND graph.scope_labels(labels) <@ graph.visible_circles()
$$;

CREATE FUNCTION graph.fact_visible(labels text[]) RETURNS boolean
    LANGUAGE sql STABLE SET search_path TO 'pg_catalog', 'pg_temp' AS $$
    SELECT labels IS NOT NULL AND graph.visible(labels)
$$;
REVOKE ALL ON FUNCTION graph.fact_visible(text[]) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION graph.fact_visible(text[]) TO hub;

CREATE OR REPLACE FUNCTION graph.writable(labels text[], writer text) RETURNS boolean
    LANGUAGE sql STABLE SECURITY DEFINER SET search_path TO 'pg_catalog', 'pg_temp' AS $$
    SELECT current_setting('hub.actor_kind', true) IS NOT DISTINCT FROM 'human'
      AND graph.visible(labels)
      AND EXISTS (SELECT FROM graph.circle_member m
                  WHERE m.principal = current_setting('hub.actor', true)
                    AND m.circle = graph.scope_writer(writer) AND m.can_write)
$$;

CREATE OR REPLACE FUNCTION graph.node_readable(p_account text, p_kind text, p_id bigint, p_key text, p_labels text[])
    RETURNS boolean LANGUAGE sql STABLE SECURITY DEFINER SET search_path TO 'pg_catalog', 'pg_temp' AS $$
    SELECT p_account = public.instance_account() AND graph.fact_visible(p_labels)
      AND EXISTS (SELECT FROM graph.node_kind k WHERE (k.account, k.kind) = (p_account, p_kind) AND graph.visible(k.circle_labels))
      AND CASE p_kind
          WHEN 'meeting_series' THEN EXISTS (
              SELECT FROM graph.meeting_series s WHERE (s.account, s.node_id) = (p_account, p_id)
                AND graph.meeting_series_access(s.account, s.series, false)
          )
          WHEN 'meeting' THEN coalesce((
              SELECT graph.fact_visible(sn.circle_labels) AND graph.meeting_series_access(o.account, o.series, false)
              FROM graph.meeting_occurrence o
              JOIN graph.meeting_series s USING (account, series)
              JOIN graph.node sn ON (sn.account, sn.id) = (s.account, s.node_id)
              WHERE (o.account, o.node_id) = (p_account, p_id)
          ), NOT starts_with(p_key, 'import/'))
          WHEN 'transcript' THEN graph.meeting_reader() IS NOT NULL AND EXISTS (
              SELECT FROM graph.meeting_capture c WHERE (c.account, c.node_id) = (p_account, p_id)
                AND graph.meeting_capture_access(c.account, c.series, c.occurrence, c.node_id, c.private_owner, false)
          )
          ELSE true
      END
$$;

CREATE OR REPLACE FUNCTION graph.node_runtime_writable(p_account text, p_kind text, p_labels text[], p_writer text)
    RETURNS boolean LANGUAGE sql STABLE SET search_path TO 'pg_catalog', 'pg_temp' AS $$
    SELECT p_account = public.instance_account() AND p_kind NOT IN ('meeting_series', 'meeting', 'transcript')
      AND p_labels IS NOT NULL AND p_writer IS NOT NULL AND graph.writable(p_labels, p_writer)
      AND EXISTS (SELECT FROM graph.node_kind k WHERE (k.account, k.kind) = (p_account, p_kind) AND graph.visible(k.circle_labels))
$$;

-- The invoker sees both endpoints through every node policy, including source ownership.
CREATE OR REPLACE FUNCTION graph.edge_readable(
    p_account text, p_relation text, p_src_kind text, p_dst_kind text, p_src bigint, p_dst bigint, p_labels text[]
) RETURNS boolean LANGUAGE sql STABLE SET search_path TO 'pg_catalog', 'pg_temp' AS $$
    SELECT p_account = public.instance_account() AND graph.fact_visible(p_labels)
      AND EXISTS (SELECT FROM graph.rel_shape r
                  WHERE (r.account, r.rel, r.src_kind, r.dst_kind) = (p_account, p_relation, p_src_kind, p_dst_kind)
                    AND graph.visible(r.circle_labels))
      AND EXISTS (SELECT FROM graph.node n WHERE (n.account, n.id) = (p_account, p_src))
      AND EXISTS (SELECT FROM graph.node n WHERE (n.account, n.id) = (p_account, p_dst))
$$;

ALTER POLICY edge_create ON graph.edge WITH CHECK (
    writer_circle IS NOT NULL AND graph.edge_readable(account, rel, src_kind, dst_kind, src, dst, circle_labels)
    AND graph.writable(circle_labels, writer_circle)
);
ALTER POLICY edge_update ON graph.edge USING (
    writer_circle IS NOT NULL AND graph.edge_readable(account, rel, src_kind, dst_kind, src, dst, circle_labels)
    AND graph.writable(circle_labels, writer_circle)
) WITH CHECK (
    writer_circle IS NOT NULL AND graph.edge_readable(account, rel, src_kind, dst_kind, src, dst, circle_labels)
    AND graph.writable(circle_labels, writer_circle)
);

CREATE OR REPLACE FUNCTION graph.meeting_capture_access(
    p_account text, p_series text, p_occurrence text, p_node bigint, p_owner text, p_write boolean
) RETURNS boolean LANGUAGE sql STABLE SECURITY DEFINER SET search_path TO 'pg_catalog', 'pg_temp' AS $$
    SELECT p_account = public.instance_account()
      AND graph.meeting_series_access(p_account, p_series, p_owner IS NULL AND p_write)
      AND (p_owner IS NULL OR (
          graph.meeting_reader() IS NOT NULL AND p_owner = current_setting('hub.actor', true)
          AND current_setting('factory.graph_owned_meeting_series', true) IS DISTINCT FROM 'on'))
      AND EXISTS (
          SELECT FROM graph.meeting_occurrence o
          JOIN graph.meeting_series s USING (account, series)
          JOIN graph.node sn ON (sn.account, sn.id) = (s.account, s.node_id)
          JOIN graph.node mn ON (mn.account, mn.id) = (o.account, o.node_id)
          JOIN graph.node tn ON (tn.account, tn.id) = (o.account, p_node)
          WHERE (o.account, o.series, o.occurrence) = (p_account, p_series, p_occurrence)
            AND graph.fact_visible(sn.circle_labels) AND graph.fact_visible(mn.circle_labels)
            AND graph.fact_visible(tn.circle_labels)
            AND (NOT p_write OR (tn.writer_circle IS NOT NULL AND graph.writable(tn.circle_labels, tn.writer_circle)))
      )
$$;

CREATE FUNCTION graph.canonical_edge_labels(labels text[]) RETURNS text[]
    LANGUAGE sql IMMUTABLE STRICT SET search_path TO 'pg_catalog', 'pg_temp' AS $$
    SELECT ARRAY(SELECT DISTINCT value COLLATE "C" FROM unnest(labels) scope(value) ORDER BY value COLLATE "C")
$$;
REVOKE ALL ON FUNCTION graph.canonical_edge_labels(text[]) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION graph.canonical_edge_labels(text[]) TO hub;

CREATE FUNCTION graph.edge_audience(p_account text, p_src bigint, p_rel text, p_dst bigint,
                                    p_src_kind text, p_dst_kind text) RETURNS text[]
    LANGUAGE sql STABLE SET search_path TO 'pg_catalog', 'pg_temp' AS $$
    SELECT graph.canonical_edge_labels(s.circle_labels || d.circle_labels || graph.scope_labels(r.circle_labels))
    FROM graph.rel_shape r
    JOIN graph.node s ON (s.account, s.kind, s.id) = (r.account, r.src_kind, p_src)
    JOIN graph.node d ON (d.account, d.kind, d.id) = (r.account, r.dst_kind, p_dst)
    WHERE (r.account, r.rel, r.src_kind, r.dst_kind) = (p_account, p_rel, p_src_kind, p_dst_kind)
      AND s.circle_labels IS NOT NULL AND d.circle_labels IS NOT NULL
$$;
REVOKE ALL ON FUNCTION graph.edge_audience(text, bigint, text, bigint, text, text) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION graph.edge_audience(text, bigint, text, bigint, text, text) TO hub;

-- A write must not distinguish the presence of a tighter edge with the same endpoints.
DROP INDEX graph.edge_live_unique;
CREATE UNIQUE INDEX edge_live_unique ON graph.edge (account, src, rel, dst, (graph.canonical_edge_labels(circle_labels)))
    NULLS NOT DISTINCT WHERE valid_to IS NULL;

-- The owner may label existing facts in place once. Leaving a fact unclassified keeps it out of the data plane.
CREATE FUNCTION graph.policy_classification_allowed(p_kind text, p_account text, p_id bigint, p_labels text[], p_writer text)
    RETURNS boolean LANGUAGE sql STABLE SET search_path TO 'pg_catalog', 'pg_temp' AS $$
    SELECT false
$$;
REVOKE ALL ON FUNCTION graph.policy_classification_allowed(text, text, bigint, text[], text) FROM PUBLIC, hub, hub_web;

CREATE OR REPLACE FUNCTION graph.check_fact_scope() RETURNS trigger
    LANGUAGE plpgsql SECURITY DEFINER SET search_path TO 'pg_catalog', 'pg_temp' AS $$
DECLARE
    labels text[];
    writer text;
    src_labels text[];
    dst_labels text[];
    src_writer text;
    dst_writer text;
    global_edge boolean;
    root text := graph.scope_writer(NULL);
    native_definition boolean := false;
    fact boolean := TG_TABLE_NAME IN ('node', 'edge');
    app_write boolean := session_user = 'hub' OR current_setting('role', true) = 'hub';
    classify boolean := false;
BEGIN
    IF root IS NULL THEN
        IF NEW.circle_labels IS NOT NULL OR NEW.writer_circle IS NOT NULL OR (fact AND app_write) THEN
            RAISE EXCEPTION 'a home circle is required' USING ERRCODE = 'GRCIR';
        END IF;
        RETURN NEW;
    END IF;

    IF fact AND TG_OP = 'UPDATE' THEN
        IF (NEW.circle_labels, NEW.writer_circle, NEW.scope_id)
            IS DISTINCT FROM (OLD.circle_labels, OLD.writer_circle, OLD.scope_id)
        THEN
            IF app_write AND graph.policy_classification_allowed(
                TG_TABLE_NAME, NEW.account, NEW.id, NEW.circle_labels, NEW.writer_circle
            ) THEN
                app_write := false;
            END IF;
            IF app_write OR NEW.scope_id IS DISTINCT FROM OLD.scope_id OR OLD.writer_circle IS NOT NULL
                OR NEW.circle_labels IS NULL OR NEW.writer_circle IS NULL
                OR (OLD.circle_labels IS NOT NULL AND OLD.circle_labels IS DISTINCT FROM NEW.circle_labels)
            THEN
                RAISE EXCEPTION 'fact scope is immutable' USING ERRCODE = 'GRCIR';
            END IF;
            classify := true;
        END IF;
    END IF;

    IF TG_TABLE_NAME = 'node' THEN
        SELECT k.circle_labels, k.writer_circle INTO labels, writer
        FROM graph.node_kind k WHERE (k.account, k.kind) = (NEW.account, NEW.kind);
        IF TG_OP = 'INSERT' THEN
            NEW.circle_labels := coalesce(NEW.circle_labels, labels);
            NEW.writer_circle := coalesce(NEW.writer_circle, writer);
        END IF;
    ELSIF TG_TABLE_NAME = 'edge' THEN
        SELECT s.acyclic OR s.single, s.circle_labels, s.writer_circle INTO global_edge, labels, writer
        FROM graph.rel_shape s WHERE (s.account, s.rel, s.src_kind, s.dst_kind) =
            (NEW.account, NEW.rel, NEW.src_kind, NEW.dst_kind);
        IF app_write AND (global_edge OR NEW.rel IN ('assigned_to', 'part_of', 'duplicates', 'component_of')) THEN
            RAISE EXCEPTION 'fact is not writable' USING ERRCODE = 'GRDEN';
        END IF;
        SELECT n.circle_labels, n.writer_circle INTO src_labels, src_writer
        FROM graph.node n WHERE (n.account, n.id) = (NEW.account, NEW.src);
        SELECT n.circle_labels, n.writer_circle INTO dst_labels, dst_writer
        FROM graph.node n WHERE (n.account, n.id) = (NEW.account, NEW.dst);
        IF src_labels IS NULL OR dst_labels IS NULL THEN
            IF app_write OR NEW.circle_labels IS NOT NULL OR NEW.writer_circle IS NOT NULL THEN
                RAISE EXCEPTION 'both edge endpoints require classification' USING ERRCODE = 'GRCIR';
            END IF;
            RETURN NEW;
        END IF;
        IF TG_OP = 'INSERT' OR classify THEN
            labels := graph.edge_audience(NEW.account, NEW.src, NEW.rel, NEW.dst, NEW.src_kind, NEW.dst_kind);
            IF NEW.circle_labels IS NOT NULL AND (NOT NEW.circle_labels @> labels
                OR (app_write AND NOT NEW.circle_labels <@ labels)) THEN
                RAISE EXCEPTION 'edge scope must match its endpoints and type' USING ERRCODE = 'GRCIR';
            END IF;
            NEW.circle_labels := coalesce(NEW.circle_labels, labels);
            NEW.writer_circle := coalesce(NEW.writer_circle, writer,
                CASE WHEN src_writer = dst_writer THEN src_writer ELSE root END);
        END IF;
    ELSIF TG_TABLE_NAME = 'node_kind' THEN
        SELECT EXISTS (SELECT FROM graph.node_kind WHERE account = 'template' AND kind = NEW.kind)
        INTO native_definition;
    ELSIF TG_TABLE_NAME = 'rel_shape' THEN
        SELECT EXISTS (SELECT FROM graph.rel_shape WHERE account = 'template'
            AND (rel, src_kind, dst_kind) = (NEW.rel, NEW.src_kind, NEW.dst_kind)) INTO native_definition;
    ELSIF TG_TABLE_NAME = 'property_definition' THEN
        IF NEW.node_kind IS NOT NULL THEN
            SELECT k.circle_labels, k.writer_circle INTO labels, writer
            FROM graph.node_kind k WHERE (k.account, k.kind) = (NEW.account, NEW.node_kind);
        ELSE
            SELECT s.circle_labels, s.writer_circle INTO labels, writer
            FROM graph.rel_shape s WHERE (s.account, s.rel, s.src_kind, s.dst_kind) =
                (NEW.account, NEW.rel, NEW.src_kind, NEW.dst_kind);
        END IF;
        NEW.circle_labels := coalesce(NEW.circle_labels, labels);
        NEW.writer_circle := coalesce(NEW.writer_circle, writer);
        native_definition := NEW.descriptor ->> 'storage' = 'native';
    END IF;

    IF fact AND (NEW.circle_labels IS NULL OR NEW.writer_circle IS NULL) THEN
        IF app_write THEN
            RAISE EXCEPTION 'fact requires a classification and a writer circle' USING ERRCODE = 'GRCIR';
        END IF;
        IF NEW.circle_labels IS NULL AND NEW.writer_circle IS NOT NULL THEN
            RAISE EXCEPTION 'fact writer requires a classification' USING ERRCODE = 'GRCIR';
        END IF;
    END IF;

    IF cardinality(graph.scope_labels(NEW.circle_labels)) = 0
        OR EXISTS (
            SELECT FROM unnest(graph.scope_labels(NEW.circle_labels)) scope(id)
            WHERE scope.id IS NULL OR NOT EXISTS (SELECT FROM graph.circle c WHERE c.id = scope.id)
               OR NOT (root = ANY(graph.circle_ancestors(ARRAY[scope.id])))
        )
        OR NOT graph.label_covers(NEW.circle_labels, labels)
        OR NOT graph.label_covers(NEW.circle_labels, ARRAY[graph.scope_writer(NEW.writer_circle)])
        OR (native_definition AND (NOT graph.label_covers(NULL, NEW.circle_labels)
                                    OR graph.scope_writer(NEW.writer_circle) <> root))
    THEN
        RAISE EXCEPTION 'invalid fact scope' USING ERRCODE = 'GRCIR';
    END IF;

    IF fact AND app_write AND NOT graph.writable(NEW.circle_labels, NEW.writer_circle) THEN
        RAISE EXCEPTION 'fact is not writable' USING ERRCODE = 'GRDEN';
    END IF;
    RETURN NEW;
END
$$;

-- Typed graph fields read native payloads through the same fact policies as the graph.
ALTER TABLE graph.node_kind ENABLE ROW LEVEL SECURITY;
CREATE POLICY node_kind_scope ON graph.node_kind FOR SELECT TO hub
USING (account = public.instance_account() AND graph.visible(circle_labels));

ALTER TABLE graph.rel_shape ENABLE ROW LEVEL SECURITY;
CREATE POLICY rel_shape_scope ON graph.rel_shape FOR SELECT TO hub
USING (account = public.instance_account() AND graph.visible(circle_labels)
    AND EXISTS (SELECT FROM graph.node_kind n WHERE (n.account, n.kind) = (rel_shape.account, rel_shape.src_kind))
    AND EXISTS (SELECT FROM graph.node_kind n WHERE (n.account, n.kind) = (rel_shape.account, rel_shape.dst_kind)));

ALTER TABLE graph.property_definition ENABLE ROW LEVEL SECURITY;
CREATE POLICY property_definition_scope ON graph.property_definition FOR SELECT TO hub
USING (account = public.instance_account() AND graph.visible(circle_labels) AND CASE WHEN node_kind IS NOT NULL THEN
    EXISTS (SELECT FROM graph.node_kind n WHERE (n.account, n.kind) = (property_definition.account, property_definition.node_kind))
ELSE EXISTS (SELECT FROM graph.rel_shape r WHERE (r.account, r.rel, r.src_kind, r.dst_kind) =
    (property_definition.account, property_definition.rel, property_definition.src_kind, property_definition.dst_kind)) END);

ALTER TABLE graph.node_write_policy ENABLE ROW LEVEL SECURITY;
CREATE POLICY node_write_policy_scope ON graph.node_write_policy FOR SELECT TO hub
USING (EXISTS (SELECT FROM graph.node_kind n WHERE (n.account, n.kind) = (node_write_policy.account, node_write_policy.kind)));

ALTER TABLE graph.ticket ENABLE ROW LEVEL SECURITY;
CREATE POLICY ticket_projection_scope ON graph.ticket FOR SELECT TO hub
USING (EXISTS (SELECT FROM graph.node n WHERE (n.account, n.id) = (ticket.account, ticket.node_id)));

ALTER TABLE graph.person ENABLE ROW LEVEL SECURITY;
CREATE POLICY person_projection_scope ON graph.person FOR SELECT TO hub
USING (EXISTS (SELECT FROM graph.node n WHERE (n.account, n.id) = (person.account, person.node_id)));

ALTER TABLE graph.component ENABLE ROW LEVEL SECURITY;
CREATE POLICY component_projection_scope ON graph.component FOR SELECT TO hub
USING (EXISTS (SELECT FROM graph.node n WHERE (n.account, n.id) = (component.account, component.node_id)));

ALTER TABLE graph.document ENABLE ROW LEVEL SECURITY;
CREATE POLICY document_projection_scope ON graph.document FOR SELECT TO hub
USING (EXISTS (SELECT FROM graph.node n WHERE (n.account, n.id) = (document.account, document.node_id)));

ALTER TABLE graph.person_login ENABLE ROW LEVEL SECURITY;
CREATE POLICY person_login_scope ON graph.person_login FOR SELECT TO hub
USING ('user:' || user_id = current_setting('hub.actor', true)
    AND EXISTS (SELECT FROM graph.person p WHERE (p.account, p.handle) = (person_login.account, person_login.handle)));

CREATE FUNCTION graph.ticket_visible(p_ticket bigint) RETURNS boolean
    LANGUAGE sql STABLE SET search_path TO 'pg_catalog', 'pg_temp' AS $$
    SELECT EXISTS (SELECT FROM graph.ticket t WHERE (t.account, t.ticket_seq) = (public.instance_account(), p_ticket))
$$;
REVOKE ALL ON FUNCTION graph.ticket_visible(bigint) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION graph.ticket_visible(bigint) TO hub;

ALTER TABLE public.tickets ENABLE ROW LEVEL SECURITY;
CREATE POLICY ticket_scope ON public.tickets FOR SELECT TO hub USING (graph.ticket_visible(seq));

ALTER TABLE public.documents ENABLE ROW LEVEL SECURITY;
CREATE POLICY document_scope ON public.documents FOR SELECT TO hub
USING (EXISTS (SELECT FROM graph.document d WHERE (d.account, d.repo, d.path) =
    (public.instance_account(), documents.repo, documents.path)));

ALTER TABLE public.ticket_documents ENABLE ROW LEVEL SECURITY;
CREATE POLICY ticket_document_scope ON public.ticket_documents FOR SELECT TO hub
USING (graph.ticket_visible(ticket_seq) AND EXISTS (SELECT FROM public.documents d WHERE (d.repo, d.path) =
    (ticket_documents.repo, ticket_documents.path)));

ALTER TABLE public.document_ref ENABLE ROW LEVEL SECURITY;
CREATE POLICY document_ref_scope ON public.document_ref FOR SELECT TO hub
USING (EXISTS (SELECT FROM public.documents d WHERE (d.repo, d.path) = (document_ref.repo, document_ref.path))
    AND EXISTS (SELECT FROM public.documents d WHERE (d.repo, d.path) = (document_ref.target_repo, document_ref.target_path)));

ALTER TABLE public.document_repository ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.repository_document_sync_state ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.legacy_imports ENABLE ROW LEVEL SECURITY;

ALTER TABLE plan.ticket_estimate ENABLE ROW LEVEL SECURITY;
CREATE POLICY ticket_estimate_scope ON plan.ticket_estimate FOR SELECT TO hub
USING (account = public.instance_account() AND graph.ticket_visible(ticket_seq));

ALTER TABLE plan.ticket_wsjf ENABLE ROW LEVEL SECURITY;
CREATE POLICY ticket_wsjf_scope ON plan.ticket_wsjf FOR SELECT TO hub
USING (account = public.instance_account() AND graph.ticket_visible(ticket_seq));

-- The internal evaluator needs account-wide dependencies. Its flags can reveal unscoped facts.
CREATE OR REPLACE FUNCTION plan.ticket_readiness(p_account text, p_ticket_seq bigint) RETURNS jsonb
    LANGUAGE sql STABLE SET search_path TO 'pg_catalog', 'pg_temp' AS $$
    SELECT NULL::jsonb
$$;

ALTER POLICY ticket_change_read ON public.ticket_change USING (
    account = public.instance_account() AND graph.ticket_visible(ticket_seq) AND (edge_id IS NULL OR EXISTS (
        SELECT FROM graph.edge e WHERE (e.account, e.id) = (ticket_change.account, ticket_change.edge_id)
    ))
);
ALTER POLICY ticket_change_append ON public.ticket_change WITH CHECK (
    account = public.instance_account() AND EXISTS (
        SELECT FROM graph.ticket t JOIN graph.node n ON (n.account, n.id) = (t.account, t.node_id)
        WHERE (t.account, t.ticket_seq) = (ticket_change.account, ticket_change.ticket_seq)
          AND n.writer_circle IS NOT NULL AND graph.writable(n.circle_labels, n.writer_circle)
    ) AND (edge_id IS NULL OR EXISTS (
        SELECT FROM graph.edge e WHERE (e.account, e.id) = (ticket_change.account, ticket_change.edge_id)
    ))
);

-- The tracker worker is unavailable in scoped mode. Keep journaling its progress internally.
ALTER TABLE sync.dirty ENABLE ROW LEVEL SECURITY;
ALTER FUNCTION sync.journal_dirty() SECURITY DEFINER;
REVOKE ALL ON FUNCTION sync.journal_dirty(), sync.touch(text, bigint, text) FROM hub;

-- Derived plans can contain several tickets. Keep them outside the data plane until their full input scope is known.
ALTER TABLE plan.scope ENABLE ROW LEVEL SECURITY;
ALTER TABLE plan.current ENABLE ROW LEVEL SECURITY;
ALTER TABLE plan.baseline ENABLE ROW LEVEL SECURITY;
ALTER TABLE plan.fever_point ENABLE ROW LEVEL SECURITY;
ALTER TABLE plan.dirty ENABLE ROW LEVEL SECURITY;
ALTER VIEW plan.baseline_live SET (security_invoker = true);

ALTER TABLE graph.meeting_series ENABLE ROW LEVEL SECURITY;
CREATE POLICY meeting_series_scope ON graph.meeting_series FOR SELECT TO hub
USING (EXISTS (SELECT FROM graph.node n WHERE (n.account, n.id) = (meeting_series.account, meeting_series.node_id)));

ALTER TABLE graph.meeting_occurrence ENABLE ROW LEVEL SECURITY;
CREATE POLICY meeting_occurrence_scope ON graph.meeting_occurrence FOR SELECT TO hub
USING (EXISTS (SELECT FROM graph.node n WHERE (n.account, n.id) = (meeting_occurrence.account, meeting_occurrence.node_id)));

ALTER TABLE graph.meeting_ticket_annotation ENABLE ROW LEVEL SECURITY;
CREATE POLICY meeting_ticket_annotation_scope ON graph.meeting_ticket_annotation FOR SELECT TO hub
USING (graph.ticket_visible(ticket_seq) AND EXISTS (SELECT FROM graph.meeting_occurrence o
    WHERE (o.account, o.series, o.occurrence) = (meeting_ticket_annotation.account,
           meeting_ticket_annotation.series, meeting_ticket_annotation.occurrence)));

-- Historical edges without recorded classification do not emit events after endpoint labeling.
ALTER POLICY event_read ON graph.event USING (
    account = public.instance_account() AND (kind <> 'edge' OR graph.fact_visible(circle_labels))
    AND EXISTS (SELECT FROM graph.node n WHERE (n.account, n.id) = (event.account, event.node_id))
    AND (other_node_id IS NULL OR EXISTS (
        SELECT FROM graph.node n WHERE (n.account, n.id) = (event.account, event.other_node_id)
    ))
);

-- Publish a common ordering without returning positions from another circle to the caller.
CREATE FUNCTION graph.publish_event_delivery_positions() RETURNS void
    LANGUAGE plpgsql SECURITY DEFINER SET search_path TO 'pg_catalog', 'pg_temp' AS $$
DECLARE
    tail bigint;
BEGIN
    IF cardinality(graph.visible_circles()) = 0 THEN
        RAISE EXCEPTION 'a visible circle is required' USING ERRCODE = 'GRDEN';
    END IF;
    PERFORM pg_advisory_xact_lock(hashtext('graph.event'), hashtext('delivery'));
    SELECT coalesce(max(delivery_position), 0) INTO tail
    FROM graph.event WHERE delivery_position IS NOT NULL;
    WITH numbered AS (
        SELECT account, xid, id, tail + row_number() OVER (ORDER BY id) AS position
        FROM graph.event WHERE delivery_position IS NULL
    )
    UPDATE graph.event e SET delivery_position = numbered.position
    FROM numbered WHERE (e.account, e.xid, e.id) = (numbered.account, numbered.xid, numbered.id);
END
$$;
REVOKE ALL ON FUNCTION graph.publish_event_delivery_positions() FROM PUBLIC;
GRANT EXECUTE ON FUNCTION graph.publish_event_delivery_positions() TO hub;

CREATE OR REPLACE FUNCTION graph.publish_events() RETURNS bigint
    LANGUAGE plpgsql SET search_path TO 'pg_catalog', 'pg_temp' AS $$
BEGIN
    PERFORM graph.publish_event_delivery_positions();
    RETURN (SELECT coalesce(max(e.delivery_position), 0) FROM graph.event e);
END
$$;

-- Remove the account-wide ontology edit mode while retaining the checked circle declaration path.
CREATE OR REPLACE FUNCTION graph.ontology_edit_scopes() RETURNS jsonb
    LANGUAGE sql STABLE SECURITY DEFINER SET search_path TO 'pg_catalog', 'pg_temp' AS $$
    SELECT coalesce((
        SELECT jsonb_agg(jsonb_build_object('circle', c.circle, 'namespace', c.namespace, 'revision', c.revision) ORDER BY c.circle)
        FROM graph.circle_ontology c JOIN graph.circle_member m USING (circle)
        WHERE m.principal = current_setting('hub.actor', true) AND (m.can_schema OR m.is_owner)
          AND c.circle = ANY(graph.visible_circles())
    ), '[]'::jsonb)
$$;

ALTER FUNCTION graph.apply_ontology(text, integer, jsonb) RENAME TO apply_circle_ontology;
REVOKE ALL ON FUNCTION graph.apply_circle_ontology(text, integer, jsonb) FROM PUBLIC, hub;
CREATE FUNCTION graph.apply_ontology(p_scope text, p_expected_revision integer, p_definitions jsonb) RETURNS jsonb
    LANGUAGE plpgsql SECURITY DEFINER SET search_path TO 'pg_catalog', 'pg_temp' AS $$
BEGIN
    IF p_scope IS NULL OR NOT p_scope = ANY(graph.visible_circles()) THEN
        RAISE EXCEPTION 'a visible circle is required' USING ERRCODE = 'GRDEN';
    END IF;
    RETURN graph.apply_circle_ontology(p_scope, p_expected_revision, p_definitions);
END
$$;
REVOKE ALL ON FUNCTION graph.apply_ontology(text, integer, jsonb) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION graph.apply_ontology(text, integer, jsonb) TO hub;

-- Evidence edges carry the classification of every source fact into the event log.
CREATE FUNCTION graph.record_meeting_evidence_event() RETURNS trigger
    LANGUAGE plpgsql SECURITY DEFINER SET search_path TO 'pg_catalog', 'pg_temp' AS $$
DECLARE
    link graph.meeting_ticket;
BEGIN
    IF TG_OP = 'DELETE' THEN link := OLD; ELSE link := NEW; END IF;

    INSERT INTO graph.event (account, kind, node_id, other_node_id, circle_labels)
    SELECT link.account, 'edge',
        CASE WHEN c.private_owner IS NULL THEN ticket_node.id ELSE capture_node.id END,
        CASE WHEN c.private_owner IS NULL THEN meeting_node.id ELSE ticket_node.id END,
        ARRAY(SELECT DISTINCT value FROM unnest(ticket_node.circle_labels || meeting_node.circle_labels
            || series_node.circle_labels || capture_node.circle_labels) AS label(value) ORDER BY value)
    FROM graph.meeting_capture c
    JOIN graph.meeting_occurrence o USING (account, series, occurrence)
    JOIN graph.meeting_series s USING (account, series)
    JOIN graph.node capture_node ON (capture_node.account, capture_node.id) = (c.account, c.node_id)
    JOIN graph.node meeting_node ON (meeting_node.account, meeting_node.id) = (o.account, o.node_id)
    JOIN graph.node series_node ON (series_node.account, series_node.id) = (s.account, s.node_id)
    JOIN graph.ticket t ON (t.account, t.ticket_seq) = (link.account, link.ticket_seq)
    JOIN graph.node ticket_node ON (ticket_node.account, ticket_node.id) = (t.account, t.node_id)
    WHERE (c.account, c.series, c.occurrence, c.external_id) = (link.account, link.series, link.occurrence, link.capture_id)
      AND c.private_owner IS NOT DISTINCT FROM link.private_owner
      AND capture_node.circle_labels IS NOT NULL AND meeting_node.circle_labels IS NOT NULL
      AND series_node.circle_labels IS NOT NULL AND ticket_node.circle_labels IS NOT NULL;
    RETURN NULL;
END
$$;
REVOKE ALL ON FUNCTION graph.record_meeting_evidence_event() FROM PUBLIC, hub;
DROP TRIGGER record_event ON graph.meeting_ticket;
CREATE TRIGGER record_event AFTER INSERT OR UPDATE OR DELETE ON graph.meeting_ticket
FOR EACH ROW EXECUTE FUNCTION graph.record_meeting_evidence_event();
