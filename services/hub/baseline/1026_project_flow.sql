-- Flow settings opt in the owning project. Transition history comes from the same journal as tickets and edges.
CREATE TABLE plan.flow_stream (
    account text NOT NULL DEFAULT public.instance_account(),
    project text NOT NULL CHECK (project ~ '^[a-z0-9][a-z0-9-]{0,39}$'),
    stream text NOT NULL CHECK (stream ~ '^[a-z0-9][a-z0-9-]{0,39}$'),
    stages jsonb NOT NULL,
    PRIMARY KEY (account, project, stream)
);
REVOKE ALL ON plan.flow_stream FROM PUBLIC, hub;
CREATE VIEW plan.flow_stream_live AS
    SELECT f.* FROM plan.flow_stream f JOIN plan.readiness_policy p USING (account,project);
REVOKE ALL ON plan.flow_stream_live FROM PUBLIC, hub;

CREATE INDEX flow_confirmed_block_destination ON graph.edge (account,dst)
    WHERE rel = 'blocks' AND state = 'confirmed';

CREATE FUNCTION plan.replace_flow_streams(p_streams jsonb) RETURNS void
    LANGUAGE plpgsql SECURITY DEFINER SET search_path TO 'pg_catalog', 'pg_temp' AS $$
DECLARE
    v_account text := public.instance_account();
    v jsonb;
    stage jsonb;
