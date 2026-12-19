-- One counter numbers tickets and every other graph object. A ticket node takes the ticket number, a node that held
-- a ticket number moves above every used number, and the rest keep theirs. The number is the only ID of an object:
-- scope_id and every spelling made from it go away. Datalog, GraphQL and circles show the number in Base32.
-- An older hub cannot run on this schema. Every request of the hub reads graph.circle first, so it is locked first.
LOCK TABLE graph.circle, public.tickets, graph.node, graph.edge, datalog.fact, datalog.event IN ACCESS EXCLUSIVE MODE;

-- Datalog reads tickets, links, handoffs, plans and meetings from their tables (1054). Drop the copy of them.
DROP FUNCTION datalog.mark_graph() CASCADE;
DROP TABLE datalog.graph_dirty, datalog.graph_epoch;
DROP FUNCTION datalog.flush_graph(), datalog.reconcile_graph();
ALTER POLICY audience ON datalog.fact USING (
    datalog.visible(circle_labels, private_owner) AND predicate IN (SELECT id FROM datalog.predicate));
ALTER POLICY read ON datalog.event USING (
    datalog.visible(circle_labels, private_owner) AND predicate IN (SELECT id FROM datalog.predicate));
DROP VIEW datalog.graph_rows, datalog.plan_rows, datalog.dispatch_rows, datalog.graph_input;
DROP FUNCTION datalog.source_visible(text, text);
ALTER TABLE datalog.fact DISABLE TRIGGER record_event;
DELETE FROM datalog.fact WHERE starts_with(source_key, 'legacy:');
ALTER TABLE datalog.fact ENABLE TRIGGER record_event;
DELETE FROM datalog.event WHERE starts_with(source_key, 'legacy:');

CREATE TEMP TABLE moved (old bigint PRIMARY KEY, new bigint NOT NULL UNIQUE) ON COMMIT DROP;
INSERT INTO moved
SELECT node_id, ticket_seq FROM graph.ticket WHERE node_id <> ticket_seq
UNION ALL
SELECT n.id, row_number() OVER (ORDER BY n.id) + greatest(
        (SELECT max(id) FROM graph.node), (SELECT max(seq) FROM public.tickets), (SELECT last_value FROM public.tickets_seq_seq))
FROM graph.node n JOIN public.tickets t ON t.seq = n.id
WHERE NOT EXISTS (SELECT FROM graph.ticket g WHERE g.node_id = n.id);
ANALYZE moved;

-- The only public spelling of a number, in GraphQL, Datalog, node-anchored circles and roster entries.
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
REVOKE ALL ON FUNCTION graph.short_id(bigint) FROM PUBLIC, hub_web;
GRANT EXECUTE ON FUNCTION graph.short_id(bigint) TO hub;

-- Old spellings of every node and edge, to rewrite stored references below. A link has no public ID any more,
-- so its old spelling stays an opaque string and never becomes the ID of another object.
CREATE TEMP TABLE refs (ref text PRIMARY KEY, scope_id text NOT NULL UNIQUE, id bigint NOT NULL, public_id text NOT NULL) ON COMMIT DROP;
INSERT INTO refs
SELECT datalog.public_id(n.scope_id), n.scope_id, i.id, graph.short_id(i.id)
FROM graph.node n LEFT JOIN moved m ON m.old = n.id CROSS JOIN LATERAL (SELECT coalesce(m.new, n.id)) i(id)
UNION ALL SELECT datalog.public_id(e.scope_id), e.scope_id, e.id, datalog.public_id(e.scope_id) FROM graph.edge e;
ANALYZE refs;

-- A circle of a node takes the ID of that node.
CREATE TEMP TABLE anchored ON COMMIT DROP AS SELECT circle FROM graph.circle_node_anchor;
INSERT INTO refs SELECT a.circle, a.circle, r.id, r.public_id
FROM graph.circle_node_anchor a JOIN graph.node n ON n.id = a.node_id JOIN refs r ON r.scope_id = n.scope_id::text;

CREATE FUNCTION pg_temp.circle_id(p_circle text) RETURNS text LANGUAGE sql STABLE AS $$
    SELECT coalesce((SELECT r.public_id FROM pg_temp.refs r JOIN pg_temp.anchored a ON a.circle = r.ref
                     WHERE r.ref = p_circle), p_circle)
