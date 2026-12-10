CREATE TABLE plan.project_schedule (
    account text NOT NULL DEFAULT public.instance_account(),
    project text NOT NULL CHECK (project ~ '^[a-z0-9][a-z0-9-]{0,39}$'),
    anchor date,
    people jsonb NOT NULL DEFAULT '{}',
    PRIMARY KEY (account, project),
    CHECK (anchor BETWEEN '2000-01-01' AND '2100-12-31'),
    CHECK (jsonb_typeof(people) = 'object')
);
REVOKE ALL ON plan.project_schedule FROM PUBLIC, hub;
GRANT SELECT ON plan.project_schedule TO hub;
ALTER TABLE plan.project_schedule ENABLE ROW LEVEL SECURITY;
CREATE FUNCTION plan.project_schedule_enabled(p_account text, p_project text) RETURNS boolean
    LANGUAGE sql STABLE SECURITY DEFINER SET search_path TO 'pg_catalog', 'pg_temp' AS $$
    SELECT p_account = public.instance_account() AND NOT graph.scoped() AND EXISTS (
        SELECT FROM plan.readiness_policy p WHERE (p.account,p.project) = (p_account,p_project)
    )
$$;
REVOKE ALL ON FUNCTION plan.project_schedule_enabled(text,text) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION plan.project_schedule_enabled(text,text) TO hub;
CREATE POLICY project_schedule_read ON plan.project_schedule FOR SELECT TO hub
    USING (plan.project_schedule_enabled(account,project));

INSERT INTO graph.node_kind (account, kind)
SELECT account, 'plan_resource' FROM graph.node_kind WHERE kind = 'ticket';

INSERT INTO graph.rel_shape (account, rel, src_kind, dst_kind, single, acyclic, needs_confirm)
SELECT account, 'requires_resource', 'ticket', 'plan_resource', false, false, true
FROM graph.node_kind WHERE kind = 'plan_resource';

INSERT INTO graph.property_definition (account, node_kind, key, descriptor)
SELECT k.account, k.kind, fields.key, jsonb_build_object('type', fields.type, 'description', fields.description)
FROM graph.node_kind k CROSS JOIN (VALUES
    ('project', 'string', 'Owning project of the resource pool.'),
    ('capacity', 'integer', 'Concurrent scheduling units available in the pool.'),
    ('unavailable', 'array', 'Unavailable half-open intervals in working half-days.'),
    ('active', 'boolean', 'Whether the installation currently provides this resource.')
) fields(key, type, description) WHERE k.kind = 'plan_resource';

INSERT INTO graph.property_definition (account, rel, src_kind, dst_kind, key, descriptor)
SELECT account, rel, src_kind, dst_kind, 'units',
    '{"type":"integer","required":true,"description":"Concurrent units needed for this work item."}'::jsonb
FROM graph.rel_shape WHERE (rel, src_kind, dst_kind) = ('requires_resource', 'ticket', 'plan_resource');

ALTER FUNCTION graph.native_property_definition(graph.property_definition) RENAME TO native_property_before_capacity;
CREATE FUNCTION graph.native_property_definition(d graph.property_definition) RETURNS jsonb
    LANGUAGE sql IMMUTABLE SET search_path TO 'pg_catalog', 'pg_temp' AS $$
    SELECT CASE WHEN d.node_kind = 'ticket' AND d.key = 'plan_anchor' THEN '{"type":"string","required":false}'::jsonb
        WHEN d.node_kind = 'ticket' AND d.key = 'plan_finish' THEN '{"type":"integer","required":false}'::jsonb
        ELSE graph.native_property_before_capacity(d) END
$$;

DO $$
BEGIN
    IF EXISTS (SELECT FROM graph.property_definition d WHERE d.node_kind = 'ticket'
        AND graph.ontology_pascal_name(d.key) IN ('PlanAnchor','PlanFinish'))
       OR EXISTS (SELECT FROM graph.node n CROSS JOIN LATERAL jsonb_object_keys(n.properties) raw(key)
        WHERE n.kind = 'ticket' AND graph.ontology_pascal_name(raw.key) IN ('PlanAnchor','PlanFinish')) THEN
        RAISE EXCEPTION 'existing ticket field conflicts with a project schedule field' USING ERRCODE = 'GPRVL';
    END IF;
END
$$;

