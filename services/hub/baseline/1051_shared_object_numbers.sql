-- One counter numbers tickets and every other graph object. A ticket node takes the ticket number, a node that held
-- a ticket number moves above every used number, and the rest keep theirs. Object numbers in Datalog replace the
-- Crockford spelling of scope_id, which stays only as an input alias.
LOCK TABLE public.tickets, graph.node, graph.edge, datalog.fact, datalog.event IN ACCESS EXCLUSIVE MODE;

CREATE TEMP TABLE moved (old bigint PRIMARY KEY, new bigint NOT NULL UNIQUE) ON COMMIT DROP;
INSERT INTO moved
SELECT node_id, ticket_seq FROM graph.ticket WHERE node_id <> ticket_seq
UNION ALL
SELECT n.id, row_number() OVER (ORDER BY n.id) + greatest(
        (SELECT max(id) FROM graph.node), (SELECT max(seq) FROM public.tickets), (SELECT last_value FROM public.tickets_seq_seq))
FROM graph.node n JOIN public.tickets t ON t.seq = n.id
WHERE NOT EXISTS (SELECT FROM graph.ticket g WHERE g.node_id = n.id);
ANALYZE moved;

-- Old public spellings of every node and edge, for the facts below.
CREATE TEMP TABLE refs (ref text PRIMARY KEY, id bigint NOT NULL) ON COMMIT DROP;
INSERT INTO refs
SELECT datalog.public_id(n.scope_id), coalesce(m.new, n.id) FROM graph.node n LEFT JOIN moved m ON m.old = n.id
UNION ALL SELECT datalog.public_id(e.scope_id), e.id FROM graph.edge e;
ANALYZE refs;

DO $$
DECLARE
    -- Columns that hold a node number, with or without a foreign key.
    cols constant text[][] := ARRAY[
        ['graph.node', 'id'], ['graph.node', 'meeting_parent_id'], ['graph.node', 'work_ticket'],
        ['graph.edge', 'src'], ['graph.edge', 'dst'],
        ['graph.component', 'node_id'], ['graph.document', 'node_id'], ['graph.person', 'node_id'],
        ['graph.ticket', 'node_id'], ['graph.meeting_series', 'node_id'], ['graph.meeting_occurrence', 'node_id'],
        ['graph.meeting_capture', 'node_id'], ['graph.circle_node_anchor', 'node_id'],
        ['graph.handoff_outbox', 'node_id'], ['graph.handoff_event', 'node_id'],
        ['graph.event', 'node_id'], ['graph.event', 'other_node_id'],
        ['graph.meeting_write_grant_audit', 'meeting_id']];
    col text[];
    command text;
    restore text[];
