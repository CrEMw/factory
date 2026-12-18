DO $guard$
BEGIN
    IF (current_database() !~ '^hub_(rehearsal|captures|owners|dispatch)_[0-9]+$' AND current_database() !~ '_native$')
       OR current_setting('hub.native_copy', true) IS DISTINCT FROM 'isolated' THEN
        RAISE EXCEPTION 'native cutover requires an isolated database copy';
    END IF;
END
$guard$;
SET LOCAL search_path=pg_catalog,pg_temp;
SET LOCAL timezone='UTC';
SET LOCAL datestyle='ISO, YMD';
SET LOCAL intervalstyle='iso_8601';
SET LOCAL extra_float_digits=3;
SET CONSTRAINTS ALL IMMEDIATE;

-- Retain SQL type and column order for imported base predicates. System
-- relations must never be selectable through the runtime predicate catalog.
ALTER TABLE datalog.predicate ADD COLUMN internal boolean NOT NULL DEFAULT false;
CREATE POLICY system_boundary ON datalog.predicate AS RESTRICTIVE TO hub
    USING (NOT internal) WITH CHECK (NOT internal);
CREATE POLICY system_boundary ON datalog.fact AS RESTRICTIVE TO hub
    USING (NOT starts_with(source_key,'legacy:internal:'))
    WITH CHECK (NOT starts_with(source_key,'legacy:internal:'));
CREATE TEMP TABLE layout ON COMMIT DROP AS
SELECT c.oid, n.nspname, c.relname, format('%I.%I',n.nspname,c.relname) AS src,
       c.relrowsecurity,has_table_privilege('hub',c.oid,'SELECT') AS readable,
       (SELECT string_agg('(' || qual || ')',' OR ') FROM pg_policies
        WHERE (schemaname,tablename)=(n.nspname,c.relname) AND cmd IN ('ALL','SELECT')
        AND roles=ARRAY['hub']::name[] AND permissive='PERMISSIVE') AS allow_read,
       (SELECT string_agg('(' || qual || ')',' AND ') FROM pg_policies
        WHERE (schemaname,tablename)=(n.nspname,c.relname) AND cmd IN ('ALL','SELECT')
        AND roles=ARRAY['hub']::name[] AND permissive='RESTRICTIVE') AS restrict_read,
       NULL::bigint AS pred, NULL::text AS decode
FROM pg_class c JOIN pg_namespace n ON n.oid=c.relnamespace
WHERE n.nspname IN ('graph','public','plan','sync','mailbox') AND c.relkind='r';
-- Retain the source checks and column defaults for the planning adapters.
CREATE TEMP TABLE plan_layout ON COMMIT DROP AS
SELECT l.src,l.relname,
    (SELECT string_agg(format('ALTER VIEW %s ALTER COLUMN %I SET DEFAULT %s;',l.src,a.attname,
            pg_get_expr(d.adbin,d.adrelid)),' ')
        FROM pg_attrdef d JOIN pg_attribute a ON (a.attrelid,a.attnum)=(d.adrelid,d.adnum)
        WHERE d.adrelid=l.oid) AS defaults,
    (SELECT string_agg(format('(%s) IS NOT FALSE',pg_get_expr(conbin,conrelid)),' AND ')
        FROM pg_constraint WHERE conrelid=l.oid AND contype='c') AS checks,
    (SELECT string_agg(format('%I IS NOT NULL',attname),' AND ') FROM pg_attribute
        WHERE attrelid=l.oid AND attnum>0 AND NOT attisdropped AND attnotnull) AS required,
    (SELECT string_agg(format('CASE WHEN x.%1$I IS NULL THEN ''0'' ELSE ''1''||x.%1$I::text END',attname),',' ORDER BY attnum)
        FROM pg_attribute WHERE attrelid=l.oid AND attnum>0 AND NOT attisdropped) AS encode
FROM layout l WHERE nspname='plan' AND relname IN ('ticket_estimate','ticket_wsjf','scope','baseline','current','fever_point','dirty');

-- Internal tuples include sensitive data. Import without emitting a second
-- public change stream. The original source journals are imported as relations.
ALTER TABLE datalog.predicate DISABLE TRIGGER record_event;
ALTER TABLE datalog.fact DISABLE TRIGGER record_event;
DO $copy$
DECLARE
    r record;
    home_id text := (SELECT id FROM graph.circle WHERE home);
    slots jsonb;
    encoded text;
    decoded text;
    pid bigint;
    key_expr text;
    mismatch boolean;