INSERT INTO graph.property_definition (account, node_kind, key, descriptor)
SELECT k.account, k.kind, fields.key, jsonb_build_object('type', fields.type, 'storage', 'native', 'description', fields.description)
FROM graph.node_kind k CROSS JOIN (VALUES
    ('plan_anchor', 'string', 'Owning project schedule anchor, in local calendar dates.'),
    ('plan_finish', 'integer', 'Latest computed project finish, including the project buffer, as a working half-day.')
) fields(key, type, description) WHERE k.kind = 'ticket';

CREATE FUNCTION plan.schedule_seed_actor() RETURNS boolean
    LANGUAGE sql STABLE SET search_path TO 'pg_catalog', 'pg_temp' AS $$
    SELECT current_setting('hub.actor', true) IS NOT DISTINCT FROM 'project-schedule'
       AND current_setting('hub.actor_kind', true) IS NOT DISTINCT FROM 'seed'
       AND NOT graph.scoped()
$$;

CREATE FUNCTION graph.guard_schedule_resource() RETURNS trigger
    LANGUAGE plpgsql SET search_path TO 'pg_catalog', 'pg_temp' AS $$
BEGIN
    IF NOT plan.schedule_seed_actor() THEN
        RAISE EXCEPTION 'resource pools are managed by the project schedule seed' USING ERRCODE = 'GRDEN';
    END IF;
    RETURN NEW;
END
$$;

CREATE TRIGGER schedule_resource_guard BEFORE INSERT OR UPDATE ON graph.node
    FOR EACH ROW WHEN (NEW.kind = 'plan_resource') EXECUTE FUNCTION graph.guard_schedule_resource();

CREATE FUNCTION graph.guard_schedule_requirement() RETURNS trigger
    LANGUAGE plpgsql SET search_path TO 'pg_catalog', 'pg_temp' AS $$
BEGIN
    IF NEW.valid_to IS NULL AND (graph.scoped() OR NOT EXISTS (
        SELECT FROM graph.ticket gt
        JOIN public.tickets t ON t.seq = gt.ticket_seq
        JOIN plan.project_schedule p ON (p.account, p.project) = (gt.account, t.project)
        JOIN graph.node n ON (n.account, n.id) = (gt.account, NEW.dst)
        WHERE (gt.account, gt.node_id) = (NEW.account, NEW.src)
          AND t.project = n.properties->>'project' AND n.properties->'active' = 'true'::jsonb
          AND n.retired_at IS NULL
          AND jsonb_typeof(NEW.properties->'units') = 'number'
          AND NEW.properties->>'units' ~ '^[1-9][0-9]{0,2}$'
          AND (NEW.properties->'units')::numeric <= (n.properties->'capacity')::numeric
    )) THEN
        RAISE EXCEPTION 'resource needs positive units within the capacity of an active pool in the ticket project'
            USING ERRCODE = 'PLRES';
    END IF;
    RETURN NEW;
END
$$;

CREATE TRIGGER schedule_requirement_guard BEFORE INSERT OR UPDATE ON graph.edge
    FOR EACH ROW WHEN (NEW.rel = 'requires_resource') EXECUTE FUNCTION graph.guard_schedule_requirement();

CREATE FUNCTION plan.replace_project_schedules(p_schedules jsonb) RETURNS void
    LANGUAGE plpgsql SECURITY DEFINER SET search_path TO 'pg_catalog', 'pg_temp' AS $$
DECLARE
    v_account text := public.instance_account();
    v_changed boolean;