BEGIN
    -- Adding the same foreign keys back checks every reference. Triggers stay off so the move writes no events.
    SELECT array_agg(format('ALTER TABLE %s ADD CONSTRAINT %I %s', c.conrelid::regclass, c.conname, pg_get_constraintdef(c.oid)))
    INTO restore FROM pg_constraint c
    WHERE c.contype = 'f' AND EXISTS (
        SELECT FROM generate_subscripts(cols, 1) i
        JOIN pg_attribute a ON a.attrelid = cols[i][1]::regclass AND a.attname = cols[i][2]
        WHERE (c.conrelid = a.attrelid AND a.attnum = ANY (c.conkey)) OR (c.confrelid = a.attrelid AND a.attnum = ANY (c.confkey)));
    FOREACH command IN ARRAY restore LOOP
        EXECUTE regexp_replace(command, ' ADD CONSTRAINT (\S+) .*', ' DROP CONSTRAINT \1');
    END LOOP;
    FOR command IN
        SELECT format('ALTER TABLE %s %%s TRIGGER %I', tgrelid::regclass, tgname) FROM pg_trigger
        WHERE NOT tgisinternal AND tgenabled = 'O'
          AND tgrelid IN (SELECT cols[i][1]::regclass FROM generate_subscripts(cols, 1) i)
    LOOP
        EXECUTE format(command, 'DISABLE');
        restore := restore || format(command, 'ENABLE');
    END LOOP;
    ALTER TABLE graph.node ALTER COLUMN id DROP IDENTITY;

    -- Work record keys hash the ticket node, and keys of meeting children contain the meeting node.
    UPDATE graph.node n SET key = encode(sha256(convert_to(jsonb_build_array(n.work_owner, m.new, k.source)::text, 'UTF8')), 'hex')
    FROM moved m, graph.node s CROSS JOIN LATERAL (SELECT CASE s.kind
        WHEN 'handoff' THEN s.properties->>'request_key'
        WHEN 'work_evidence' THEN concat('[', to_json(s.properties->>'evidence_kind'), ',', to_json(s.properties->>'source_ref'), ',',
            coalesce(to_json(s.properties->>'revision')::text, 'null'), ',', coalesce(to_json(s.properties->>'observed_at')::text, 'null'), ']')
        ELSE s.properties->>'source_ref' END AS source) k
    WHERE s.id = n.id AND m.old = n.work_ticket
      AND n.key = encode(sha256(convert_to(jsonb_build_array(n.work_owner, m.old, k.source)::text, 'UTF8')), 'hex');
    UPDATE graph.node n SET key = 'meeting:' || m.new || substr(n.key, length('meeting:' || m.old) + 1)
    FROM moved m WHERE m.old = n.meeting_parent_id AND starts_with(n.key, 'meeting:' || m.old || ':');

    -- Through negative numbers, so no unique index sees an old and a new number at once.
    FOREACH col SLICE 1 IN ARRAY cols LOOP
        EXECUTE format('UPDATE %1$s t SET %2$I = -m.new FROM moved m WHERE m.old = t.%2$I', col[1]::regclass, col[2]);
    END LOOP;
    FOREACH col SLICE 1 IN ARRAY cols LOOP
        EXECUTE format('UPDATE %1$s SET %2$I = -%2$I WHERE %2$I < 0', col[1]::regclass, col[2]);
    END LOOP;

    FOREACH command IN ARRAY restore LOOP
        EXECUTE command;
    END LOOP;
END
$$;

SELECT setval('public.tickets_seq_seq', greatest(used, 1), used > 0) FROM (SELECT greatest(
    (SELECT max(id) FROM graph.node), (SELECT max(seq) FROM public.tickets),
    (SELECT CASE WHEN is_called THEN last_value ELSE 0 END FROM public.tickets_seq_seq)) AS used) s;
ALTER TABLE graph.node ALTER COLUMN id SET DEFAULT nextval('public.tickets_seq_seq');

CREATE OR REPLACE FUNCTION graph.ticket_node()
 RETURNS trigger
 LANGUAGE plpgsql
 SET search_path TO 'pg_catalog', 'pg_temp'
AS $function$
DECLARE
    v_id bigint;
BEGIN
    INSERT INTO graph.node(id, kind, key) VALUES (NEW.seq, 'ticket', NEW.seq::text)
    ON CONFLICT (account, kind, key) DO NOTHING
    RETURNING id INTO v_id;
    IF v_id IS NULL THEN
        SELECT id INTO v_id FROM graph.node WHERE account = public.instance_account() AND kind = 'ticket' AND key = NEW.seq::text;
    END IF;
    INSERT INTO graph.ticket(node_id, ticket_seq) VALUES (v_id, NEW.seq)
    ON CONFLICT DO NOTHING;
    RETURN NULL;
END;
$function$;

-- The number in the short lowercase form GraphQL shows, or a scope_id spelling. Any other spelling names no node,
-- so one node cannot own two circles.
CREATE FUNCTION graph.circle_node_id(p_circle text) RETURNS bigint
    LANGUAGE plpgsql STABLE STRICT SET search_path TO 'pg_catalog', 'pg_temp' AS $$
DECLARE
    alphabet constant text := '0123456789abcdefghjkmnpqrstvwxyz';
    digits text := substr(p_circle, 6);
    number bigint := 0;
    found_id bigint;