BEGIN
    IF (SELECT count(*) FROM layout) <> 73 OR EXISTS (
        SELECT FROM layout WHERE nspname||'.'||relname NOT IN (
            'graph.circle', 'graph.circle_member', 'graph.circle_node_anchor',
            'graph.circle_ontology', 'graph.circle_parent', 'graph.circle_policy_admin',
            'graph.circle_policy_classifying', 'graph.circle_policy_request', 'graph.circle_policy_state',
            'graph.component', 'graph.document', 'graph.edge',
            'graph.event', 'graph.event_cursor_key', 'graph.handoff_event',
            'graph.handoff_outbox', 'graph.meeting_capture', 'graph.meeting_knowledge_grant',
            'graph.meeting_occurrence', 'graph.meeting_series', 'graph.meeting_ticket',
            'graph.meeting_ticket_annotation', 'graph.meeting_ticket_mention', 'graph.meeting_write_grant_audit',
            'graph.node', 'graph.node_kind', 'graph.node_write_policy',
            'graph.ontology_admin', 'graph.ontology_edit_audit', 'graph.ontology_revision',
            'graph.person', 'graph.person_directory_identity', 'graph.person_login',
            'graph.property_definition', 'graph.property_validation_epoch', 'graph.rel_shape',
            'graph.ticket', 'graph.virtual_team_registration', 'mailbox.cursors',
            'mailbox.imports', 'mailbox.key_review', 'mailbox.keys',
            'mailbox.messages', 'plan.baseline', 'plan.current',
            'plan.dirty', 'plan.fever_point', 'plan.flow_stream',
            'plan.points_to_hd', 'plan.project_schedule', 'plan.readiness_policy',
            'plan.scope', 'plan.ticket_estimate', 'plan.ticket_wsjf',
            'plan.type_default_estimate', 'public._sqlx_migrations', 'public.document_ref',
            'public.document_repository', 'public.document_sync_grant', 'public.documents',
            'public.instance', 'public.legacy_imports', 'public.repository_document_sync_state',
            'public.ticket_change', 'public.ticket_documents', 'public.tickets',
            'sync.dirty', 'sync.jira_board_sprint', 'sync.jira_sprint_access',
            'sync.jira_sprint_issue', 'sync.jira_sprint_member', 'sync.jira_sprint_proof',
            'sync.jira_sprint_scope'
        )
    ) THEN
        RAISE EXCEPTION 'unexpected source relation set for native copy';
    END IF;
    FOR r IN SELECT * FROM layout ORDER BY src LOOP
        SELECT jsonb_agg(jsonb_build_object('name',attname,'type','string',
                'sqlType',format_type(atttypid,atttypmod)) ORDER BY attnum),
            string_agg(format('CASE WHEN x.%1$I IS NULL THEN ''0'' ELSE ''1'' || x.%1$I::text END',attname),',' ORDER BY attnum),
            -- Distinguish SQL NULL from empty text, bytea, JSON null and arrays.
            string_agg(format('CASE WHEN f.args->>%1$s <> ''0'' THEN substr(f.args->>%1$s,2)::%2$s END AS %3$I',
            idx,format_type(atttypid,atttypmod),attname),',' ORDER BY attnum)
        INTO slots,encoded,decoded FROM (SELECT *,row_number() OVER (ORDER BY attnum)-1 AS idx FROM pg_attribute
              WHERE attrelid=r.oid AND attnum>0 AND NOT attisdropped) a;
        INSERT INTO datalog.predicate(name,places,circle_labels,writer_circle,managed,internal)
          VALUES ('internal_'||r.nspname||'_'||r.relname,slots,ARRAY[home_id],home_id,true,true)
          RETURNING id INTO pid;
        EXECUTE format('INSERT INTO datalog.fact(predicate,args,circle_labels,writer_circle,source_key)
            SELECT $1,args,ARRAY[$2],$2,$3||row_number() OVER (PARTITION BY args)
            FROM (SELECT jsonb_build_array(%s) AS args FROM %s x) source',encoded,r.src)
          USING pid,home_id,'legacy:internal:'||r.src||':';
        EXECUTE format('WITH a AS (SELECT jsonb_build_array(%1$s) args FROM %2$s x),
              b AS (SELECT jsonb_build_array(%1$s) args FROM (SELECT %3$s FROM datalog.fact f WHERE f.predicate=$1) x)
              SELECT EXISTS ((TABLE a EXCEPT ALL TABLE b) UNION ALL (TABLE b EXCEPT ALL TABLE a))',encoded,r.src,decoded)
          INTO mismatch USING pid;
        IF mismatch THEN RAISE EXCEPTION 'tuple round trip failed for %',r.src; END IF;
        -- Keep point lookups used in the policy functions indexed. These
        -- expressions are identical to the columns decoded by the views.
        FOR key_expr IN
            SELECT format('CREATE INDEX ON datalog.fact ((CASE WHEN args->>%1$s <> ''0'' THEN substr(args->>%1$s,2)::%2$s END)) WHERE predicate=%3$s',
                idx,format_type(atttypid,atttypmod),pid)
            FROM (SELECT *,row_number() OVER (ORDER BY attnum)-1 AS idx FROM pg_attribute
                  WHERE attrelid=r.oid AND attnum>0 AND NOT attisdropped) a
            WHERE (r.src,attname) IN (('graph.node','id'),
                ('graph.node_kind','kind'),('graph.rel_shape','rel'),('graph.ticket','ticket_seq'),
                ('graph.ticket','node_id'),('graph.meeting_capture','node_id'),('public.tickets','seq'))
        LOOP
            EXECUTE key_expr;
        END LOOP;
        UPDATE layout SET pred=pid, decode=decoded WHERE oid=r.oid;
    END LOOP;
END
$copy$;
ALTER TABLE datalog.predicate ENABLE TRIGGER record_event;
ALTER TABLE datalog.fact ENABLE TRIGGER record_event;
ANALYZE datalog.fact;
-- Evaluate the common node-kind membership once. Retain the full meeting
-- checks and every restrictive policy. A custom node_readable keeps its body.
UPDATE layout SET allow_read=$access$
    CASE WHEN kind IN ('meeting_series','meeting','transcript')
         THEN graph.node_readable(account,kind,id,key,circle_labels)
         ELSE graph.fact_visible(circle_labels) AND (account,kind) IN
              (SELECT k.account,k.kind FROM graph.node_kind k
               WHERE k.account=(SELECT public.instance_account()) AND graph.visible(k.circle_labels))
    END
$access$
WHERE src='graph.node' AND allow_read='(graph.node_readable(account, kind, id, key, circle_labels))'
  AND (SELECT md5(prosrc) FROM pg_proc WHERE oid='graph.node_readable(text,text,bigint,text,text[])'::regprocedure)
      ='c148576899beb2f267f61a5aae4ba587';

-- The original ticket_scope predicate tests one ticket at a time. Compute
-- exactly the same visible ticket set once instead of rescanning every node
-- in every ticket check. Do not overwrite any installation-specific policy.
UPDATE layout SET allow_read='seq IN (SELECT ticket_seq FROM graph.ticket WHERE account=public.instance_account())'
WHERE src='public.tickets' AND allow_read='(graph.ticket_visible(seq))';

-- This is the read arm of meeting_evidence_access. The protected ticket
-- view already requires a readable graph.node for the same account and ID.
UPDATE layout SET allow_read='(account,series,occurrence,capture_id) IN
    (SELECT account,series,occurrence,external_id FROM graph.meeting_capture)
    AND (ticket_seq IS NULL OR (account,ticket_seq) IN (SELECT account,ticket_seq FROM graph.ticket))'
WHERE src='graph.meeting_ticket'
  AND allow_read='(graph.meeting_evidence_access(account, series, occurrence, capture_id, ticket_seq, false))';

-- Keep the source visibility test and its caller-side row restrictions on
-- read-only typed views. Restore policies dropped with the old source views.
CREATE TEMP TABLE filters ON COMMIT DROP AS
SELECT polrelid::regclass::text AS target,polname,pg_get_expr(polqual,polrelid) AS body
FROM pg_policy WHERE (polrelid,polname) IN
    (('datalog.fact'::regclass,'audience'),('datalog.event'::regclass,'read'));
DO $replace$
DECLARE
    r record;
    condition text;
    plan_view text := pg_get_viewdef('datalog.plan_rows'::regclass);
    dispatch_view text := pg_get_viewdef('datalog.dispatch_rows'::regclass);
    ticket_view text := pg_get_viewdef('datalog.ticket_rows'::regclass);
    proof_view text := pg_get_viewdef('datalog.handoff_proof_rows'::regclass);
    edge_view text := pg_get_viewdef('graph.edge_v'::regclass);
    baseline_view text := pg_get_viewdef('plan.baseline_live'::regclass);
    flow_view text := pg_get_viewdef('plan.flow_stream_live'::regclass);
BEGIN
    -- Fail on any unrecognized dependency. Never cascade to client objects.
    DROP POLICY audience ON datalog.fact;
    DROP POLICY read ON datalog.event;
    DROP VIEW datalog.graph_rows, datalog.plan_rows, datalog.ticket_rows, datalog.handoff_proof_rows, datalog.dispatch_rows, datalog.graph_input, graph.edge_v, plan.baseline_live, plan.flow_stream_live;
    ALTER TABLE datalog.fact DROP CONSTRAINT fact_writer_circle_fkey;
    ALTER TABLE datalog.predicate DROP CONSTRAINT predicate_writer_circle_fkey;
    DROP FUNCTION graph.check_property(graph.property_definition,jsonb),
        graph.check_property_descriptor(graph.property_definition),
        graph.native_property_before_capacity(graph.property_definition),
        graph.native_property_before_flow(graph.property_definition),
        graph.native_property_definition(graph.property_definition),
        graph.property_applies(graph.property_definition,text[]),
        graph.validate_definition_rows(graph.property_definition),mailbox.review_key(text,text);
    EXECUTE 'DROP TABLE '||(SELECT string_agg(src,',') FROM layout);
    DROP TABLE datalog.graph_epoch,datalog.graph_dirty;
    DROP FUNCTION datalog.mark_graph(),datalog.flush_graph(),datalog.reconcile_graph();
    FOR r IN SELECT * FROM layout LOOP
        EXECUTE format('CREATE VIEW %s WITH (security_barrier=true) AS SELECT %s FROM datalog.fact f WHERE f.predicate=%s',r.src,r.decode,r.pred);
        EXECUTE format('REVOKE ALL ON %s FROM PUBLIC,hub,hub_web',r.src);
    END LOOP;
    FOR r IN SELECT * FROM layout WHERE readable LOOP
        IF r.relrowsecurity THEN
            condition := format('current_user=%L OR ((%s) AND (%s))',current_user,
                coalesce(r.allow_read,'false'),coalesce(r.restrict_read,'true'));
            EXECUTE format('CREATE OR REPLACE VIEW %s WITH (security_barrier=true) AS
                SELECT * FROM (SELECT %s FROM datalog.fact f WHERE f.predicate=%s) %I WHERE %s',
                r.src,r.decode,r.pred,r.relname,condition);
        END IF;
        EXECUTE format('GRANT SELECT ON %s TO hub',r.src);
    END LOOP;
    EXECUTE 'CREATE VIEW datalog.plan_rows WITH (security_invoker=true) AS '||plan_view;
    REVOKE ALL ON datalog.plan_rows FROM PUBLIC,hub_web;
    GRANT SELECT ON datalog.plan_rows TO hub;
    EXECUTE 'CREATE VIEW datalog.dispatch_rows WITH (security_invoker=true) AS '||dispatch_view;
    REVOKE ALL ON datalog.dispatch_rows FROM PUBLIC,hub_web;
    GRANT SELECT ON datalog.dispatch_rows TO hub;
    EXECUTE 'CREATE VIEW datalog.ticket_rows WITH (security_invoker=true) AS '||ticket_view;
    REVOKE ALL ON datalog.ticket_rows FROM PUBLIC,hub_web;
    GRANT SELECT ON datalog.ticket_rows TO hub;
    EXECUTE 'CREATE VIEW datalog.handoff_proof_rows WITH (security_invoker=true) AS '||proof_view;
    REVOKE ALL ON datalog.handoff_proof_rows FROM PUBLIC,hub_web;
    GRANT SELECT ON datalog.handoff_proof_rows TO hub;
    EXECUTE 'CREATE VIEW graph.edge_v WITH (security_invoker=true) AS '||edge_view;
    EXECUTE 'CREATE VIEW plan.baseline_live WITH (security_invoker=true) AS '||baseline_view;
    EXECUTE 'CREATE VIEW plan.flow_stream_live AS '||flow_view;
    REVOKE ALL ON plan.flow_stream_live FROM PUBLIC,hub,hub_web;
    GRANT SELECT ON graph.edge_v,plan.baseline_live TO hub;
END
$replace$;

CREATE FUNCTION graph.property_applies(definition graph.property_definition, target text[]) RETURNS boolean
    LANGUAGE sql STABLE SET search_path TO 'pg_catalog', 'pg_temp' AS $$
    SELECT graph.scope_applies(definition.circle_labels, target)
        AND (NOT definition.delegated OR graph.scope_applies(target, definition.circle_labels))
$$;

REVOKE ALL ON FUNCTION graph.property_applies(graph.property_definition, text[]) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION graph.property_applies(graph.property_definition, text[]) TO hub;

-- Evaluate each source policy once per statement, even for nested-loop joins.
CREATE VIEW datalog.graph_input WITH (security_invoker = true) AS
WITH visible_meeting_capture AS MATERIALIZED (TABLE graph.meeting_capture),
visible_meeting_occurrence AS MATERIALIZED (TABLE graph.meeting_occurrence),
visible_meeting_series AS MATERIALIZED (TABLE graph.meeting_series),
visible_meeting_ticket AS MATERIALIZED (TABLE graph.meeting_ticket),
visible_ticket AS MATERIALIZED (TABLE graph.ticket),
visible_tickets AS MATERIALIZED (TABLE public.tickets),
visible_edge AS MATERIALIZED (TABLE graph.edge),
nodes AS MATERIALIZED (
    SELECT n.id, n.account, n.kind, n.writer_circle, graph.short_id(n.id) AS ref,
           graph.canonical_edge_labels(n.circle_labels || n.writer_circle) AS labels,
           coalesce(n.work_owner,c.private_owner) AS owner
    FROM graph.node n LEFT JOIN visible_meeting_capture c ON (n.account,n.id)=(c.account,c.node_id)
    WHERE n.account=public.instance_account() AND n.retired_at IS NULL
      AND cardinality(n.circle_labels)>0 AND n.writer_circle IS NOT NULL
      AND (n.kind <> 'transcript' OR c.node_id IS NOT NULL)
), captures AS MATERIALIZED (
    SELECT m.ref AS meeting,t.ref AS part,c.series,c.occurrence,c.external_id,c.source,c.segments,
           graph.canonical_edge_labels(s.labels || m.labels || t.labels) AS labels,
           t.writer_circle,t.owner,'legacy:graph:capture:' || t.id AS src
    FROM visible_meeting_capture c
    JOIN visible_meeting_occurrence o USING (account,series,occurrence)
    JOIN visible_meeting_series r USING (account,series)
    JOIN nodes s ON s.id=r.node_id JOIN nodes m ON m.id=o.node_id JOIN nodes t ON t.id=c.node_id
    WHERE c.account=public.instance_account()
)
SELECT f.name,f.args,n.labels,n.writer_circle,n.owner AS private_owner,
       'legacy:graph:node:' || n.id AS source_key
FROM nodes n CROSS JOIN LATERAL (VALUES
    ('hub_node',jsonb_build_array(n.ref)),
    ('hub_kind',jsonb_build_array(n.ref,n.kind))
) f(name,args)
UNION ALL
SELECT 'hub_edge',jsonb_build_array(a.ref,e.rel,b.ref),
       graph.canonical_edge_labels(e.circle_labels || e.writer_circle || a.labels || b.labels),
       e.writer_circle,coalesce(a.owner,b.owner),'legacy:graph:edge:' || e.id
FROM visible_edge e JOIN nodes a ON a.id=e.src JOIN nodes b ON b.id=e.dst
WHERE e.account=public.instance_account() AND e.state='confirmed' AND e.valid_to IS NULL
  AND cardinality(e.circle_labels)>0 AND e.writer_circle IS NOT NULL
  AND (a.owner IS NULL OR b.owner IS NULL OR a.owner=b.owner)
UNION ALL
SELECT 'hub_status',jsonb_build_array(n.ref,t.status),n.labels,n.writer_circle,n.owner,
       'legacy:graph:ticket:' || n.id
FROM nodes n JOIN visible_ticket g ON g.node_id=n.id JOIN visible_tickets t ON t.seq=g.ticket_seq
UNION ALL
SELECT 'hub_capture',jsonb_build_array(meeting,part,source,external_id),labels,writer_circle,owner,src
FROM captures
UNION ALL
SELECT 'hub_segment',jsonb_build_array(part,idx-1,cue->'start_ms',cue->'end_ms'),labels,writer_circle,owner,src
FROM captures CROSS JOIN LATERAL jsonb_array_elements(segments) WITH ORDINALITY AS segment(cue,idx)
UNION ALL
SELECT 'hub_evidence',jsonb_build_array(n.ref,c.part,e.segment_index,e.relation),
       graph.canonical_edge_labels(c.labels || n.labels),c.writer_circle,c.owner,c.src
FROM captures c JOIN visible_meeting_ticket e ON (e.series,e.occurrence,e.capture_id)=(c.series,c.occurrence,c.external_id)
JOIN visible_ticket g ON (g.account,g.ticket_seq)=(e.account,e.ticket_seq) JOIN nodes n ON n.id=g.node_id
WHERE e.account=public.instance_account() AND e.segment_index >= 0 AND e.segment_index < jsonb_array_length(c.segments);

-- Compare the complete tuple, not just its UUID. A changed value or revoked
-- source access hides old data and old journal payloads before the next refresh.
CREATE VIEW datalog.graph_rows WITH (security_invoker = true) AS
SELECT p.id AS predicate,v.args,i.labels AS circle_labels,i.writer_circle,i.private_owner,i.source_key
FROM datalog.graph_input i CROSS JOIN LATERAL (
    SELECT i.name,i.args
    UNION ALL SELECT 'hub_ticket_circle',jsonb_build_array(i.args->0,i.writer_circle) WHERE i.name='hub_status'
) v JOIN datalog.predicate p ON p.name=v.name AND p.managed
UNION ALL TABLE datalog.ticket_rows
UNION ALL TABLE datalog.dispatch_rows
UNION ALL TABLE datalog.handoff_proof_rows
UNION ALL TABLE datalog.plan_rows;
REVOKE ALL ON datalog.graph_input,datalog.graph_rows FROM PUBLIC,hub_web;
GRANT SELECT ON datalog.graph_input,datalog.graph_rows TO hub;

DO $policies$
BEGIN
    EXECUTE 'CREATE POLICY audience ON datalog.fact AS RESTRICTIVE TO hub USING ('||
        (SELECT body FROM filters WHERE polname='audience')||')';
    EXECUTE 'CREATE POLICY read ON datalog.event FOR SELECT TO hub USING ('||
        (SELECT body FROM filters WHERE polname='read')||')';
    IF EXISTS (SELECT FROM pg_tables WHERE schemaname IN ('graph','public','plan','sync','mailbox')) THEN
        RAISE EXCEPTION 'source table remains';
    END IF;
END
$policies$;

-- Only domain functions may mutate their system facts.
-- Serialize policy changes before looking up the revision or a replay.
CREATE FUNCTION datalog.set_control_fact(relation_name text, identity_fields text[], terms text[])
RETURNS integer LANGUAGE plpgsql SET search_path=pg_catalog,pg_temp AS $$
DECLARE
    pid bigint;
    scope text;
    prior datalog.fact;
    next_args jsonb;
BEGIN
    SELECT id,writer_circle INTO STRICT pid,scope FROM datalog.predicate
        WHERE internal AND name='internal_graph_'||relation_name;
    SELECT * INTO prior FROM datalog.fact f WHERE f.predicate=pid AND NOT EXISTS (
        SELECT FROM unnest(identity_fields) WITH ORDINALITY AS k(value,pos)
        WHERE f.args->>(pos::integer-1) IS DISTINCT FROM '1'||value
    ) FOR UPDATE;
    IF terms IS NOT NULL THEN
        SELECT jsonb_agg(coalesce('1'||term,'0') ORDER BY pos)
        INTO next_args FROM unnest(terms) WITH ORDINALITY AS t(term,pos);
    END IF;
    IF next_args IS NOT DISTINCT FROM prior.args THEN RETURN 0; END IF;
    IF prior.id IS NOT NULL THEN
        IF relation_name NOT IN ('circle_member','circle_policy_state','handoff_outbox','node') THEN
            RAISE EXCEPTION 'immutable control fact' USING ERRCODE='GRCFL';
        END IF;
        DELETE FROM datalog.fact WHERE id=prior.id;
    END IF;
    IF terms IS NOT NULL THEN
        INSERT INTO datalog.fact(predicate,args,circle_labels,writer_circle,source_key)
        VALUES(pid,next_args,ARRAY[scope],scope,'legacy:internal:graph.'||relation_name||':1');
    END IF;
    PERFORM set_config('hub.circle_epoch',
        (coalesce(nullif(current_setting('hub.circle_epoch', true), ''), '0')::bigint + 1)::text, true);
    RETURN 1;
END
$$;
REVOKE ALL ON FUNCTION datalog.set_control_fact(text,text[],text[]) FROM PUBLIC,hub,hub_web;
CREATE OR REPLACE FUNCTION graph.apply_circle_policy(p_expected_revision integer, p_request_key text, p_policy jsonb, target text) RETURNS jsonb
    LANGUAGE plpgsql SECURITY DEFINER SET search_path TO 'pg_catalog', 'pg_temp' AS $$
DECLARE
    actor text := current_setting('hub.actor', true);
    actor_kind text := current_setting('hub.actor_kind', true);
    meta jsonb := nullif(current_setting('hub.actor_meta', true), '')::jsonb;
    caller_id text;
    policy jsonb;
    prior graph.circle_policy_request;
    revision integer;
    changed integer := 0;
    item jsonb;
    principal text;
BEGIN
    IF actor IS NULL OR actor !~ '^user:[A-Za-z0-9_-]{1,128}$'
        OR actor_kind IS NULL OR actor_kind NOT IN ('human', 'agent')
        OR (actor_kind = 'agent' AND (jsonb_typeof(meta->'claim'->'why') IS DISTINCT FROM 'string'
                                    OR meta->'claim'->>'why' !~ '[^[:space:]]')) THEN
        RAISE EXCEPTION 'circle policy is not writable' USING ERRCODE = 'GRDEN';
    END IF;

    IF target IS NULL THEN RAISE EXCEPTION 'owner scope required' USING ERRCODE='GRDEN'; END IF;
    SELECT u.id INTO caller_id FROM auth."user" u
        WHERE u.id = substr(actor, 6) AND u."emailVerified" FOR SHARE;
    IF NOT FOUND THEN
        RAISE EXCEPTION 'circle policy is not writable' USING ERRCODE = 'GRDEN';
    END IF;

    IF current_setting('transaction_isolation') <> 'read committed'
        OR p_expected_revision IS NULL OR p_expected_revision < 0 OR p_request_key IS NULL
        OR p_request_key !~ '^[A-Za-z0-9][A-Za-z0-9._:-]{0,127}$' THEN
        RAISE EXCEPTION 'invalid circle policy request' USING ERRCODE = '22023';
    END IF;

    policy := graph.canonical_circle_policy(p_policy);
    PERFORM pg_advisory_xact_lock(hashtext('datalog.control'),0);
    SELECT s.revision INTO STRICT revision FROM graph.circle_policy_state s WHERE s.singleton;
    SELECT r.* INTO prior FROM graph.circle_policy_request r
    WHERE r.user_id = caller_id AND r.request_key = p_request_key;
    IF FOUND THEN
        IF (prior.expected_revision, prior.policy) IS DISTINCT FROM (p_expected_revision, policy) THEN
            RAISE EXCEPTION 'circle policy request conflicts with its recorded request' USING ERRCODE = 'GRCFL';
        END IF;
        RETURN jsonb_build_object('revision', prior.revision);
    END IF;
    IF p_expected_revision IS DISTINCT FROM revision THEN
        RAISE EXCEPTION 'circle policy revision conflict' USING ERRCODE = 'GRCFL';
    END IF;

    IF jsonb_array_length(policy->'circles') > 0 THEN
            -- Only a fresh, unanchored sibling under the home. No joining existing teams by name.
            IF target ~ '^([0-9]|node-)' OR EXISTS (SELECT FROM graph.node n WHERE graph.short_id(n.id) = target) OR EXISTS (SELECT FROM graph.circle WHERE id = target)
                OR NOT EXISTS (SELECT FROM graph.circle c WHERE c.home AND c.id = ANY(graph.visible_circles())
                  AND policy = graph.canonical_circle_policy(jsonb_build_object(
                    'circles', jsonb_build_array(jsonb_build_object('id', target, 'home', false)),
                    'parents', jsonb_build_array(jsonb_build_object('child', target, 'parent', c.id)),
                    'memberships', jsonb_build_array(jsonb_build_object('circle', target, 'userId', caller_id,
                        'isOwner', true, 'canWrite', true, 'canSchema', true, 'agentRead', true, 'agentWrite', true)))))
            THEN
                RAISE EXCEPTION 'invalid circle creation' USING ERRCODE = 'GRDEN';
            END IF;
        ELSIF NOT EXISTS (
            SELECT FROM graph.circle_member m JOIN graph.circle c ON c.id = m.circle
            WHERE m.circle = target AND m.principal = actor AND m.is_owner AND NOT c.home
              AND m.circle = ANY(graph.visible_circles())
              AND (actor_kind = 'human' OR (m.can_write AND m.agent_read AND m.agent_write))
              AND NOT EXISTS (SELECT FROM graph.circle_node_anchor WHERE circle = target AND node_kind = 'person')
        ) OR policy->'parents' <> '[]' OR policy->'classifyNodes' <> '[]' OR policy->'classifyEdges' <> '[]'
          OR jsonb_array_length(policy->'memberships') + jsonb_array_length(policy->'revokeMemberships') <> 1
          OR EXISTS (SELECT FROM jsonb_array_elements((policy->'memberships') || (policy->'revokeMemberships')) i
                     WHERE i->>'circle' <> target OR starts_with(i->>'userId', 'person-')
                        OR ((i->>'isOwner')::boolean AND NOT (i->>'canWrite')::boolean)
                        OR ((i->>'agentWrite')::boolean AND NOT (i->>'agentRead')::boolean))
        THEN
            RAISE EXCEPTION 'circle ownership required' USING ERRCODE = 'GRDEN';
    END IF;
    -- A membership also exposes ancestors. Only an installation operator can expand that audience.
    IF EXISTS (
        SELECT FROM jsonb_array_elements(policy->'memberships') i
        WHERE NOT graph.circle_ancestors(ARRAY(SELECT parent FROM graph.circle_parent WHERE child = target))
            <@ graph.member_visible_circles('user:' || (i->>'userId'),
                CASE WHEN (i->>'agentRead')::boolean THEN 'agent' ELSE 'human' END)
    ) THEN
        RAISE EXCEPTION 'parent access required' USING ERRCODE = 'GRDEN';
    END IF;
    IF jsonb_array_length(policy->'circles') > 0 THEN
        PERFORM datalog.set_control_fact('circle',ARRAY[target],ARRAY[target,'false']);
        PERFORM datalog.set_control_fact('circle_parent',ARRAY[target],ARRAY[target,policy#>>'{parents,0,parent}']);
        PERFORM datalog.set_control_fact('circle_ontology',ARRAY[target],
            ARRAY[target,'c'||translate(left(md5(target),20),'0123456789','ghijklmnop'),'0']);
        changed := 1;
    END IF;
    FOR item IN SELECT value FROM jsonb_array_elements(policy->'memberships') LOOP
        PERFORM FROM auth."user" WHERE id=item->>'userId' FOR KEY SHARE;
        IF NOT FOUND THEN RAISE EXCEPTION 'unknown principal' USING ERRCODE='22023'; END IF;
        principal := graph.circle_policy_member_principal(target,item->>'userId');
        changed := changed + datalog.set_control_fact('circle_member',ARRAY[target,principal],
            ARRAY[target,principal,item->>'canWrite',item->>'agentRead',item->>'canSchema',
                  item->>'isOwner',coalesce(item->>'agentWrite','false')]);
    END LOOP;
    FOR item IN SELECT value FROM jsonb_array_elements(policy->'revokeMemberships') LOOP
        principal := graph.circle_policy_member_principal(target,item->>'userId');
        changed := changed + datalog.set_control_fact('circle_member',ARRAY[target,principal],NULL);
    END LOOP;
    IF NOT EXISTS (SELECT FROM graph.circle_member m WHERE circle=target AND is_owner AND can_write AND m.principal LIKE 'user:%') THEN
        RAISE EXCEPTION 'circle requires an owner' USING ERRCODE='GRDEN';
    END IF;
    IF changed > 0 THEN
        revision := revision + 1;
        PERFORM datalog.set_control_fact('circle_policy_state',ARRAY['true'],ARRAY['true',revision::text]);
    END IF;
    PERFORM datalog.set_control_fact('circle_policy_request',ARRAY[caller_id,p_request_key],
        ARRAY[caller_id,p_request_key,p_expected_revision::text,revision::text,policy::text,actor_kind,meta::text,clock_timestamp()::text]);
    RETURN jsonb_build_object('revision',revision);
END
$$;

-- Serialize the compare-and-set with receipt uniqueness. The transition
-- evidence and its owner stay on the original journal relation.
CREATE FUNCTION datalog.advance_dispatch(h bigint, dest text, target text, action text, p_input jsonb)
RETURNS void LANGUAGE plpgsql SECURITY DEFINER SET search_path=pg_catalog,pg_temp AS $$
DECLARE
    n graph.node;
    o graph.handoff_outbox;
    src text;
    next_state text;
    proof text := p_input->'evidence'->0->>'source_ref';
    terms text[];
BEGIN
    PERFORM pg_advisory_xact_lock(hashtext('datalog.dispatch'),0);
    SELECT * INTO STRICT n FROM graph.node WHERE id=h;
    SELECT * INTO STRICT o FROM graph.handoff_outbox WHERE node_id=h;
    src := 'legacy:graph:dispatch:'||n.id;
    IF NOT coalesce(n.work_owner=graph.work_principal() AND n.writer_circle=target
       AND graph.work_ticket_readable(n.account,n.work_ticket)
       AND graph.writable(n.circle_labels,n.writer_circle)
       AND (SELECT count(*)=1 AND bool_and(args->>2=dest AND graph.fact_visible(circle_labels))
            FROM datalog.dispatch_rows WHERE source_key=src),false) THEN
        RAISE EXCEPTION 'dispatch unavailable' USING ERRCODE='GRDEN';
    END IF;
    next_state := CASE
        WHEN action='claim' AND o.state='queued' THEN 'dispatching'
        WHEN action='accepted' AND o.state='dispatching' AND length(p_input->>'receipt') BETWEEN 1 AND 512 THEN 'accepted'
        WHEN action='delivered' AND o.state IN ('dispatching','accepted') AND length(proof)>0
            AND p_input->'evidence'->0->>'kind'='delivery' THEN 'delivered'
        WHEN action='acknowledged' AND o.state='delivered' AND length(proof)>0
            AND p_input->'evidence'->0->>'kind'='acknowledgement' THEN 'acknowledged'
    END;
    IF next_state IS NULL OR action IS DISTINCT FROM p_input->>'transition'
       OR nullif(p_input->>'event_key','') IS NULL OR EXISTS (
           SELECT FROM graph.handoff_event WHERE node_id=h AND event_key=p_input->>'event_key'
       ) THEN RAISE EXCEPTION 'dispatch conflict' USING ERRCODE='GRCFL'; END IF;
    IF action='accepted' THEN
        o.receipt := p_input->>'receipt';
        IF EXISTS (SELECT FROM graph.handoff_outbox b WHERE b.receipt=o.receipt) THEN
            RAISE EXCEPTION 'dispatch conflict' USING ERRCODE='GRCFL';
        END IF;
        n.properties := n.properties || jsonb_build_object('receipt',o.receipt);
    END IF;
    n.properties := n.properties || jsonb_build_object('delivery_state',next_state);
    SELECT array_agg(CASE WHEN s->>'name'='properties' THEN n.properties::text
                          WHEN f.args->>(i::int-1)<>'0' THEN substr(f.args->>(i::int-1),2) END ORDER BY i)
    INTO terms FROM datalog.predicate p JOIN datalog.fact f ON f.predicate=p.id
    CROSS JOIN LATERAL jsonb_array_elements(p.places) WITH ORDINALITY AS slots(s,i)
    WHERE p.name='internal_graph_node' AND p.internal AND f.args->>0='1'||h::text;
    IF terms IS NULL THEN RAISE EXCEPTION 'missing handoff'; END IF;
    PERFORM datalog.set_control_fact('node',ARRAY[h::text],terms);
    PERFORM datalog.set_control_fact('handoff_outbox',ARRAY[h::text],ARRAY[h::text,next_state,o.receipt]);
    PERFORM datalog.set_control_fact('handoff_event',ARRAY[h::text,p_input->>'event_key'],
        ARRAY[h::text,p_input->>'event_key',action,p_input::text,n.work_owner,clock_timestamp()::text,
              nullif(current_setting('hub.actor_meta',true),'')]);
    DELETE FROM datalog.fact WHERE source_key=src;
    INSERT INTO datalog.fact(predicate,args,circle_labels,writer_circle,private_owner,source_key)
        SELECT * FROM datalog.dispatch_rows WHERE source_key=src
        UNION ALL SELECT * FROM datalog.handoff_proof_rows WHERE source_key=src||':'||(p_input->>'event_key');
END
$$;
REVOKE ALL ON FUNCTION datalog.advance_dispatch(bigint,text,text,text,jsonb) FROM PUBLIC,hub_web;
GRANT EXECUTE ON FUNCTION datalog.advance_dispatch(bigint,text,text,text,jsonb) TO hub;

-- Checked relations are writable only from the corresponding domain trigger.
-- Reuse the migration encoder so dates, arrays and bytea have identical round trips.
DO $plan$
DECLARE
    r record;
BEGIN
    FOR r IN TABLE plan_layout LOOP
        IF r.defaults IS NOT NULL THEN EXECUTE r.defaults; END IF;
        EXECUTE format('CREATE FUNCTION datalog.encode_plan(x %s) RETURNS jsonb
            LANGUAGE plpgsql SET search_path=pg_catalog,pg_temp AS $body$
            BEGIN
                IF NOT (SELECT %s AND %s FROM (SELECT (x).*) v) THEN
                    RAISE EXCEPTION ''invalid planning tuple'' USING ERRCODE=''23514'';
                END IF;
                RETURN jsonb_build_array(%s);
            END $body$',r.src,r.required,r.checks,r.encode);
        EXECUTE format('REVOKE ALL ON FUNCTION datalog.encode_plan(%s) FROM PUBLIC,hub,hub_web',r.src);
    END LOOP;
END
$plan$;

CREATE FUNCTION datalog.store_plan(rel text, keys text[], terms jsonb)
RETURNS void LANGUAGE plpgsql SET search_path=pg_catalog,pg_temp AS $$
DECLARE
    pid bigint;
    scope text;
BEGIN
    SELECT id,writer_circle INTO STRICT pid,scope FROM datalog.predicate
        WHERE name='internal_plan_'||rel AND internal;
    DELETE FROM datalog.fact f WHERE f.predicate=pid AND NOT EXISTS (
        SELECT FROM unnest(keys) WITH ORDINALITY AS k(value,pos)
        WHERE f.args->>(pos::integer-1) IS DISTINCT FROM '1'||value
    );
    INSERT INTO datalog.fact(predicate,args,circle_labels,writer_circle,source_key)
        VALUES(pid,terms,ARRAY[scope],scope,'legacy:internal:plan.'||rel||':1');
END
$$;
REVOKE ALL ON FUNCTION datalog.store_plan(text,text[],jsonb) FROM PUBLIC,hub,hub_web;

CREATE OR REPLACE FUNCTION plan.flush(p_account text DEFAULT NULL,p_root bigint DEFAULT NULL,p_done bigint DEFAULT NULL)
RETURNS void LANGUAGE plpgsql SECURITY DEFINER SET search_path=pg_catalog,pg_temp AS $$
DECLARE
    pending text[] := string_to_array(nullif(current_setting('plan.pending',true),''),',');
    home text := public.instance_account();
    root bigint;
    d plan.dirty;
BEGIN
    IF p_root IS NOT NULL AND (NOT graph.planner() OR p_account IS DISTINCT FROM home) THEN
        RAISE EXCEPTION 'planner required' USING ERRCODE='GRDEN';
    END IF;
    PERFORM set_config('plan.pending','',true);
    PERFORM pg_advisory_xact_lock(hashtext('datalog.plan'),0);
    FOR root IN SELECT DISTINCT split_part(k,'/',2)::bigint FROM unnest(pending || ARRAY[p_account||'/'||p_root]) k
        WHERE k IS NOT NULL AND split_part(k,'/',1)=home ORDER BY 1 LOOP
        SELECT * INTO d FROM plan.dirty WHERE account=home AND root_seq=root;
        IF NOT FOUND THEN d := ROW(home,root,0,0,now()); END IF;
        IF root=p_root THEN d.done := greatest(d.done,p_done); END IF;
        IF home||'/'||root = ANY(pending) THEN
            IF d.marked<=d.done THEN d.since:=now(); END IF;
            d.marked:=d.marked+1;
        END IF;
        PERFORM datalog.store_plan('dirty',ARRAY[home,root::text],datalog.encode_plan(d));
    END LOOP;
END
$$;

CREATE FUNCTION datalog.authorize_plan() RETURNS trigger
LANGUAGE plpgsql SET search_path=pg_catalog,pg_temp AS $$
DECLARE
    permitted boolean;
BEGIN
    PERFORM pg_advisory_xact_lock(hashtext('datalog.plan'),0);
    NEW.account := public.instance_account();
    IF TG_TABLE_NAME IN ('ticket_estimate','ticket_wsjf') THEN
        permitted := graph.ticket_writable(NEW.ticket_seq);
    ELSIF TG_TABLE_NAME IN ('scope','baseline') THEN
        permitted := graph.home_visible() AND graph.ticket_writable(NEW.root_seq)
            AND (TG_TABLE_NAME<>'baseline' OR plan.scope_within_root(NEW.root_seq));
    ELSE
        permitted := graph.planner() AND graph.ticket_visible(NEW.root_seq);
    END IF;
    IF NOT coalesce(permitted,false) THEN RAISE EXCEPTION 'plan write denied' USING ERRCODE='42501'; END IF;
    RETURN NEW;
END
$$;

CREATE FUNCTION datalog.save_plan() RETURNS trigger
LANGUAGE plpgsql SECURITY DEFINER SET search_path=pg_catalog,pg_temp AS $$
DECLARE
    keys text[];
    src text;
    pid bigint;
    prior record;
    who text[];
    metadata text[] := ARRAY['id','valid_from','valid_to','closed_by'];
BEGIN
    IF TG_TABLE_NAME IN ('ticket_estimate','ticket_wsjf') THEN
        who := plan.require_actor(ARRAY['human','agent']);
        NEW.actor := who[1];
        NEW.actor_kind := who[2];
        NEW.valid_from := now();
        NEW.valid_to := NULL;
        NEW.closed_by := NULL;
        EXECUTE format('SELECT * FROM plan.%I WHERE account=$1 AND ticket_seq=$2 AND valid_to IS NULL',TG_TABLE_NAME)
            INTO prior USING NEW.account,NEW.ticket_seq;
        IF prior.id IS NOT NULL THEN
            IF to_jsonb(prior)-metadata=to_jsonb(NEW)-metadata THEN RETURN prior; END IF;
            prior.valid_to := NEW.valid_from;
            prior.closed_by := NEW.actor;
            EXECUTE format('SELECT datalog.store_plan($1,$2,datalog.encode_plan(jsonb_populate_record(NULL::plan.%I,$3)))',TG_TABLE_NAME)
                USING TG_TABLE_NAME::text,ARRAY[prior.id::text],to_jsonb(prior);
        END IF;
    END IF;
    IF TG_TABLE_NAME IN ('current','fever_point') THEN
        keys := ARRAY[NEW.account,NEW.root_seq::text];
        IF TG_TABLE_NAME='fever_point' THEN
            keys := keys || ARRAY[NEW.day::text,NEW.buffer_key];
        END IF;
    ELSE
        IF TG_OP='INSERT' THEN
            EXECUTE format('SELECT coalesce(max(id),0)+1 FROM plan.%I',TG_TABLE_NAME) INTO NEW.id;
        END IF;
        keys := ARRAY[NEW.id::text];
    END IF;
    PERFORM datalog.store_plan(TG_TABLE_NAME,keys,datalog.encode_plan(NEW));
    IF TG_OP='INSERT' AND TG_TABLE_NAME IN ('ticket_estimate','ticket_wsjf') THEN
        SELECT 'legacy:graph:plan:'||n.id INTO STRICT src
        FROM graph.ticket t JOIN graph.node n ON n.id=t.node_id
        WHERE (t.account,t.ticket_seq)=(NEW.account,NEW.ticket_seq);
        SELECT id INTO STRICT pid FROM datalog.predicate
        WHERE name=CASE WHEN TG_TABLE_NAME='ticket_estimate' THEN 'hub_effort' ELSE 'hub_delay' END AND managed;
        DELETE FROM datalog.fact WHERE source_key=src AND predicate=pid;
        INSERT INTO datalog.fact(predicate,args,circle_labels,writer_circle,private_owner,source_key)
            SELECT * FROM datalog.plan_rows WHERE source_key=src AND predicate=pid;
        PERFORM plan.mark_now(NEW.account,plan.roots_of(NEW.account,ARRAY[NEW.ticket_seq]));
    ELSIF TG_TABLE_NAME IN ('scope','baseline') THEN
        PERFORM plan.mark_now(NEW.account,ARRAY[NEW.root_seq]);
    END IF;
    RETURN NEW;
END
$$;
REVOKE ALL ON FUNCTION datalog.authorize_plan(),datalog.save_plan() FROM PUBLIC,hub,hub_web;

DO $views$
DECLARE
    r record;
    events text;
BEGIN
    FOR r IN SELECT * FROM plan_layout WHERE relname<>'dirty' LOOP
        events := 'INSERT';
        IF r.relname='scope' THEN
            events := 'INSERT OR UPDATE';
            EXECUTE format('GRANT UPDATE(valid_to) ON %s TO hub',r.src);
            CREATE TRIGGER c_version INSTEAD OF INSERT OR UPDATE ON plan.scope FOR EACH ROW
                EXECUTE FUNCTION plan.version_guard('root_seq','human,agent');
        ELSIF r.relname IN ('current','fever_point') THEN
            EXECUTE format('CREATE TRIGGER b_service INSTEAD OF INSERT ON %s FOR EACH ROW
                EXECUTE FUNCTION plan.service_guard()',r.src);
        END IF;
        EXECUTE format('CREATE TRIGGER a_auth INSTEAD OF %s ON %s FOR EACH ROW EXECUTE FUNCTION datalog.authorize_plan()',events,r.src);
        EXECUTE format('CREATE TRIGGER d_store INSTEAD OF %s ON %s FOR EACH ROW EXECUTE FUNCTION datalog.save_plan()',events,r.src);
        EXECUTE format('GRANT INSERT ON %s TO hub',r.src);
    END LOOP;
END
$views$;
CREATE TRIGGER b_scope INSTEAD OF INSERT ON plan.scope FOR EACH ROW EXECUTE FUNCTION plan.scope_guard();
CREATE TRIGGER e_admission INSTEAD OF INSERT ON plan.scope FOR EACH ROW EXECUTE FUNCTION plan.check_project_scope();
CREATE TRIGGER b_baseline INSTEAD OF INSERT ON plan.baseline FOR EACH ROW EXECUTE FUNCTION plan.baseline_guard();
CREATE TRIGGER e_downstream INSTEAD OF INSERT ON plan.current FOR EACH ROW EXECUTE FUNCTION plan.current_dirty();
