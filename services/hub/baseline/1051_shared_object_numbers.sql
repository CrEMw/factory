-- One counter numbers tickets and every other graph object. A ticket node takes the ticket number, a node that held
-- a ticket number moves above every used number, and the rest keep theirs. The number is the only ID of an object:
-- scope_id and every spelling made from it go away. An older hub cannot run on this schema.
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

-- Old spellings of every node and edge, to rewrite stored references below.
CREATE TEMP TABLE refs (ref text PRIMARY KEY, scope_id text NOT NULL UNIQUE, id bigint NOT NULL) ON COMMIT DROP;
INSERT INTO refs
SELECT datalog.public_id(n.scope_id), n.scope_id, coalesce(m.new, n.id) FROM graph.node n LEFT JOIN moved m ON m.old = n.id
UNION ALL SELECT datalog.public_id(e.scope_id), e.scope_id, e.id FROM graph.edge e;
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

-- The short lowercase form GraphQL shows. It names node-anchored circles and roster entries.
CREATE FUNCTION graph.short_id(p_id bigint) RETURNS text
    LANGUAGE plpgsql IMMUTABLE STRICT SET search_path TO 'pg_catalog', 'pg_temp' AS $$
DECLARE
    encoded text := '';
BEGIN
    LOOP
        encoded := substr('0123456789abcdefghjkmnpqrstvwxyz', (p_id & 31)::integer + 1, 1) || encoded;
        p_id := p_id >> 5;
        EXIT WHEN p_id = 0;
    END LOOP;
    RETURN CASE WHEN encoded ~ '^[0-9]{2,}$' THEN '0' ELSE '' END || encoded;
END
$$;
REVOKE ALL ON FUNCTION graph.short_id(bigint) FROM PUBLIC, hub, hub_web;