BEGIN
    SELECT n.id INTO found_id FROM graph.node n
    WHERE n.account = public.instance_account() AND n.scope_id = graph.circle_node_uuid(p_circle);
    IF FOUND OR p_circle !~ '^node-(0[1-9][0-9]{1,10}|[1-9]|(?=[0-9]*[a-z])[1-9a-hjkmnp-tv-z][0-9a-hjkmnp-tv-z]{0,11})$' THEN
        RETURN found_id;
    END IF;
    FOR i IN 1..length(digits) LOOP
        number := number * 32 + strpos(alphabet, substr(digits, i, 1)) - 1;
    END LOOP;
    SELECT n.id INTO found_id FROM graph.node n WHERE n.account = public.instance_account() AND n.id = number;
    RETURN found_id;
END
$$;
REVOKE ALL ON FUNCTION graph.circle_node_id(text) FROM PUBLIC, hub, hub_web;

CREATE OR REPLACE FUNCTION graph.bind_circle_node()
 RETURNS trigger
 LANGUAGE plpgsql
 SECURITY DEFINER
 SET search_path TO 'pg_catalog', 'pg_temp'
AS $function$
DECLARE
    bound record;
BEGIN
    IF TG_WHEN = 'BEFORE' THEN
        -- Reject attempts to reinterpret a preexisting legacy circle, even on a no-op insert.
        IF EXISTS (SELECT FROM graph.circle WHERE id = NEW.id)
            AND NOT EXISTS (SELECT FROM graph.circle_node_anchor WHERE circle = NEW.id) THEN
            RAISE EXCEPTION 'circle ID is already in use by a legacy circle' USING ERRCODE = 'GRCFL';
        END IF;
        RETURN NEW;
    END IF;

    IF NEW.home THEN
        RAISE EXCEPTION 'an anchored circle cannot be the installation home' USING ERRCODE = 'GRCIR';
    END IF;
    SELECT n.account, n.id, n.kind INTO bound
    FROM graph.node n
    WHERE n.account = public.instance_account()
      AND n.id = graph.circle_node_id(NEW.id)
      AND n.retired_at IS NULL
      AND (n.kind = 'virtual_team' OR (n.kind = 'person' AND EXISTS (
          SELECT FROM graph.person p WHERE (p.account, p.node_id) = (n.account, n.id) AND NOT p.is_agent
      )))
    FOR SHARE OF n;
    IF NOT FOUND THEN
        RAISE EXCEPTION 'circle requires an active person or virtual team node' USING ERRCODE = 'GRCIR';
    END IF;
    INSERT INTO graph.circle_node_anchor (circle, account, node_id, node_kind)
    VALUES (NEW.id, bound.account, bound.id, bound.kind);
    RETURN NEW;
END
$function$;

CREATE OR REPLACE FUNCTION graph.circle_policy_member_principal(p_circle text, p_id text)
 RETURNS text
 LANGUAGE plpgsql
 STABLE STRICT
 SET search_path TO 'pg_catalog', 'pg_temp'
AS $function$
DECLARE
    direct_principal text := 'user:' || p_id;
    -- A roster keeps one stored spelling, whichever spelling the request used.
    roster_principal text := coalesce((SELECT 'person:' || substr(graph.circle_node_ref(n.scope_id), 6) FROM graph.node n
        WHERE n.id = graph.circle_node_id('node-' || substr(p_id, 8))), 'person:' || substr(p_id, 8));