BEGIN
    IF current_setting('hub.actor', true) IS DISTINCT FROM 'project-flow'
       OR current_setting('hub.actor_kind', true) IS DISTINCT FROM 'seed' THEN
        RAISE EXCEPTION 'project flow requires the installation seed' USING ERRCODE = '42501';
    END IF;
    IF graph.scoped() OR jsonb_typeof(p_streams) IS DISTINCT FROM 'array' THEN
        RAISE EXCEPTION 'project flow requires project mode and an array of streams' USING ERRCODE = '22023';
    END IF;
    IF jsonb_array_length(p_streams) > 500 THEN
        RAISE EXCEPTION 'too many project flow streams' USING ERRCODE = '22023';
    END IF;
    FOR v IN SELECT value FROM jsonb_array_elements(p_streams) LOOP
        IF NOT coalesce(jsonb_typeof(v) = 'object'
          AND v - ARRAY['project','stream','stages'] = '{}'::jsonb
          AND jsonb_typeof(v->'project') = 'string' AND v->>'project' ~ '^[a-z0-9][a-z0-9-]{0,39}$'
          AND jsonb_typeof(v->'stream') = 'string' AND v->>'stream' ~ '^[a-z0-9][a-z0-9-]{0,39}$'
          AND jsonb_typeof(v->'stages') = 'array', false) THEN
            RAISE EXCEPTION 'invalid project flow stream' USING ERRCODE = '22023';
        END IF;
        IF jsonb_array_length(v->'stages') NOT BETWEEN 2 AND 25 THEN
            RAISE EXCEPTION 'project flow needs 2 to 25 stages' USING ERRCODE = '22023';
        END IF;
        FOR stage IN SELECT value FROM jsonb_array_elements(v->'stages') LOOP
            IF NOT coalesce(jsonb_typeof(stage) = 'object'
                AND stage - ARRAY['stage','name','statuses','entry','delivery','blocked','counts_wip','wip_limit'] = '{}'::jsonb
                AND jsonb_typeof(stage->'stage') = 'string' AND stage->>'stage' ~ '^[a-z0-9][a-z0-9-]{0,39}$'
                AND (NOT stage ? 'name' OR (jsonb_typeof(stage->'name') = 'string' AND length(btrim(stage->>'name')) BETWEEN 1 AND 120))
                AND (NOT stage ? 'wip_limit' OR (jsonb_typeof(stage->'wip_limit') = 'number' AND stage->>'wip_limit' ~ '^[1-9][0-9]{0,3}$'))
                AND NOT EXISTS (SELECT FROM unnest(ARRAY['entry','delivery','blocked','counts_wip']) f(key)
                    WHERE stage ? key AND jsonb_typeof(stage->key) <> 'boolean')
                AND (CASE WHEN stage->'blocked' = 'true'::jsonb THEN NOT stage ? 'statuses'
                    ELSE jsonb_typeof(stage->'statuses') = 'array' END), false) THEN
                RAISE EXCEPTION 'invalid project flow stage' USING ERRCODE = '22023';
            END IF;
            IF (stage ? 'statuses' AND jsonb_array_length(stage->'statuses') NOT BETWEEN 1 AND 4)
                OR (stage->'blocked' = 'true'::jsonb AND (stage->'entry' = 'true'::jsonb OR stage->'delivery' = 'true'::jsonb))
                OR (stage->'entry' = 'true'::jsonb AND stage->'statuses' IS DISTINCT FROM '["doing"]'::jsonb)
                OR (stage->'delivery' = 'true'::jsonb AND (stage->'statuses' IS DISTINCT FROM '["done"]'::jsonb
                    OR stage->'counts_wip' = 'true'::jsonb))
                OR (stage ? 'wip_limit' AND stage->'counts_wip' IS DISTINCT FROM 'true'::jsonb) THEN
                RAISE EXCEPTION 'invalid project flow stage settings' USING ERRCODE = '22023';
            END IF;
        END LOOP;
        IF EXISTS (SELECT FROM jsonb_array_elements(v->'stages') s GROUP BY s->>'stage' HAVING count(*) > 1)
            OR (SELECT count(*) FROM jsonb_array_elements(v->'stages') s WHERE s->'entry' = 'true'::jsonb) <> 1
            OR (SELECT count(*) FROM jsonb_array_elements(v->'stages') s WHERE s->'delivery' = 'true'::jsonb) <> 1
            OR (SELECT count(*) FROM jsonb_array_elements(v->'stages') s WHERE s->'blocked' = 'true'::jsonb) > 1
            OR EXISTS (SELECT FROM jsonb_array_elements(v->'stages') s
                CROSS JOIN LATERAL jsonb_array_elements(coalesce(s->'statuses','[]')) x(value)
                GROUP BY x.value HAVING x.value NOT IN ('"open"','"doing"','"done"','"cancelled"') OR count(*) > 1) THEN
            RAISE EXCEPTION 'flow stages must map each status once and declare one entry and delivery' USING ERRCODE = '22023';
        END IF;
    END LOOP;
    IF EXISTS (SELECT FROM jsonb_array_elements(p_streams) item(value)
        GROUP BY item.value->>'project',item.value->>'stream' HAVING count(*) > 1) THEN
        RAISE EXCEPTION 'duplicate project flow stream' USING ERRCODE = '22023';
    END IF;
    IF EXISTS (SELECT FROM jsonb_to_recordset(p_streams) s(project text)
        WHERE NOT EXISTS (SELECT FROM plan.readiness_policy p WHERE (p.account,p.project) = (v_account,s.project))) THEN
        RAISE EXCEPTION 'every flow stream requires its own project readiness policy' USING ERRCODE = '22023';
    END IF;
    PERFORM pg_advisory_xact_lock(193700, 176);
    DELETE FROM plan.flow_stream f WHERE f.account = v_account AND NOT EXISTS (
        SELECT FROM jsonb_to_recordset(p_streams) s(project text, stream text)
        WHERE (f.project, f.stream) = (s.project, s.stream));
    INSERT INTO plan.flow_stream AS f (account, project, stream, stages)
    SELECT v_account, s.project, s.stream, s.stages
    FROM jsonb_to_recordset(p_streams) s(project text, stream text, stages jsonb)
    ON CONFLICT (account, project, stream) DO UPDATE SET stages = excluded.stages
    WHERE f.stages IS DISTINCT FROM excluded.stages;
END
$$;
REVOKE ALL ON FUNCTION plan.replace_flow_streams(jsonb) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION plan.replace_flow_streams(jsonb) TO hub;