$$;
CREATE FUNCTION pg_temp.scoped_key(p_writer text, p_labels text[]) RETURNS text LANGUAGE sql STABLE AS $$
    SELECT 'scoped-record:' || p_writer || ':' || encode(sha256(convert_to(p_labels::text, 'UTF8')), 'hex') || ':'
$$;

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
    -- Columns that hold a circle: every foreign key to it and the labels.
    circles text[][];
    col text[];
    command text;
    restore text[];
BEGIN
    SELECT array_agg(ARRAY[t, c]) INTO circles FROM (
        SELECT 'graph.circle' AS t, 'id' AS c
        UNION ALL
        SELECT f.conrelid::regclass::text, a.attname FROM pg_constraint f
        JOIN pg_attribute a ON a.attrelid = f.conrelid AND a.attnum = f.conkey[1]
        WHERE f.contype = 'f' AND f.confrelid = 'graph.circle'::regclass
        UNION ALL
        SELECT a.attrelid::regclass::text, a.attname FROM pg_attribute a JOIN pg_class r ON r.oid = a.attrelid
        WHERE r.relkind = 'r' AND a.attname = 'circle_labels' AND NOT a.attisdropped) x;
    -- Adding the same foreign keys back checks every reference. Triggers stay off so the move writes no events.
    SELECT array_agg(format('ALTER TABLE %s ADD CONSTRAINT %I %s', c.conrelid::regclass, c.conname, pg_get_constraintdef(c.oid)))
    INTO restore FROM pg_constraint c
    WHERE c.contype = 'f' AND (c.confrelid = 'graph.circle'::regclass OR EXISTS (
        SELECT FROM generate_subscripts(cols, 1) i
        JOIN pg_attribute a ON a.attrelid = cols[i][1]::regclass AND a.attname = cols[i][2]
        WHERE (c.conrelid = a.attrelid AND a.attnum = ANY (c.conkey)) OR (c.confrelid = a.attrelid AND a.attnum = ANY (c.confkey))));
    FOREACH command IN ARRAY restore LOOP
        EXECUTE regexp_replace(command, ' ADD CONSTRAINT (\S+) .*', ' DROP CONSTRAINT \1');
    END LOOP;
    FOR command IN
        SELECT format('ALTER TABLE %s %%s TRIGGER %I', tgrelid::regclass, tgname) FROM pg_trigger
        WHERE NOT tgisinternal AND tgenabled = 'O'
          AND tgrelid IN (SELECT (cols || circles)[i][1]::regclass FROM generate_subscripts(cols || circles, 1) i)
    LOOP
        EXECUTE format(command, 'DISABLE');
        restore := restore || format(command, 'ENABLE');
    END LOOP;
    ALTER TABLE graph.node ALTER COLUMN id DROP IDENTITY;

    -- Work record keys hash the ticket node, and keys of meeting children contain the meeting node.
    -- A new key can be the old key of another record, so it gets a prefix until all keys are new.
    UPDATE graph.node n SET key = 'moved:' || encode(sha256(convert_to(jsonb_build_array(n.work_owner, m.new, k.source)::text, 'UTF8')), 'hex')
    FROM moved m, graph.node s CROSS JOIN LATERAL (SELECT CASE s.kind
        WHEN 'handoff' THEN s.properties->>'request_key'
        WHEN 'work_evidence' THEN concat('[', to_json(s.properties->>'evidence_kind'), ',', to_json(s.properties->>'source_ref'), ',',
            coalesce(to_json(s.properties->>'revision')::text, 'null'), ',', coalesce(to_json(s.properties->>'observed_at')::text, 'null'), ']')
        ELSE s.properties->>'source_ref' END AS source) k
    WHERE s.id = n.id AND m.old = n.work_ticket
      AND n.key = encode(sha256(convert_to(jsonb_build_array(n.work_owner, m.old, k.source)::text, 'UTF8')), 'hex');
    UPDATE graph.node SET key = substr(key, 7) WHERE work_owner IS NOT NULL AND starts_with(key, 'moved:');
    UPDATE graph.node n SET key = 'meeting:' || m.new || substr(n.key, length('meeting:' || m.old) + 1)
    FROM moved m WHERE m.old = n.meeting_parent_id AND starts_with(n.key, 'meeting:' || m.old || ':');

    -- Through negative numbers, so no unique index sees an old and a new number at once.
    FOREACH col SLICE 1 IN ARRAY cols LOOP
        EXECUTE format('UPDATE %1$s t SET %2$I = -m.new FROM moved m WHERE m.old = t.%2$I', col[1]::regclass, col[2]);
    END LOOP;
    FOREACH col SLICE 1 IN ARRAY cols LOOP
        EXECUTE format('UPDATE %1$s SET %2$I = -%2$I WHERE %2$I < 0', col[1]::regclass, col[2]);
    END LOOP;

    -- Keys of scoped records contain the writer circle and a hash of the labels. A retry must find the same record.
    UPDATE graph.node n SET key = k.new || substr(n.key, length(k.old) + 1)
    FROM graph.node s
    CROSS JOIN LATERAL (SELECT pg_temp.circle_id(s.writer_circle) AS writer,
        graph.canonical_edge_labels(ARRAY(SELECT pg_temp.circle_id(l) FROM unnest(s.circle_labels) l)) AS labels) c
    CROSS JOIN LATERAL (VALUES ('record:' || s.writer_circle || ':', 'record:' || c.writer || ':'),
        (pg_temp.scoped_key(s.writer_circle, graph.canonical_edge_labels(s.circle_labels)), pg_temp.scoped_key(c.writer, c.labels))
    ) k(old, new)
    WHERE s.id = n.id AND k.old <> k.new AND starts_with(n.key, k.old);
    -- A roster entry names its person by number.
    UPDATE graph.circle_member m SET principal = 'person:' || r.public_id FROM refs r WHERE m.principal = 'person:' || r.ref;

    ALTER TABLE graph.circle DROP CONSTRAINT circle_id_check;
    -- One statement per table: checks compare the labels of a row with its writer circle.
    FOR command IN
        SELECT format('UPDATE %s t SET %s FROM (SELECT array_agg(circle) AS old FROM pg_temp.anchored) a WHERE %s', circles[i][1]::regclass,
            string_agg(format(CASE WHEN circles[i][2] = 'circle_labels' THEN '%1$I = CASE WHEN t.%1$I && a.old THEN '
                'graph.canonical_edge_labels(ARRAY(SELECT pg_temp.circle_id(l) FROM unnest(t.%1$I) l)) ELSE t.%1$I END'
                ELSE '%1$I = pg_temp.circle_id(t.%1$I)' END, circles[i][2]), ', '),
            string_agg(format(CASE WHEN circles[i][2] = 'circle_labels' THEN 't.%I && a.old'
                ELSE 't.%I = ANY (a.old)' END, circles[i][2]), ' OR '))
        FROM generate_subscripts(circles, 1) i GROUP BY circles[i][1]
    LOOP
        EXECUTE command;
    END LOOP;
    ALTER TABLE graph.circle ADD CONSTRAINT circle_id_check CHECK (id ~ '^[a-z0-9][a-z0-9_-]{0,62}$');

    FOREACH command IN ARRAY restore LOOP
        EXECUTE command;
    END LOOP;