BEGIN
    IF NOT plan.schedule_seed_actor() THEN
        RAISE EXCEPTION 'project schedules require the unscoped installation seed' USING ERRCODE = '42501';
    END IF;
    IF jsonb_typeof(p_schedules) IS DISTINCT FROM 'array' OR jsonb_array_length(p_schedules) > 500 THEN
        RAISE EXCEPTION 'invalid project schedule list' USING ERRCODE = '22023';
    END IF;
    IF EXISTS (
        SELECT FROM jsonb_to_recordset(p_schedules) s(project text)
        WHERE NOT EXISTS (SELECT FROM plan.readiness_policy p WHERE (p.account, p.project) = (v_account, s.project))
    ) THEN
        RAISE EXCEPTION 'every project schedule requires its own ticket readiness policy' USING ERRCODE = '22023';
    END IF;
    PERFORM pg_advisory_xact_lock(193700, 175);
    DELETE FROM plan.project_schedule p WHERE p.account = v_account AND NOT EXISTS (
        SELECT FROM jsonb_to_recordset(p_schedules) s(project text) WHERE s.project = p.project
    );
    v_changed := FOUND;
    INSERT INTO plan.project_schedule AS p (account, project, anchor, people)
    SELECT v_account, s.project, s.anchor, coalesce(s.people, '{}')
    FROM jsonb_to_recordset(p_schedules) s(project text, anchor date, people jsonb)
    ON CONFLICT (account, project) DO UPDATE SET anchor = EXCLUDED.anchor, people = EXCLUDED.people
    WHERE (p.anchor, p.people) IS DISTINCT FROM (EXCLUDED.anchor, EXCLUDED.people);
    v_changed := v_changed OR FOUND;
    UPDATE graph.node n SET properties = n.properties || '{"active":false}'::jsonb
    WHERE n.account = v_account AND n.kind = 'plan_resource' AND n.properties->'active' = 'true'::jsonb
      AND NOT EXISTS (
        SELECT FROM jsonb_to_recordset(p_schedules) s(project text, pools jsonb),
        jsonb_each(coalesce(s.pools, '{}')) pool(key, value)
        WHERE n.key = s.project || '/' || pool.key
    );
    v_changed := v_changed OR FOUND;
    INSERT INTO graph.node AS n (account, kind, key, name, properties)
    SELECT v_account, 'plan_resource', s.project || '/' || pool.key, pool.key,
        pool.value || jsonb_build_object('project', s.project, 'active', true)
    FROM jsonb_to_recordset(p_schedules) s(project text, pools jsonb), jsonb_each(coalesce(s.pools, '{}')) pool(key, value)
    ON CONFLICT (account, kind, key) DO UPDATE SET properties = EXCLUDED.properties
    WHERE n.properties IS DISTINCT FROM EXCLUDED.properties;
    IF v_changed OR FOUND THEN
        PERFORM plan.mark_all_now(v_account);
    END IF;
END
$$;
REVOKE ALL ON FUNCTION plan.replace_project_schedules(jsonb) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION plan.replace_project_schedules(jsonb) TO hub;

CREATE FUNCTION plan.schedule_requirements(p_account text, p_ticket bigint) RETURNS jsonb
    LANGUAGE sql STABLE SET search_path TO 'pg_catalog', 'pg_temp' AS $$
    SELECT coalesce(jsonb_object_agg(n.key, CASE WHEN n.retired_at IS NULL
        AND n.properties->'active' = 'true'::jsonb AND n.properties->>'project' = t.project
        AND (n.properties->'capacity')::numeric >= (e.properties->'units')::numeric
        THEN e.properties->'units' END), '{}'::jsonb)
    FROM graph.ticket gt JOIN public.tickets t ON t.seq = gt.ticket_seq
    JOIN plan.project_schedule p ON (p.account, p.project) = (gt.account, t.project)
    JOIN graph.edge e ON (e.account, e.src) = (gt.account, gt.node_id)
    JOIN graph.node n ON (n.account, n.id) = (e.account, e.dst)
    WHERE (gt.account, gt.ticket_seq) = (p_account, p_ticket)
      AND e.rel = 'requires_resource' AND e.state = 'confirmed' AND e.valid_to IS NULL
$$;
REVOKE ALL ON FUNCTION plan.schedule_requirements(text, bigint) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION plan.schedule_requirements(text, bigint) TO hub;

CREATE FUNCTION plan.schedule_readiness(p_account text, p_ticket bigint) RETURNS jsonb
    LANGUAGE sql STABLE SET search_path TO 'pg_catalog', 'pg_temp' AS $$
    SELECT jsonb_set(r, '{ccpm_missing}', CASE WHEN d = '{}'::jsonb THEN r->'ccpm_missing'
        WHEN EXISTS (SELECT FROM jsonb_each(d) WHERE value = 'null'::jsonb)
            THEN (r->'ccpm_missing') || '["resource_capacity"]'::jsonb
        ELSE (r->'ccpm_missing') - 'assignee' END)
    FROM plan.ticket_readiness(p_account, p_ticket) r, plan.schedule_requirements(p_account, p_ticket) d
$$;
REVOKE ALL ON FUNCTION plan.schedule_readiness(text, bigint) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION plan.schedule_readiness(text, bigint) TO hub;

CREATE FUNCTION plan.check_running_duration() RETURNS trigger
    LANGUAGE plpgsql SECURITY DEFINER SET search_path TO 'pg_catalog', 'pg_temp' AS $$