-- Keep the observed Jira issue update time beside the shared journal's transaction time.
ALTER TABLE public.ticket_change ADD COLUMN flow_source_at timestamptz;
CREATE FUNCTION plan.capture_flow_source_time() RETURNS trigger
    LANGUAGE plpgsql SET search_path TO 'pg_catalog', 'pg_temp' AS $$
BEGIN
    NEW.flow_source_at := NULL;
    IF current_setting('hub.actor', true) = 'jira'
       AND current_setting('hub.actor_kind', true) = 'service:jira' THEN
        SELECT t.imported_updated_at INTO NEW.flow_source_at FROM public.tickets t WHERE t.seq = NEW.ticket_seq;
    END IF;
    RETURN NEW;
END
$$;
REVOKE ALL ON FUNCTION plan.capture_flow_source_time() FROM PUBLIC;
CREATE TRIGGER capture_flow_source_time BEFORE INSERT ON public.ticket_change FOR EACH ROW
    WHEN (NEW.field IN ('created','status')) EXECUTE FUNCTION plan.capture_flow_source_time();

CREATE FUNCTION plan.journal_flow_properties() RETURNS trigger
    LANGUAGE plpgsql SECURITY DEFINER SET search_path TO 'pg_catalog', 'pg_temp' AS $$
DECLARE
    v_who text[];
    v_seq bigint;
    v_reason text := NEW.properties->>'flow_blocked_reason';
BEGIN
    IF NEW.account IS DISTINCT FROM public.instance_account() OR graph.scoped() THEN
        RETURN NULL;
    END IF;
    SELECT g.ticket_seq INTO v_seq FROM graph.ticket g JOIN public.tickets t ON t.seq = g.ticket_seq
    WHERE (g.account, g.node_id) = (NEW.account, NEW.id)
      AND EXISTS (SELECT FROM plan.flow_stream_live f WHERE (f.account, f.project) = (g.account, t.project));
    IF v_seq IS NULL THEN RETURN NULL; END IF;
    IF (OLD.properties->'work_category' IS DISTINCT FROM NEW.properties->'work_category'
        AND NEW.properties->'work_category' IS NOT NULL AND NEW.properties->'work_category' <> 'null'::jsonb
        AND NEW.properties->>'work_category' NOT IN ('business_project','internal_it_project','operational_change','unplanned'))
        OR (OLD.properties->'flow_blocked_reason' IS DISTINCT FROM NEW.properties->'flow_blocked_reason'
        AND v_reason IS NOT NULL AND (length(btrim(v_reason)) NOT BETWEEN 1 AND 1000 OR v_reason ~ '[[:cntrl:]]')) THEN
        RAISE EXCEPTION 'invalid work category or flow blocked reason' USING ERRCODE = 'GPRVL';
    END IF;
    IF OLD.properties->>'flow_blocked_reason' IS DISTINCT FROM v_reason THEN
        v_who := public.hub_actor();
        INSERT INTO public.ticket_change (account,ticket_seq,field,old,new,actor,actor_kind)
        VALUES (NEW.account,v_seq,'flow_blocked_reason',to_jsonb(OLD.properties->>'flow_blocked_reason'),
                to_jsonb(v_reason),v_who[1],v_who[2]);
    END IF;
    RETURN NULL;
END
$$;
REVOKE ALL ON FUNCTION plan.journal_flow_properties() FROM PUBLIC;
CREATE TRIGGER journal_flow_properties AFTER UPDATE OF properties ON graph.node FOR EACH ROW
    WHEN (NEW.kind = 'ticket' AND (OLD.properties->'work_category', OLD.properties->'flow_blocked_reason')
        IS DISTINCT FROM (NEW.properties->'work_category', NEW.properties->'flow_blocked_reason'))
    EXECUTE FUNCTION plan.journal_flow_properties();