BEGIN
    IF NOT starts_with(p_id, 'person-') OR (graph.circle_node_uuid('node-' || substr(p_id, 8)) IS NULL
        AND graph.circle_node_id('node-' || substr(p_id, 8)) IS NULL) THEN
        RETURN direct_principal;
    END IF;
    IF NOT EXISTS (SELECT FROM graph.circle_node_anchor a WHERE a.circle = p_circle
                   AND a.account = public.instance_account() AND a.node_kind = 'virtual_team') THEN
        -- Preserve ordinary direct grants made before this namespace was reserved for team rosters.
        IF EXISTS (SELECT FROM auth."user" WHERE id = p_id) OR EXISTS (
            SELECT FROM graph.circle_member m WHERE (m.circle, m.principal) = (p_circle, direct_principal)
        ) THEN
            RETURN direct_principal;
        END IF;
        RAISE EXCEPTION 'a roster entry requires an anchored virtual team' USING ERRCODE = 'GRCIR';
    END IF;
    IF EXISTS (SELECT FROM auth."user" WHERE id = p_id) AND NOT EXISTS (
        SELECT FROM graph.circle_member m WHERE (m.circle, m.principal) = (p_circle, roster_principal)
    ) THEN
        RAISE EXCEPTION 'roster ID conflicts with a Hub identity' USING ERRCODE = 'GRCFL';
    END IF;
    RETURN roster_principal;
END
$function$;

CREATE OR REPLACE FUNCTION graph.register_virtual_team(p_key text, p_name text, p_circle text)
 RETURNS TABLE(created boolean, id text, name text, label text, properties jsonb)
 LANGUAGE plpgsql
 SECURITY DEFINER
 SET search_path TO 'pg_catalog', 'pg_temp'
AS $function$
DECLARE
    actor text := current_setting('hub.actor', true);
    actor_kind text := current_setting('hub.actor_kind', true);
    meta jsonb := nullif(current_setting('hub.actor_meta', true), '')::jsonb;
    instance text := public.instance_account();
    team_key text := 'record:' || p_circle || ':' || lower(p_key COLLATE "C");
    team_name text := btrim(p_name);
    team_id bigint;
    request_tx xid8;
BEGIN
    IF actor IS NULL OR actor !~ '^user:[A-Za-z0-9_-]{1,128}$'
        OR actor_kind IS NULL OR actor_kind NOT IN ('human', 'agent')
        OR (actor_kind = 'agent' AND (jsonb_typeof(meta->'claim'->'why') IS DISTINCT FROM 'string'
                                    OR meta->'claim'->>'why' !~ '[^[:space:]]')) THEN
        RAISE EXCEPTION 'virtual team registration is not authorized' USING ERRCODE = 'GRDEN';
    END IF;
    PERFORM FROM graph.circle_policy_admin a JOIN auth."user" u ON u.id = a.user_id
    WHERE a.user_id = substr(actor, 6) AND u."emailVerified" FOR SHARE OF a, u;
    IF NOT FOUND THEN
        RAISE EXCEPTION 'virtual team registration is not authorized' USING ERRCODE = 'GRDEN';
    END IF;
    IF p_key IS NULL OR p_key !~ '^[A-Za-z0-9._:+-]{1,128}$' OR p_key IN ('.', '..')
        OR p_name IS NULL OR octet_length(team_name) NOT BETWEEN 1 AND 512 OR p_name ~ '[[:cntrl:]]'
        OR p_circle IS NULL OR p_circle !~ '^[a-z][a-z0-9_-]{0,62}$' THEN
        RAISE EXCEPTION 'invalid virtual team registration' USING ERRCODE = '22023';
    END IF;

    -- Keep policy membership and the write in the same authorization window.
    PERFORM FROM graph.circle_policy_state WHERE singleton FOR SHARE;
    IF NOT coalesce(p_circle = ANY(graph.visible_circles()), false) OR NOT EXISTS (
        SELECT FROM graph.node_kind k
        WHERE (k.account, k.kind) = (instance, 'virtual_team') AND graph.visible(k.circle_labels)
    ) THEN
        RAISE EXCEPTION 'virtual team registration is not authorized' USING ERRCODE = 'GRDEN';
    END IF;

    request_tx := pg_current_xact_id();
    INSERT INTO graph.virtual_team_registration VALUES (request_tx, instance, actor, p_circle, team_key);
    INSERT INTO graph.node AS n (account, kind, key, name, circle_labels, writer_circle)
    VALUES (instance, 'virtual_team', team_key, team_name, ARRAY[p_circle], p_circle)
    ON CONFLICT ON CONSTRAINT node_account_kind_key_key DO NOTHING RETURNING n.id INTO team_id;
    created := FOUND;
    DELETE FROM graph.virtual_team_registration WHERE tx = request_tx;

    IF NOT created THEN
        SELECT n.id INTO team_id FROM graph.node n
        WHERE (n.account, n.kind, n.key) = (instance, 'virtual_team', team_key)
          AND n.retired_at IS NULL AND (n.circle_labels, n.writer_circle) = (ARRAY[p_circle], p_circle)
          AND n.name = team_name AND n.properties = '{}'::jsonb;
        IF NOT FOUND THEN
            RAISE EXCEPTION 'virtual team key already exists with different content or scope' USING ERRCODE = 'GRCFL';
        END IF;
    END IF;

    id := team_id::text;
    name := team_name;
    label := 'virtual_team';
    properties := '{}'::jsonb;
    RETURN NEXT;