DECLARE
    v_ticket bigint := CASE WHEN TG_TABLE_NAME = 'tickets' THEN (to_jsonb(NEW)->>'seq')::bigint
                       ELSE (to_jsonb(NEW)->>'ticket_seq')::bigint END;
BEGIN
    IF (current_setting('hub.actor_kind', true), current_setting('hub.actor', true)) IN
        (('seed', 'seed:tickets'), ('service:jira', 'jira')) OR graph.scoped() THEN
        RETURN NULL;
    END IF;
    IF EXISTS (
        SELECT FROM public.tickets t JOIN plan.project_schedule p ON p.project = t.project
        LEFT JOIN plan.ticket_estimate e ON (e.account, e.ticket_seq) = (p.account, t.seq) AND e.valid_to IS NULL
        WHERE p.account = public.instance_account() AND t.seq = v_ticket AND t.status = 'doing'
          AND plan.project_schedule_enabled(p.account,p.project)
          AND (coalesce(e.remaining_hd, 0) <= 0 OR e.valid_from < coalesce((
            SELECT c.at FROM public.ticket_change c
            WHERE (c.account, c.ticket_seq) = (p.account, t.seq) AND c.field = 'status' AND c.new = '"doing"'::jsonb
            ORDER BY c.id DESC LIMIT 1
          ), t.created_at))
    ) THEN
        RAISE EXCEPTION 'in-progress work needs a current positive remaining duration'
            USING ERRCODE = 'P0R01', DETAIL = '["remaining_hd"]';
    END IF;
    RETURN NULL;
END
$$;
REVOKE ALL ON FUNCTION plan.check_running_duration() FROM PUBLIC, hub;
CREATE CONSTRAINT TRIGGER zz_running_duration AFTER UPDATE OF status, project ON public.tickets
    DEFERRABLE INITIALLY DEFERRED FOR EACH ROW
    WHEN ((OLD.status, OLD.project) IS DISTINCT FROM (NEW.status, NEW.project))
    EXECUTE FUNCTION plan.check_running_duration();
CREATE CONSTRAINT TRIGGER zz_running_duration_create AFTER INSERT ON public.tickets
    DEFERRABLE INITIALLY DEFERRED FOR EACH ROW WHEN (NEW.status = 'doing')
    EXECUTE FUNCTION plan.check_running_duration();
CREATE CONSTRAINT TRIGGER running_duration AFTER INSERT OR UPDATE OF valid_to ON plan.ticket_estimate
    DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION plan.check_running_duration();

CREATE FUNCTION plan.check_project_scope() RETURNS trigger
    LANGUAGE plpgsql SET search_path TO 'pg_catalog', 'pg_temp' AS $$
DECLARE
    v_missing jsonb;
BEGIN
    IF NOT EXISTS (
        SELECT FROM public.tickets t JOIN plan.project_schedule p ON (p.account,p.project) = (NEW.account,t.project)
        WHERE t.seq = NEW.root_seq
    ) THEN
        RETURN NULL;
    END IF;
    WITH RECURSIVE children(seq, node_id, parent) AS (
        SELECT t.ticket_seq, t.node_id, NULL::bigint FROM graph.ticket t
        WHERE (t.account,t.ticket_seq) = (NEW.account,NEW.root_seq)
        UNION
        SELECT t.ticket_seq, t.node_id, c.seq FROM children c
        JOIN graph.edge e ON (e.account,e.dst) = (NEW.account,c.node_id)
        JOIN graph.ticket t ON (t.account,t.node_id) = (e.account,e.src)
        WHERE e.rel = 'part_of' AND e.state = 'confirmed' AND e.valid_to IS NULL
    ), leaves AS (
        SELECT c.seq,t.code FROM children c JOIN public.tickets t ON t.seq = c.seq
        WHERE t.status IN ('open','doing') AND NOT EXISTS (SELECT FROM children b WHERE b.parent = c.seq
            AND NOT EXISTS (SELECT FROM graph.edge e WHERE (e.account,e.src) = (NEW.account,b.node_id)
                AND e.rel = 'duplicates' AND e.state = 'confirmed' AND e.valid_to IS NULL))
          AND NOT EXISTS (SELECT FROM graph.edge e WHERE (e.account,e.src) = (NEW.account,c.node_id)
              AND e.rel = 'duplicates' AND e.state = 'confirmed' AND e.valid_to IS NULL)
    )
    SELECT jsonb_agg(jsonb_build_object('code',l.code,'missing',r.missing) ORDER BY l.seq) INTO v_missing
    FROM leaves l CROSS JOIN LATERAL (SELECT plan.schedule_readiness(NEW.account,l.seq)->'ccpm_missing' AS missing) r
    WHERE r.missing <> '[]'::jsonb;
    IF v_missing IS NOT NULL THEN
        RAISE EXCEPTION 'configured scope has unready work' USING ERRCODE = 'PLADM', DETAIL = v_missing::text;
    END IF;
    RETURN NULL;