-- Read one ticket's source events since its most recent move into this project. A dependency interval is bounded
-- by the immutable confirmation and closure records. The journal's IDs disambiguate events in one transaction.
CREATE FUNCTION plan.flow_history(p_account text, p_ticket_seq bigint, p_stages jsonb, p_include_history boolean)
    RETURNS jsonb LANGUAGE sql STABLE SET search_path TO 'pg_catalog', 'pg_temp' AS $$
WITH ticket AS MATERIALIZED (
    SELECT t.seq, t.status, t.created_at, n.id
    FROM public.tickets t JOIN graph.ticket g ON (g.account,g.ticket_seq) = (p_account,t.seq)
    JOIN graph.node n ON (n.account,n.id) = (g.account,g.node_id)
    WHERE t.seq = p_ticket_seq
), own AS MATERIALIZED (
    SELECT c.id, c.field, c.old, c.new, c.at, c.flow_source_at, c.edge_id
    FROM public.ticket_change c WHERE (c.account,c.ticket_seq) = (p_account,p_ticket_seq)
      AND c.field IN ('created','project','status','flow_blocked_reason','edge:blocks')
), residency AS (
    SELECT coalesce(max(id) FILTER (WHERE field = 'project'), min(id) FILTER (WHERE field = 'created'),0) AS first_id FROM own
), dependencies AS MATERIALIZED (
    SELECT e.id, predecessor.ticket_seq, e.confirmed_at, e.valid_to,
        coalesce((SELECT min(id) FROM own WHERE edge_id = e.id AND at = e.confirmed_at
            AND new->>'state' = 'confirmed' AND new->>'close_reason' IS NULL),0) AS confirm_id,
        coalesce((SELECT max(id) FROM own WHERE edge_id = e.id AND at = e.valid_to AND new->>'close_reason' IS NOT NULL),0) AS close_id
    FROM ticket t JOIN graph.edge e ON (e.account,e.dst) = (p_account,t.id) AND e.rel = 'blocks' AND e.state = 'confirmed'
    JOIN graph.ticket predecessor ON (predecessor.account,predecessor.node_id) = (e.account,e.src)
), events AS (
    SELECT c.id,c.at,c.flow_source_at
    FROM own c CROSS JOIN residency r WHERE c.id >= r.first_id
      AND (c.field <> 'edge:blocks' OR EXISTS (SELECT FROM dependencies e WHERE c.id IN (e.confirm_id,e.close_id)))
    UNION
    SELECT c.id,c.at,NULL::timestamptz
    FROM dependencies e JOIN public.ticket_change c ON (c.account,c.ticket_seq) = (p_account,e.ticket_seq)
    CROSS JOIN residency r
    WHERE c.id >= r.first_id AND c.field IN ('created','status') AND c.id > e.confirm_id
      AND (e.valid_to IS NULL OR c.id < e.close_id)
    UNION ALL SELECT 0,t.created_at,NULL::timestamptz FROM ticket t
      WHERE NOT EXISTS (SELECT FROM own WHERE field IN ('created','project'))
), work_state AS (
    SELECT event.*, coalesce((SELECT CASE c.field WHEN 'created' THEN c.new->>'status' ELSE c.new #>> '{}' END
        FROM own c WHERE c.id <= event.id AND c.field IN ('created','status') ORDER BY c.id DESC LIMIT 1),
        (SELECT c.old #>> '{}' FROM own c WHERE c.field = 'status' ORDER BY c.id LIMIT 1),t.status) AS status,
        (SELECT c.new #>> '{}' FROM own c WHERE c.id BETWEEN r.first_id AND event.id
         AND c.field = 'flow_blocked_reason' ORDER BY c.id DESC LIMIT 1) AS reason,
        EXISTS (SELECT FROM dependencies e WHERE (e.confirmed_at,e.confirm_id) <= (event.at,event.id)
          AND (e.valid_to IS NULL OR (e.valid_to,e.close_id) > (event.at,event.id)) AND coalesce(
              (SELECT CASE c.field WHEN 'created' THEN c.new->>'status' ELSE c.new #>> '{}' END FROM public.ticket_change c
               WHERE (c.account,c.ticket_seq) = (p_account,e.ticket_seq) AND c.id <= event.id
                 AND c.field IN ('created','status') ORDER BY c.id DESC LIMIT 1), 'open') IN ('open','doing')) AS dependency
    FROM events event CROSS JOIN ticket t CROSS JOIN residency r
), stages AS MATERIALIZED (
    SELECT s.* FROM jsonb_to_recordset(p_stages) s(stage text,statuses text[],entry boolean,delivery boolean,blocked boolean,counts_wip boolean)
), mapped AS (
    SELECT w.*, base.stage AS base, base.entry, base.delivery, coalesce(blocked.stage,base.stage) AS stage,
        coalesce(blocked.counts_wip,base.counts_wip,false) AS counts_wip,
        (w.status IN ('open','doing') AND (w.reason IS NOT NULL OR w.dependency)) AS is_blocked
    FROM work_state w LEFT JOIN stages base ON w.status = ANY(base.statuses)
    LEFT JOIN stages blocked ON blocked.blocked AND w.status IN ('open','doing') AND (w.reason IS NOT NULL OR w.dependency)
), changes AS MATERIALIZED (
    SELECT m.*, m.base IS DISTINCT FROM lag(m.base) OVER (ORDER BY id) AS base_change,
        m.stage IS DISTINCT FROM lag(m.stage) OVER (ORDER BY id) AS stage_change
    FROM mapped m
), cycles AS (
    SELECT c.*, count(*) FILTER (WHERE c.base_change AND c.delivery)
        OVER (ORDER BY id ROWS BETWEEN UNBOUNDED PRECEDING AND 1 PRECEDING) AS cycle
    FROM changes c
), journey AS MATERIALIZED (
    SELECT c.*, min(id) FILTER (WHERE c.base_change AND c.entry) OVER (PARTITION BY cycle ORDER BY id) AS entry_id
    FROM cycles c
), deliveries AS MATERIALIZED (
    SELECT d.id,d.at,CASE WHEN entry.id IS NOT NULL THEN extract(epoch FROM
        CASE WHEN d.flow_source_at >= entry.flow_source_at THEN d.flow_source_at - entry.flow_source_at
            ELSE greatest(d.at - entry.at, interval '0') END)::bigint END AS lead
    FROM journey d LEFT JOIN changes entry ON entry.id = d.entry_id
    WHERE d.base_change AND d.delivery AND EXISTS (SELECT FROM own c WHERE c.id = d.id AND c.field = 'status')
), current_stage AS (
    SELECT j.*, e.at AS committed_at FROM journey j LEFT JOIN changes e ON e.id = j.entry_id ORDER BY j.id DESC LIMIT 1
)
SELECT jsonb_build_object('stage', j.stage, 'stage_at', (SELECT at FROM changes WHERE stage_change ORDER BY id DESC LIMIT 1),
    'blocked', j.is_blocked, 'blocked_reason', CASE WHEN j.is_blocked THEN coalesce(j.reason,'Open predecessor') END,
    'committed_at', j.committed_at, 'in_wip', j.counts_wip AND j.entry_id IS NOT NULL,
    'delivered_at', (SELECT at FROM deliveries ORDER BY id DESC LIMIT 1),
    'lead_time_seconds', (SELECT lead FROM deliveries ORDER BY id DESC LIMIT 1),
    'delivery_count', (SELECT count(*) FROM deliveries),
    'lead_time_samples', (SELECT count(lead) FROM deliveries),
    'lead_time_sum_seconds', (SELECT coalesce(sum(lead),0) FROM deliveries))
    || CASE WHEN p_include_history THEN jsonb_build_object('history', coalesce((SELECT jsonb_agg(jsonb_build_object(
        'key', CASE WHEN id = 0 THEN 'initial' ELSE 'journal:' || id::text END,
        'stage', stage, 'at', at, 'source_at', flow_source_at) ORDER BY id) FROM changes WHERE stage_change), '[]'::jsonb))
        ELSE '{}'::jsonb END
FROM current_stage j
$$;
REVOKE ALL ON FUNCTION plan.flow_history(text,bigint,jsonb,boolean) FROM PUBLIC, hub;

CREATE FUNCTION plan.ticket_flow(p_account text, p_ticket_seq bigint) RETURNS jsonb
    LANGUAGE sql STABLE SECURITY DEFINER SET search_path TO 'pg_catalog', 'pg_temp' AS $$
SELECT coalesce(jsonb_agg(jsonb_build_object('stream', f.stream) || plan.flow_history(f.account,t.seq,f.stages,true)
    ORDER BY f.stream),'[]'::jsonb)
FROM public.tickets t JOIN plan.flow_stream_live f ON (f.account,f.project) = (p_account,t.project)
JOIN graph.ticket g ON (g.account,g.ticket_seq) = (p_account,t.seq)
JOIN graph.node n ON (n.account,n.id) = (g.account,g.node_id)
WHERE t.seq = p_ticket_seq AND NOT graph.scoped() AND p_account = public.instance_account() AND n.retired_at IS NULL
  AND graph.node_readable(n.account,n.kind,n.id,n.key,n.circle_labels)
$$;
REVOKE ALL ON FUNCTION plan.ticket_flow(text,bigint) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION plan.ticket_flow(text,bigint) TO hub;

CREATE FUNCTION plan.project_flow(p_account text, p_project text) RETURNS jsonb
    LANGUAGE sql STABLE SECURITY DEFINER SET search_path TO 'pg_catalog', 'pg_temp' AS $$
WITH streams AS MATERIALIZED (
    SELECT f.* FROM plan.flow_stream_live f JOIN graph.node n ON (n.account,n.kind,n.key) = (f.account,'project',f.project)
    WHERE (f.account,f.project) = (p_account,p_project) AND p_account = public.instance_account() AND NOT graph.scoped()
      AND n.retired_at IS NULL AND graph.node_readable(n.account,n.kind,n.id,n.key,n.circle_labels)
), work AS MATERIALIZED (
    SELECT f.stream, plan.flow_history(f.account,t.seq,f.stages,false) AS state
    FROM streams f JOIN public.tickets t ON t.project = f.project
    JOIN graph.ticket g ON (g.account,g.ticket_seq) = (f.account,t.seq)
    JOIN graph.node n ON (n.account,n.id) = (g.account,g.node_id)
    WHERE n.retired_at IS NULL AND graph.node_readable(n.account,n.kind,n.id,n.key,n.circle_labels)
), metrics AS (
    SELECT w.stream, count(*) FILTER (WHERE (w.state->>'in_wip')::boolean) AS wip,
        sum((w.state->>'delivery_count')::bigint) AS delivery_count,
        sum((w.state->>'lead_time_samples')::bigint) AS samples,
        sum((w.state->>'lead_time_sum_seconds')::numeric) AS seconds
    FROM work w GROUP BY w.stream
), stage_wip AS (
    SELECT w.stream,w.state->>'stage' AS stage,count(*) AS wip
    FROM work w WHERE (w.state->>'in_wip')::boolean GROUP BY w.stream,w.state->>'stage'
)
SELECT coalesce(jsonb_agg(jsonb_build_object('stream', f.stream, 'wip', coalesce(m.wip,0),
    'delivery_count', coalesce(m.delivery_count,0), 'lead_time_samples', coalesce(m.samples,0),
    'mean_lead_time_seconds', CASE WHEN m.samples > 0 THEN round(m.seconds / m.samples)::bigint END,
    'stages', (SELECT jsonb_agg(s.value || jsonb_build_object('wip',coalesce(w.wip,0),
        'over_wip_limit',coalesce(w.wip > (s.value->>'wip_limit')::integer,false)) ORDER BY s.position)
        FROM jsonb_array_elements(f.stages) WITH ORDINALITY s(value,position)
        LEFT JOIN stage_wip w ON (w.stream,w.stage) = (f.stream,s.value->>'stage'))) ORDER BY f.stream),'[]'::jsonb)
FROM streams f LEFT JOIN metrics m USING (stream)
$$;
REVOKE ALL ON FUNCTION plan.project_flow(text,text) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION plan.project_flow(text,text) TO hub;

CREATE FUNCTION plan.record_flow_event() RETURNS trigger
    LANGUAGE plpgsql SECURITY DEFINER SET search_path TO 'pg_catalog', 'pg_temp' AS $$
DECLARE
    v_account text;
    v_project text;
BEGIN
    IF graph.scoped() THEN RETURN NULL; END IF;
    IF TG_TABLE_NAME IN ('flow_stream','readiness_policy') THEN
        v_account := CASE WHEN TG_OP = 'DELETE' THEN OLD.account ELSE NEW.account END;
        v_project := CASE WHEN TG_OP = 'DELETE' THEN OLD.project ELSE NEW.project END;
        IF TG_TABLE_NAME = 'readiness_policy' AND NOT EXISTS (SELECT FROM plan.flow_stream f
            WHERE (f.account,f.project) = (v_account,v_project)) THEN RETURN NULL; END IF;
        WITH affected AS (
            SELECT 'node' AS kind,n.id FROM graph.node n
            WHERE (n.account,n.kind,n.key) = (v_account,'project',v_project) AND n.retired_at IS NULL
            UNION ALL SELECT 'ticket',n.id FROM public.tickets t
            JOIN graph.ticket g ON (g.account,g.ticket_seq) = (v_account,t.seq)
            JOIN graph.node n ON (n.account,n.id) = (g.account,g.node_id)
            WHERE t.project = v_project AND n.retired_at IS NULL
        )
        INSERT INTO graph.event (account,kind,node_id)
        SELECT v_account, a.kind, a.id FROM affected a
        WHERE NOT EXISTS (SELECT FROM graph.event e WHERE (e.account,e.xid,e.kind,e.node_id) = (v_account,pg_current_xact_id(),a.kind,a.id));
        RETURN NULL;
    END IF;
    v_account := NEW.account;
    WITH downstream AS (
        SELECT destination.node_id, t.project
        FROM graph.ticket source JOIN graph.edge e ON (e.account,e.src) = (source.account,source.node_id)
        JOIN graph.ticket destination ON (destination.account,destination.node_id) = (e.account,e.dst)
        JOIN public.tickets t ON t.seq = destination.ticket_seq
        WHERE (source.account,source.ticket_seq) = (v_account,NEW.ticket_seq)
          AND e.rel = 'blocks' AND e.state = 'confirmed' AND e.valid_to IS NULL
          AND NEW.field = 'status' AND ((NEW.old #>> '{}') IN ('open','doing')) IS DISTINCT FROM ((NEW.new #>> '{}') IN ('open','doing'))
          AND EXISTS (SELECT FROM plan.flow_stream_live f WHERE (f.account,f.project) = (v_account,t.project))
    ), projects AS (
        SELECT t.project FROM public.tickets t WHERE t.seq = NEW.ticket_seq
        UNION SELECT NEW.old #>> '{}' WHERE NEW.field = 'project'
        UNION SELECT project FROM downstream
    ), changed AS (
        SELECT 'ticket' AS kind,node_id FROM downstream
        UNION SELECT 'node', n.id FROM projects p JOIN graph.node n ON (n.account,n.kind,n.key) = (v_account,'project',p.project)
        WHERE n.retired_at IS NULL AND EXISTS (SELECT FROM plan.flow_stream_live f WHERE (f.account,f.project) = (v_account,p.project))
    )
    INSERT INTO graph.event (account,kind,node_id)
    SELECT v_account, c.kind, c.node_id FROM changed c
    WHERE NOT EXISTS (SELECT FROM graph.event e WHERE (e.account,e.xid,e.kind,e.node_id) = (v_account,pg_current_xact_id(),c.kind,c.node_id));
    RETURN NULL;
END
$$;
REVOKE ALL ON FUNCTION plan.record_flow_event() FROM PUBLIC;
CREATE TRIGGER record_flow_event AFTER INSERT OR UPDATE OR DELETE ON plan.flow_stream
    FOR EACH ROW EXECUTE FUNCTION plan.record_flow_event();
CREATE TRIGGER record_flow_event AFTER INSERT OR DELETE ON plan.readiness_policy
    FOR EACH ROW EXECUTE FUNCTION plan.record_flow_event();
CREATE TRIGGER record_flow_event AFTER INSERT ON public.ticket_change FOR EACH ROW
    WHEN (NEW.field IN ('created','project','status','flow_blocked_reason','edge:blocks'))
    EXECUTE FUNCTION plan.record_flow_event();

UPDATE graph.property_validation_epoch SET version = version + 1 WHERE singleton;

ALTER FUNCTION graph.native_property_definition(graph.property_definition) RENAME TO native_property_before_flow;
CREATE FUNCTION graph.native_property_definition(d graph.property_definition) RETURNS jsonb
    LANGUAGE sql IMMUTABLE SET search_path TO 'pg_catalog', 'pg_temp' AS $$
    SELECT CASE WHEN (d.node_kind,d.key) IN (('ticket','flow_stages'),('project','flow_streams'))
        THEN '{"type":"array","required":false}'::jsonb ELSE graph.native_property_before_flow(d) END
$$;

DO $$
DECLARE
    v record;
BEGIN
    FOR v IN SELECT *, graph.ontology_pascal_name(key) AS graphql_name FROM (VALUES
        ('ticket', 'flow_stages', 'array', 'native', 'Current stages and timestamped transition history by configured project stream.'),
        ('ticket', 'work_category', 'string', 'properties', 'Business project, internal IT project, operational change, or unplanned work.'),
        ('ticket', 'flow_blocked_reason', 'string', 'properties', 'A reason for manually blocking work in the project flow.'),
        ('project', 'flow_streams', 'array', 'native', 'Configured stages, committed WIP, and completed delivery lead time by project stream.')
    ) f(kind,key,type,storage,description)
    LOOP
        IF EXISTS (
            SELECT FROM graph.property_definition d JOIN graph.node_kind k ON (k.account,k.kind) = (d.account,d.node_kind)
            WHERE d.node_kind = v.kind AND graph.ontology_pascal_name(d.key) = v.graphql_name
              AND (d.key <> v.key OR v.storage = 'native' OR d.descriptor->>'type' IS DISTINCT FROM v.type
                OR coalesce(d.descriptor->>'storage','properties') <> v.storage
                OR graph.scope_labels(d.circle_labels) IS DISTINCT FROM graph.scope_labels(k.circle_labels)
                OR graph.scope_writer(d.writer_circle) IS DISTINCT FROM graph.scope_writer(k.writer_circle))
        ) OR EXISTS (
            SELECT FROM graph.node n CROSS JOIN LATERAL jsonb_each(n.properties) raw(key,value)
            WHERE n.kind = v.kind AND graph.ontology_pascal_name(raw.key) = v.graphql_name
              AND (raw.key <> v.key OR v.storage = 'native' OR (raw.value <> 'null'::jsonb AND jsonb_typeof(raw.value) <> v.type))
        ) THEN
            RAISE EXCEPTION '%.% conflicts with the project flow field; resolve the catalog or property before upgrading', v.kind, v.key
                USING ERRCODE = 'GPRVL';
        END IF;
        INSERT INTO graph.property_definition (account,node_kind,key,descriptor)
        SELECT account,kind,v.key,jsonb_build_object('type',v.type,'required',false,'storage',v.storage,'description',v.description)
        FROM graph.node_kind WHERE kind = v.kind ON CONFLICT DO NOTHING;
    END LOOP;
END
$$;