-- The functions keep their bodies except for the ID they compare.
DO $$
DECLARE
    edits constant text[][] := ARRAY[
        ['graph.check_fact_scope()', 'scope_id', 'id'],
        ['graph.circle_member_principals(text)', 'substr(graph.circle_node_ref(n.scope_id), 6)', 'graph.short_id(n.id)'],
        ['graph.check_team_circle_roster()', E'\n    person_scope uuid := graph.circle_node_uuid(''node-'' || substr(NEW.principal, 8));', ''],
        ['graph.check_team_circle_roster()', 'n.scope_id = person_scope', '''person:'' || graph.short_id(n.id) = NEW.principal'],
        ['graph.bind_circle_node()', 'n.scope_id = graph.circle_node_uuid(NEW.id)', '''node-'' || graph.short_id(n.id) = NEW.id'],
        ['graph.circle_policy_member_principal(text,text)', 'graph.circle_node_uuid(''node-'' || substr(p_id, 8)) IS NULL',
            'p_id !~ ''^person-[0-9a-hjkmnp-tv-z]{1,27}$'''],
        -- A revocation that names no person would otherwise look successful.
        ['graph.circle_policy_member_principal(text,text)', '    RETURN roster_principal;',
            E'    IF NOT EXISTS (SELECT FROM graph.node n WHERE n.kind = ''person'' AND ''person-'' || graph.short_id(n.id) = p_id) THEN\n'
            '        RAISE EXCEPTION ''a roster entry requires a person node'' USING ERRCODE = ''GRCIR'';\n    END IF;\n    RETURN roster_principal;'],
        ['graph.register_virtual_team(text,text,text)', 'team_id uuid', 'team_id bigint'],
        ['graph.register_virtual_team(text,text,text)', 'n.scope_id', 'n.id'],
        ['graph.canonical_circle_policy_base(jsonb)', E'(item->>''recordId'' !~ ''^[1-9][0-9]{0,18}$''\n'
            '                    AND item->>''recordId'' !~ ''^[0-9a-fA-F]{8}-([0-9a-fA-F]{4}-){3}[0-9a-fA-F]{12}$'')',
            'item->>''recordId'' !~ ''^[1-9][0-9]{0,18}$'''],
        ['graph.apply_policy_classification(text,text,jsonb)', E'        IF strpos(requested_id, ''-'') > 0 THEN\n'
            '            EXECUTE format(''SELECT id, circle_labels, writer_circle FROM graph.%I WHERE account=$1 AND scope_id=$2 FOR UPDATE'', p_kind)\n'
            '                INTO v_fact_id, old_labels, old_writer USING p_account, requested_id::uuid;\n        ELSE\n', ''],
        ['graph.apply_policy_classification(text,text,jsonb)', E'            END;\n        END IF;\n\n        IF v_fact_id',
            E'            END;\n\n        IF v_fact_id'],
        ['datalog.source_visible(text,text)', '[a-f0-9-]{36}', '[1-9][0-9]{0,18}'],
        ['datalog.source_visible(text,text)', '''uuid''', '''bigint'''],
        ['datalog.source_visible(text,text)', 'ref uuid', 'ref bigint'],
        ['datalog.source_visible(text,text)', '::uuid', '::bigint'],
        ['datalog.source_visible(text,text)', 'scope_id=ref', 'id=ref']];
    edit text[];
    name text;
    body text;
BEGIN
    FOR name IN SELECT DISTINCT edits[i][1] FROM generate_subscripts(edits, 1) i LOOP
        body := pg_get_functiondef(name::regprocedure);
        FOREACH edit SLICE 1 IN ARRAY edits LOOP
            CONTINUE WHEN edit[1] <> name;
            IF strpos(body, edit[2]) = 0 THEN
                RAISE EXCEPTION 'function % has an unexpected body', name;
            END IF;
            body := replace(body, edit[2], edit[3]);
        END LOOP;
        EXECUTE body;
    END LOOP;
END
$$;

-- A roster entry names its person by number. Circle names are stored names and stay.
UPDATE graph.circle_member m SET principal = 'person:' || graph.short_id(r.id)
FROM refs r WHERE m.principal = 'person:' || r.ref;

-- Object references and source keys of facts are numbers.
CREATE OR REPLACE VIEW datalog.graph_input WITH (security_invoker = true) AS
WITH nodes AS MATERIALIZED (
    SELECT n.id, n.account, n.kind, n.writer_circle, n.id AS ref,
           graph.canonical_edge_labels(n.circle_labels || n.writer_circle) AS labels,
           coalesce(n.work_owner,c.private_owner) AS owner
    FROM graph.node n LEFT JOIN graph.meeting_capture c ON (n.account,n.id)=(c.account,c.node_id)
    WHERE n.account=public.instance_account() AND n.retired_at IS NULL
      AND cardinality(n.circle_labels)>0 AND n.writer_circle IS NOT NULL
      AND (n.kind <> 'transcript' OR c.node_id IS NOT NULL)
), captures AS MATERIALIZED (
    SELECT m.ref AS meeting,t.ref AS part,c.series,c.occurrence,c.external_id,c.source,c.segments,
           graph.canonical_edge_labels(s.labels || m.labels || t.labels) AS labels,
           t.writer_circle,t.owner,'legacy:graph:capture:' || t.id AS src
    FROM graph.meeting_capture c
    JOIN graph.meeting_occurrence o USING (account,series,occurrence)
    JOIN graph.meeting_series r USING (account,series)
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
SELECT 'hub_edge',jsonb_build_array(e.id,a.ref,e.rel,b.ref),
       graph.canonical_edge_labels(e.circle_labels || e.writer_circle || a.labels || b.labels),
       e.writer_circle,coalesce(a.owner,b.owner),'legacy:graph:edge:' || e.id
FROM graph.edge e JOIN nodes a ON a.id=e.src JOIN nodes b ON b.id=e.dst
WHERE e.account=public.instance_account() AND e.state='confirmed' AND e.valid_to IS NULL
  AND cardinality(e.circle_labels)>0 AND e.writer_circle IS NOT NULL
  AND (a.owner IS NULL OR b.owner IS NULL OR a.owner=b.owner)
UNION ALL
SELECT 'hub_status',jsonb_build_array(n.ref,t.status),n.labels,n.writer_circle,n.owner,
       'legacy:graph:ticket:' || n.id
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
       n.writer_circle,n.work_owner AS private_owner,'legacy:graph:dispatch:'||n.id AS source_key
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
       n.writer_circle,n.work_owner AS private_owner,'legacy:graph:plan:'||n.id AS source_key
FROM inputs i CROSS JOIN LATERAL (SELECT * FROM graph.ticket WHERE (account,ticket_seq)=(i.account,i.ticket_seq) OFFSET 0) t
CROSS JOIN LATERAL (SELECT id,account,circle_labels,writer_circle,work_owner,retired_at FROM graph.node
                    WHERE (account,id)=(t.account,t.node_id) OFFSET 0) n
JOIN datalog.predicate p ON p.name=i.name AND p.managed
WHERE n.account=public.instance_account() AND n.retired_at IS NULL
    AND cardinality(n.circle_labels)>0 AND n.writer_circle IS NOT NULL;

ALTER TABLE graph.node DROP COLUMN scope_id;
ALTER TABLE graph.edge DROP COLUMN scope_id;
DROP FUNCTION datalog.public_id(uuid), graph.circle_node_uuid(text), graph.circle_node_ref(uuid);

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

UPDATE datalog.fact f SET source_key = left(f.source_key, -36) || r.id
FROM refs r WHERE starts_with(f.source_key, 'legacy:') AND right(f.source_key, 36) = r.scope_id;
UPDATE datalog.event e SET source_key = left(e.source_key, -36) || r.id
FROM refs r WHERE starts_with(e.source_key, 'legacy:') AND right(e.source_key, 36) = r.scope_id;