END
$$;
CREATE CONSTRAINT TRIGGER project_scope_admission AFTER INSERT ON plan.scope
    DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION plan.check_project_scope();

CREATE FUNCTION plan.resource_demand_dirty() RETURNS trigger
    LANGUAGE plpgsql SET search_path TO 'pg_catalog', 'pg_temp' AS $$
BEGIN
    PERFORM plan.mark(NEW.account, plan.roots_of(NEW.account, ARRAY(
        SELECT ticket_seq FROM graph.ticket WHERE (account, node_id) = (NEW.account, NEW.src)
    )));
    RETURN NULL;
END
$$;
CREATE TRIGGER plan_resource_demand_dirty AFTER INSERT OR UPDATE ON graph.edge FOR EACH ROW
    WHEN (NEW.rel = 'requires_resource') EXECUTE FUNCTION plan.resource_demand_dirty();
CREATE CONSTRAINT TRIGGER plan_resource_demand_flush AFTER INSERT OR UPDATE ON graph.edge
    DEFERRABLE INITIALLY DEFERRED FOR EACH ROW WHEN (NEW.rel = 'requires_resource')
    EXECUTE FUNCTION plan.flush_dirty();

CREATE FUNCTION plan.record_schedule_event() RETURNS trigger
    LANGUAGE plpgsql SECURITY DEFINER SET search_path TO 'pg_catalog', 'pg_temp' AS $$
DECLARE
    v_account text := CASE WHEN TG_OP = 'DELETE' THEN OLD.account ELSE NEW.account END;
    v_root bigint;
    v_project text;
BEGIN
    IF graph.scoped() THEN RETURN NULL; END IF;
    IF TG_TABLE_NAME = 'current' THEN
        IF TG_OP = 'UPDATE' AND NEW.result->'end' IS NOT DISTINCT FROM OLD.result->'end' THEN RETURN NULL; END IF;
        v_root := NEW.root_seq;
        SELECT t.project INTO v_project FROM public.tickets t JOIN plan.project_schedule p ON (p.account,p.project) = (v_account,t.project)
        WHERE t.seq = v_root AND plan.project_schedule_enabled(p.account,p.project);
    ELSE
        v_project := CASE WHEN TG_OP = 'DELETE' THEN OLD.project ELSE NEW.project END;
        IF TG_TABLE_NAME = 'readiness_policy' AND NOT EXISTS (SELECT FROM plan.project_schedule p
            WHERE (p.account,p.project) = (v_account,v_project)) THEN RETURN NULL; END IF;
    END IF;
    INSERT INTO graph.event (account,kind,node_id)
    SELECT v_account, 'ticket', g.node_id FROM plan.scope s
    JOIN public.tickets t ON t.seq = s.root_seq
    JOIN graph.ticket g ON (g.account,g.ticket_seq) = (s.account,s.root_seq)
    WHERE (s.account,t.project) = (v_account,v_project) AND s.valid_to IS NULL
      AND (v_root IS NULL OR s.root_seq = v_root)
      AND NOT EXISTS (SELECT FROM graph.event e
          WHERE (e.account,e.xid,e.kind,e.node_id) = (v_account,pg_current_xact_id(),'ticket',g.node_id));
    RETURN NULL;
END
$$;
REVOKE ALL ON FUNCTION plan.record_schedule_event() FROM PUBLIC, hub;
CREATE TRIGGER record_schedule_event AFTER INSERT OR UPDATE OF result ON plan.current
    FOR EACH ROW EXECUTE FUNCTION plan.record_schedule_event();
CREATE TRIGGER record_schedule_event AFTER INSERT OR UPDATE OF anchor OR DELETE ON plan.project_schedule
    FOR EACH ROW EXECUTE FUNCTION plan.record_schedule_event();
CREATE TRIGGER record_schedule_event AFTER INSERT OR DELETE ON plan.readiness_policy
    FOR EACH ROW EXECUTE FUNCTION plan.record_schedule_event();