END
$function$;

-- Object references in facts are numbers.
CREATE OR REPLACE VIEW datalog.graph_input WITH (security_invoker = true) AS
WITH nodes AS MATERIALIZED (
    SELECT n.id, n.account, n.kind, n.writer_circle, n.scope_id, n.id AS ref,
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
SELECT 'hub_edge',jsonb_build_array(e.id,a.ref,e.rel,b.ref),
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

CREATE OR REPLACE VIEW datalog.dispatch_rows WITH (security_invoker=true) AS
SELECT p.id AS predicate,
       jsonb_build_array(n.id,o.state,d.properties->>'source_ref',n.writer_circle) AS args,
       graph.canonical_edge_labels(n.circle_labels || d.circle_labels || e.circle_labels ||
                                   ARRAY[n.writer_circle,d.writer_circle,e.writer_circle]) AS circle_labels,
       n.writer_circle,n.work_owner AS private_owner,'legacy:graph:dispatch:'||n.scope_id AS source_key
FROM graph.handoff_outbox o JOIN graph.node n ON n.id=o.node_id
JOIN graph.edge e ON e.src=n.id AND e.account=n.account AND e.rel='handoff_destination'
JOIN graph.node d ON d.id=e.dst AND d.account=n.account
JOIN datalog.predicate p ON p.name='hub_dispatch' AND p.managed
WHERE n.account=public.instance_account() AND n.kind='handoff' AND n.retired_at IS NULL
  AND d.kind='work_session' AND d.retired_at IS NULL AND d.work_owner=n.work_owner
  AND d.work_ticket=n.work_ticket AND d.properties->>'source_ref' IS NOT NULL
  AND e.state='confirmed' AND e.valid_to IS NULL
  AND cardinality(n.circle_labels)>0 AND cardinality(e.circle_labels)>0 AND cardinality(d.circle_labels)>0
  AND n.writer_circle IS NOT NULL AND e.writer_circle IS NOT NULL AND d.writer_circle IS NOT NULL;

CREATE OR REPLACE VIEW datalog.plan_rows WITH (security_invoker=true) AS
WITH inputs AS MATERIALIZED (
    SELECT account,ticket_seq,'hub_effort' AS name,jsonb_build_array(effort_sp) AS terms
    FROM plan.ticket_estimate WHERE valid_to IS NULL
    UNION ALL
    SELECT account,ticket_seq,'hub_delay',jsonb_build_array(business_value,time_criticality,risk_opportunity)
    FROM plan.ticket_wsjf WHERE valid_to IS NULL
)
SELECT p.id AS predicate,jsonb_build_array(n.id)||i.terms AS args,
       graph.canonical_edge_labels(n.circle_labels||n.writer_circle) AS circle_labels,
       n.writer_circle,n.work_owner AS private_owner,'legacy:graph:plan:'||n.scope_id AS source_key
FROM inputs i CROSS JOIN LATERAL (SELECT * FROM graph.ticket WHERE (account,ticket_seq)=(i.account,i.ticket_seq) OFFSET 0) t
CROSS JOIN LATERAL (SELECT * FROM graph.node WHERE (account,id)=(t.account,t.node_id) OFFSET 0) n
JOIN datalog.predicate p ON p.name=i.name AND p.managed
WHERE n.account=public.instance_account() AND n.retired_at IS NULL
    AND cardinality(n.circle_labels)>0 AND n.writer_circle IS NOT NULL;

UPDATE datalog.predicate SET places = jsonb_set(places, '{0,type}', '"number"')
WHERE managed AND name IN ('hub_node', 'hub_edge');

-- A text place that holds only object references becomes a number. One that mixes them with other text has no safe type.
DO $$
DECLARE
    place record;
BEGIN
    FOR place IN
        SELECT base.id, base.name, base.n, bool_and(r.id IS NOT NULL) AS pure
        FROM datalog.predicate p CROSS JOIN LATERAL generate_series(0, jsonb_array_length(p.places) - 1) i(n)
        -- A place typed by a kind shares the type of that kind's only place.
        LEFT JOIN datalog.predicate k ON k.name = p.places->i.n->>'type' AND jsonb_array_length(k.places) = 1
        CROSS JOIN LATERAL (SELECT coalesce(k.id, p.id) AS id, coalesce(k.name, p.name) AS name,
            CASE WHEN k.id IS NULL THEN i.n ELSE 0 END AS n) base
        JOIN datalog.fact f ON f.predicate = p.id LEFT JOIN refs r ON r.ref = f.args->>i.n
        WHERE NOT coalesce(k.managed, p.managed) AND coalesce(k.places->0, p.places->i.n)->>'type' = 'string'
        GROUP BY base.id, base.name, base.n HAVING count(r.id) > 0
    LOOP
        IF NOT place.pure THEN
            RAISE EXCEPTION 'place % of % mixes object references with other text', place.n + 1, place.name;
        END IF;
        UPDATE datalog.predicate SET places = jsonb_set(places, ARRAY[place.n::text, 'type'], '"number"') WHERE id = place.id;
    END LOOP;
END
$$;

-- In place: the facts stay the same statements, so the journal gets no new entries.
CREATE FUNCTION pg_temp.numbered(args jsonb) RETURNS jsonb LANGUAGE sql STABLE AS $$
    SELECT jsonb_agg(CASE WHEN r.id IS NULL THEN a.value ELSE to_jsonb(r.id) END ORDER BY a.n)
    FROM jsonb_array_elements(args) WITH ORDINALITY a(value, n)
    LEFT JOIN pg_temp.refs r ON jsonb_typeof(a.value) = 'string' AND r.ref = a.value #>> '{}'
$$;
UPDATE datalog.fact f SET args = n.args, fact_key = sha256(convert_to(n.args::text, 'UTF8')),
    one_key = CASE WHEN f.one_key IS NOT NULL THEN sha256(convert_to((n.args - -1)::text, 'UTF8')) END
FROM (SELECT id, pg_temp.numbered(args) AS args FROM datalog.fact) n WHERE n.id = f.id AND n.args <> f.args;
UPDATE datalog.event e SET payload = n.args
FROM (SELECT id, pg_temp.numbered(payload) AS args FROM datalog.event WHERE kind = 'fact') n WHERE n.id = e.id AND n.args <> e.payload;
UPDATE datalog.clause c SET text = n.text
FROM (SELECT c.predicate, c.position, string_agg(coalesce(r.id::text, t.part), '' ORDER BY t.n) AS text
      FROM datalog.clause c CROSS JOIN LATERAL regexp_split_to_table(c.text, '(?="[0-9a-z]+")|(?<="[0-9a-z]+")') WITH ORDINALITY t(part, n)
      LEFT JOIN refs r ON t.part = '"' || r.ref || '"'
      GROUP BY c.predicate, c.position) n
WHERE (n.predicate, n.position) = (c.predicate, c.position) AND n.text <> c.text;