END
$$;

SELECT setval('public.tickets_seq_seq', greatest(used, 1), used > 0) FROM (SELECT greatest(
    (SELECT max(id) FROM graph.node), (SELECT max(seq) FROM public.tickets),
    (SELECT CASE WHEN is_called THEN last_value ELSE 0 END FROM public.tickets_seq_seq)) AS used) s;
-- The name of an ordinary circle can look like an ID. No other object may get that ID. The code of a new ticket is its
-- ID, so an ID that somebody gave as a code is skipped too.
CREATE FUNCTION graph.next_node_id() RETURNS bigint
    LANGUAGE plpgsql VOLATILE SECURITY DEFINER SET search_path TO 'pg_catalog', 'pg_temp' AS $$
DECLARE
    v_id bigint;
BEGIN
    LOOP
        v_id := nextval('public.tickets_seq_seq');
        EXIT WHEN NOT EXISTS (SELECT FROM graph.circle WHERE id = graph.short_id(v_id))
            AND NOT EXISTS (SELECT FROM public.tickets WHERE code IN (graph.short_id(v_id), ltrim(graph.short_id(v_id), '0')));
    END LOOP;
    RETURN v_id;
END
$$;
REVOKE ALL ON FUNCTION graph.next_node_id() FROM PUBLIC, hub_web;
GRANT EXECUTE ON FUNCTION graph.next_node_id() TO hub;
ALTER TABLE graph.node ALTER COLUMN id SET DEFAULT graph.next_node_id();

CREATE OR REPLACE FUNCTION graph.ticket_node()
 RETURNS trigger
 LANGUAGE plpgsql
 SET search_path TO 'pg_catalog', 'pg_temp'
AS $function$
DECLARE
    v_id bigint;
BEGIN
    INSERT INTO graph.node(id, kind, key) SELECT NEW.seq, 'ticket', NEW.seq::text
    WHERE NOT EXISTS (SELECT FROM graph.node WHERE (account, kind, key) = (public.instance_account(), 'ticket', NEW.seq::text))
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

-- The functions keep their bodies except for the ID they compare.
DO $$
DECLARE
    edits constant text[][] := ARRAY[
        ['graph.check_fact_scope()', 'scope_id', 'id'],
        ['graph.circle_member_principals(text)', 'substr(graph.circle_node_ref(n.scope_id), 6)', 'graph.short_id(n.id)'],
        ['graph.check_team_circle_roster()', E'\n    person_scope uuid := graph.circle_node_uuid(''node-'' || substr(NEW.principal, 8));', ''],
        ['graph.check_team_circle_roster()', 'n.scope_id = person_scope', '''person:'' || graph.short_id(n.id) = NEW.principal'],
        ['graph.apply_circle_policy(integer,text,jsonb,text)', 'starts_with(target, ''node-'')',
            'EXISTS (SELECT FROM graph.node n WHERE graph.short_id(n.id) = target)'],
        ['graph.canonical_circle_policy_base(jsonb)', '''^[a-z][a-z0-9_-]{0,62}$''', '''^[a-z0-9][a-z0-9_-]{0,62}$'''],
        ['graph.register_virtual_team(text,text,text)', '''^[a-z][a-z0-9_-]{0,62}$''', '''^[a-z0-9][a-z0-9_-]{0,62}$'''],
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
            E'            END;\n\n        IF v_fact_id']];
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

-- A circle with the ID of a person or a virtual team belongs to that node. Any other name is an ordinary circle,
-- unless it starts with a digit or with the old prefix of these circles, or names another object.
CREATE OR REPLACE FUNCTION graph.bind_circle_node() RETURNS trigger
    LANGUAGE plpgsql SECURITY DEFINER SET search_path TO 'pg_catalog', 'pg_temp' AS $$
DECLARE
    bound record;
BEGIN
    SELECT n.account, n.id, n.kind, n.account = public.instance_account() AND n.retired_at IS NULL
        AND (n.kind = 'virtual_team' OR (n.kind = 'person' AND EXISTS (
            SELECT FROM graph.person p WHERE (p.account, p.node_id) = (n.account, n.id) AND NOT p.is_agent))) AS eligible
    INTO bound FROM graph.node n WHERE graph.short_id(n.id) = NEW.id FOR SHARE OF n;
    IF NOT FOUND AND NEW.id !~ '^([0-9]|node-)' THEN
        RETURN NEW;
    END IF;
    IF TG_WHEN = 'BEFORE' THEN
        -- Reject attempts to reinterpret a preexisting ordinary circle, even on a no-op insert.
        IF bound.eligible AND EXISTS (SELECT FROM graph.circle WHERE id = NEW.id)
            AND NOT EXISTS (SELECT FROM graph.circle_node_anchor WHERE circle = NEW.id) THEN
            RAISE EXCEPTION 'circle ID is already in use by an ordinary circle' USING ERRCODE = 'GRCFL';
        END IF;
        RETURN NEW;
    END IF;
    IF NEW.home THEN
        RAISE EXCEPTION 'an anchored circle cannot be the installation home' USING ERRCODE = 'GRCIR';
    END IF;
    IF bound.eligible IS NOT TRUE THEN
        RAISE EXCEPTION 'circle requires an active person or virtual team node' USING ERRCODE = 'GRCIR';
    END IF;
    INSERT INTO graph.circle_node_anchor (circle, account, node_id, node_kind)
    VALUES (NEW.id, bound.account, bound.id, bound.kind);
    RETURN NEW;
END
$$;
DROP TRIGGER check_circle_node_collision ON graph.circle;
DROP TRIGGER bind_circle_node ON graph.circle;
CREATE TRIGGER check_circle_node_collision BEFORE INSERT ON graph.circle
    FOR EACH ROW EXECUTE FUNCTION graph.bind_circle_node();
CREATE TRIGGER bind_circle_node AFTER INSERT ON graph.circle
    FOR EACH ROW EXECUTE FUNCTION graph.bind_circle_node();

-- A team name picks the audience of a Datalog write, so only those who register teams can change it.
CREATE FUNCTION graph.check_team_name() RETURNS trigger
    LANGUAGE plpgsql SECURITY DEFINER SET search_path TO 'pg_catalog', 'pg_temp' AS $$
BEGIN
    IF current_setting('hub.actor_kind', true) IN ('human', 'agent') AND NOT EXISTS (
        SELECT FROM graph.circle_policy_admin WHERE 'user:' || user_id = current_setting('hub.actor', true)) THEN
        RAISE EXCEPTION 'only a circle policy admin can rename a team' USING ERRCODE = 'GRDEN';
    END IF;
    RETURN NEW;
END
$$;
REVOKE ALL ON FUNCTION graph.check_team_name() FROM PUBLIC, hub, hub_web;
CREATE TRIGGER check_team_name BEFORE UPDATE OF name ON graph.node
    FOR EACH ROW WHEN (OLD.kind = 'virtual_team' AND NEW.name IS DISTINCT FROM OLD.name) EXECUTE FUNCTION graph.check_team_name();

ALTER TABLE graph.node DROP COLUMN scope_id;
ALTER TABLE graph.edge DROP COLUMN scope_id;
DROP FUNCTION datalog.public_id(uuid), graph.circle_node_uuid(text), graph.circle_node_ref(uuid);

-- A link is its two objects and the relation, so a fact about it has no ID.
DO $$
BEGIN
    IF EXISTS (SELECT FROM datalog.clause WHERE replace(text, 'hub_edge(_, ', '') ~ '\mhub_edge\(') THEN
        RAISE EXCEPTION 'a rule uses the ID of a link, which goes away';
    END IF;
END
$$;
UPDATE datalog.predicate SET places = places - 0 WHERE name = 'hub_edge' AND managed AND jsonb_array_length(places) = 4;
UPDATE datalog.clause SET text = replace(text, 'hub_edge(_, ', 'hub_edge(') WHERE strpos(text, 'hub_edge(_, ') > 0;
-- In place: the facts stay the same statements, so the journal gets no new entries.
CREATE FUNCTION pg_temp.renamed(args jsonb) RETURNS jsonb LANGUAGE sql STABLE AS $$
    SELECT jsonb_agg(CASE WHEN r.id IS NULL THEN a.value ELSE to_jsonb(r.public_id) END ORDER BY a.n)
    FROM jsonb_array_elements(args) WITH ORDINALITY a(value, n)
    LEFT JOIN pg_temp.refs r ON jsonb_typeof(a.value) = 'string' AND r.ref = a.value #>> '{}'
$$;
UPDATE datalog.fact f SET args = n.args, fact_key = sha256(convert_to(n.args::text, 'UTF8')),
    one_key = CASE WHEN f.one_key IS NOT NULL THEN sha256(convert_to((n.args - -1)::text, 'UTF8')) END
FROM (SELECT id, pg_temp.renamed(args) AS args FROM datalog.fact) n WHERE n.id = f.id AND n.args <> f.args;
UPDATE datalog.event e SET payload = n.args
FROM (SELECT id, pg_temp.renamed(payload) AS args FROM datalog.event WHERE kind = 'fact') n WHERE n.id = e.id AND n.args <> e.payload;
UPDATE datalog.clause c SET text = n.text
FROM (SELECT c.predicate, c.position, string_agg(coalesce('"' || r.public_id || '"', t.part), '' ORDER BY t.n) AS text
      FROM datalog.clause c CROSS JOIN LATERAL regexp_split_to_table(c.text, '(?="[0-9a-z-]+")|(?<="[0-9a-z-]+")') WITH ORDINALITY t(part, n)
      LEFT JOIN refs r ON t.part = '"' || r.ref || '"'
      GROUP BY c.predicate, c.position) n
WHERE (n.predicate, n.position) = (c.predicate, c.position) AND n.text <> c.text;

-- The journal keeps a copy of every declaration and rule.
UPDATE datalog.event e SET payload = e.payload || jsonb_build_object('circle_labels', p.circle_labels, 'writer_circle', p.writer_circle, 'places', p.places)
FROM datalog.predicate p WHERE e.kind = 'predicate' AND p.id = e.predicate
    AND (e.payload->>'writer_circle', e.payload->'places') IS DISTINCT FROM (p.writer_circle, p.places);
UPDATE datalog.event e SET payload = e.payload || jsonb_build_object('text', c.text)
FROM datalog.clause c WHERE e.kind = 'clause' AND (c.predicate, c.position) = (e.predicate, (e.payload->>'position')::integer)
    AND e.payload->>'text' <> c.text;
