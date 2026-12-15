-- A predicate declares an ordered tuple of typed places. Its facts and rules are
-- authoritative. A graph node is not required to assert a fact.
CREATE SCHEMA datalog;
REVOKE ALL ON SCHEMA datalog FROM PUBLIC, hub_web;
GRANT USAGE ON SCHEMA datalog TO hub;

CREATE TABLE datalog.predicate (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    name text NOT NULL CHECK (name COLLATE "C" ~ '^[a-z][a-z0-9_]{0,62}$'
        AND replace(name, '_', '') NOT IN ('not', 'retract', 'decl', 'true', 'false', 'any', 'string',
          'number', 'boolean', 'date', 'int', 'float', 'id', 'json', 'query', 'mutation', 'subscription',
          'change', 'fact', 'predicate', 'predicates')),
    places jsonb NOT NULL CHECK (jsonb_typeof(places) = 'array' AND jsonb_array_length(places) > 0),
    one boolean NOT NULL DEFAULT false,
    inverse text CHECK (inverse COLLATE "C" ~ '^[a-z][a-z0-9_]{0,62}$'),
    circle_labels text[] NOT NULL,
    writer_circle text NOT NULL REFERENCES graph.circle,
    CHECK (circle_labels = ARRAY[writer_circle])
);
-- The generated GraphQL names must also be distinct.
CREATE UNIQUE INDEX predicate_name ON datalog.predicate (replace(name, '_', ''));

CREATE TABLE datalog.clause (
    predicate bigint NOT NULL REFERENCES datalog.predicate,
    position integer NOT NULL CHECK (position >= 0),
    text text NOT NULL CHECK (btrim(text) <> ''),
    PRIMARY KEY (predicate, position)
);

CREATE FUNCTION datalog.place_hash(value jsonb) RETURNS bigint
    LANGUAGE sql IMMUTABLE STRICT PARALLEL SAFE AS $$
    SELECT pg_catalog.jsonb_hash_extended(value, 0)
$$;

CREATE TABLE datalog.fact (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    predicate bigint NOT NULL REFERENCES datalog.predicate,
    args jsonb NOT NULL CHECK (jsonb_typeof(args) = 'array'),
    h0 bigint GENERATED ALWAYS AS (datalog.place_hash(args->0)) STORED,
    h1 bigint GENERATED ALWAYS AS (datalog.place_hash(args->1)) STORED,
    circle_labels text[] NOT NULL,
    writer_circle text NOT NULL REFERENCES graph.circle,
    private_owner text CHECK (private_owner ~ '^user:[A-Za-z0-9_-]{1,128}$'),
    source_key text NOT NULL CHECK (btrim(source_key) <> '' AND octet_length(source_key) <= 512),
    fact_key bytea NOT NULL,
    one_key bytea,
    CHECK (cardinality(circle_labels) > 0 AND array_position(circle_labels, NULL) IS NULL
        AND circle_labels = graph.canonical_edge_labels(circle_labels)
        AND writer_circle = ANY(circle_labels))
);
-- Independent sources can support the same tuple. Replaying a source cannot
-- erase or infer a copy in a different audience, including another owner's.
CREATE UNIQUE INDEX fact_once ON datalog.fact
    (predicate, circle_labels, private_owner, source_key, fact_key) NULLS NOT DISTINCT;
CREATE UNIQUE INDEX fact_one ON datalog.fact
    (predicate, circle_labels, private_owner, source_key, one_key) NULLS NOT DISTINCT WHERE one_key IS NOT NULL;
CREATE INDEX fact_h0 ON datalog.fact (predicate, h0);
CREATE INDEX fact_h1 ON datalog.fact (predicate, h1);

-- Check the declaration visible to the caller. A value of an entity type is a
-- stable identifier. It is never coerced to a floating-point number.
CREATE FUNCTION datalog.check_fact() RETURNS trigger
    LANGUAGE plpgsql SET search_path TO 'pg_catalog', 'pg_temp' AS $$
DECLARE
    p datalog.predicate;
    value jsonb;
    slot_type text;
BEGIN
    SELECT * INTO p FROM datalog.predicate WHERE id = NEW.predicate;
    IF NOT FOUND OR NOT graph.label_covers(NEW.circle_labels, p.circle_labels) THEN
        RAISE EXCEPTION 'predicate is unavailable' USING ERRCODE = 'GRDEN';
    END IF;
    IF jsonb_typeof(NEW.args) IS DISTINCT FROM 'array'
        OR jsonb_array_length(NEW.args) <> jsonb_array_length(p.places) THEN
        RAISE EXCEPTION 'invalid fact arity' USING ERRCODE = '22023';
    END IF;
    FOR i IN 0..jsonb_array_length(p.places) - 1 LOOP
        value := NEW.args->i;
        slot_type := coalesce(p.places->i->>'type', 'any');
        IF slot_type NOT IN ('any','number','boolean','string','date') THEN
            SELECT coalesce(places->0->>'type','any') INTO STRICT slot_type
              FROM datalog.predicate WHERE name=slot_type AND jsonb_array_length(places)=1;
        END IF;
        IF NOT (CASE slot_type
            WHEN 'any' THEN jsonb_typeof(value) IN ('string', 'number', 'boolean')
            WHEN 'number' THEN jsonb_typeof(value) = 'number'
            WHEN 'boolean' THEN jsonb_typeof(value) = 'boolean'
            WHEN 'date' THEN jsonb_typeof(value) = 'string' AND value #>> '{}' ~ '^[0-9]{4}-[0-9]{2}-[0-9]{2}'
                AND pg_input_is_valid(value #>> '{}', 'timestamptz')
            ELSE jsonb_typeof(value) = 'string'
        END) THEN
            RAISE EXCEPTION 'invalid fact value at place %', i + 1 USING ERRCODE = '22023';
        END IF;
        -- JSONB compares 1.0 and 1 as equal. Give both the same replay key.
        IF jsonb_typeof(value) = 'number' THEN
            NEW.args := jsonb_set(NEW.args, ARRAY[i::text], to_jsonb(trim_scale(value::numeric)));
        END IF;
    END LOOP;
    NEW.fact_key := sha256(convert_to(NEW.args::text, 'UTF8'));
    NEW.one_key := CASE WHEN p.one THEN sha256(convert_to((NEW.args - -1)::text, 'UTF8')) END;
    RETURN NEW;
END
$$;
CREATE TRIGGER check_fact BEFORE INSERT ON datalog.fact
    FOR EACH ROW EXECUTE FUNCTION datalog.check_fact();

-- A native change need not refer to a graph node. Keep a separate journal
-- rather than inventing a graph event or exposing an unrelated node.
CREATE TABLE datalog.event (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    predicate bigint NOT NULL REFERENCES datalog.predicate,
    kind text NOT NULL CHECK (kind IN ('predicate', 'clause', 'fact')),
    op text NOT NULL CHECK (op IN ('insert', 'delete')),
    payload jsonb NOT NULL,
    circle_labels text[] NOT NULL,
    private_owner text,
    source_key text,
    actor text NOT NULL,
    actor_kind text NOT NULL,
    actor_meta jsonb,
    at timestamptz NOT NULL DEFAULT transaction_timestamp()
);
CREATE INDEX event_predicate ON datalog.event (predicate, id);

CREATE FUNCTION datalog.can_declare(scope text) RETURNS boolean
    LANGUAGE sql STABLE SET search_path TO 'pg_catalog', 'pg_temp' AS $$
    SELECT graph.writable(ARRAY[scope], scope) AND
        graph.ontology_edit_scopes() @> jsonb_build_array(jsonb_build_object('circle', scope))
$$;
CREATE FUNCTION datalog.visible(labels text[], owner_principal text) RETURNS boolean
    LANGUAGE sql STABLE SET search_path TO 'pg_catalog', 'pg_temp' AS $$
    SELECT graph.fact_visible(labels) AND (owner_principal IS NULL OR (
        current_setting('hub.actor_kind', true) IN ('human', 'agent')
        AND owner_principal = current_setting('hub.actor', true)))
$$;

-- Use the same Crockford codec as the public graph, without the circle prefix.
CREATE FUNCTION datalog.public_id(scope_id uuid) RETURNS text
    LANGUAGE sql IMMUTABLE STRICT SECURITY DEFINER SET search_path TO 'pg_catalog', 'pg_temp' AS $$
    SELECT substr(graph.circle_node_ref(scope_id), 6)
$$;
REVOKE ALL ON FUNCTION datalog.public_id(uuid) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION datalog.public_id(uuid) TO hub;

-- A copied fact cannot outlive its source's authorization. Ordinary native facts
-- have no graph dependency. All source lookups use the reader's own RLS policies.
CREATE FUNCTION datalog.source_visible(source text, owner_principal text) RETURNS boolean
    LANGUAGE plpgsql STABLE SET search_path TO 'pg_catalog', 'pg_temp' AS $$
DECLARE
    ref uuid;
BEGIN
    IF source IS NULL OR NOT starts_with(source, 'legacy:') THEN RETURN true; END IF;
    IF source !~ '^legacy:(capture|ticket|blocks):[a-f0-9-]{36}$'
       OR NOT pg_input_is_valid(split_part(source, ':', 3), 'uuid') THEN RETURN false; END IF;
    ref := split_part(source, ':', 3)::uuid;
    CASE split_part(source, ':', 2)
        WHEN 'capture' THEN RETURN EXISTS (
            SELECT FROM graph.node n JOIN graph.meeting_capture c ON (c.account,c.node_id)=(n.account,n.id)
            JOIN graph.meeting_occurrence o ON (o.account,o.series,o.occurrence)=(c.account,c.series,c.occurrence)
            JOIN graph.meeting_series r ON (r.account,r.series)=(c.account,c.series)
            JOIN graph.node s ON (s.account,s.id)=(r.account,r.node_id)
            JOIN graph.node m ON (m.account,m.id)=(o.account,o.node_id)
            WHERE n.scope_id=ref AND n.kind='transcript' AND n.retired_at IS NULL
              AND s.retired_at IS NULL AND m.retired_at IS NULL
              AND c.private_owner IS NOT DISTINCT FROM owner_principal);
        WHEN 'ticket' THEN RETURN EXISTS (
            SELECT FROM graph.node n WHERE n.scope_id=ref AND n.kind='ticket' AND n.retired_at IS NULL);
        WHEN 'blocks' THEN RETURN EXISTS (
            SELECT FROM graph.edge e JOIN graph.node a ON a.id=e.src JOIN graph.node b ON b.id=e.dst
            WHERE e.scope_id=ref AND e.rel='blocks' AND e.state='confirmed' AND e.valid_to IS NULL
              AND a.retired_at IS NULL AND b.retired_at IS NULL);
        ELSE RETURN false;
    END CASE;
END
$$;

ALTER TABLE datalog.predicate ENABLE ROW LEVEL SECURITY;
CREATE POLICY read ON datalog.predicate FOR SELECT TO hub USING (graph.fact_visible(circle_labels));
CREATE POLICY declare ON datalog.predicate FOR INSERT TO hub WITH CHECK (
    datalog.can_declare(writer_circle) AND EXISTS (
        SELECT FROM jsonb_array_elements(graph.ontology_edit_scopes()) s(entry)
        WHERE entry->>'circle' = writer_circle AND starts_with(name,(entry->>'namespace') || '_')
          AND (inverse IS NULL OR starts_with(inverse,(entry->>'namespace') || '_'))
    )
);
ALTER TABLE datalog.clause ENABLE ROW LEVEL SECURITY;
CREATE POLICY read ON datalog.clause FOR SELECT TO hub USING (predicate IN (SELECT id FROM datalog.predicate));
CREATE POLICY declare ON datalog.clause FOR INSERT TO hub WITH CHECK (
    predicate IN (SELECT id FROM datalog.predicate WHERE datalog.can_declare(writer_circle))
);

ALTER TABLE datalog.fact ENABLE ROW LEVEL SECURITY;
CREATE POLICY audience ON datalog.fact AS RESTRICTIVE TO hub USING (
    datalog.visible(circle_labels, private_owner) AND predicate IN (SELECT id FROM datalog.predicate)
    AND datalog.source_visible(source_key,private_owner)
);
CREATE POLICY read ON datalog.fact FOR SELECT TO hub USING (true);
CREATE POLICY assert ON datalog.fact FOR INSERT TO hub WITH CHECK (graph.writable(circle_labels, writer_circle));
CREATE POLICY retract ON datalog.fact FOR DELETE TO hub USING (graph.writable(circle_labels, writer_circle));

ALTER TABLE datalog.event ENABLE ROW LEVEL SECURITY;
CREATE POLICY read ON datalog.event FOR SELECT TO hub USING (
    datalog.visible(circle_labels, private_owner) AND predicate IN (SELECT id FROM datalog.predicate)
    AND datalog.source_visible(source_key,private_owner)
);

-- Allocate positions at the end of the transaction. Once an ID is visible, a
-- transaction that commits later can never deliver a smaller one.
CREATE FUNCTION datalog.record_event() RETURNS trigger
    LANGUAGE plpgsql SECURITY DEFINER SET search_path TO 'pg_catalog', 'pg_temp' AS $$
DECLARE
    item jsonb := CASE WHEN TG_OP = 'DELETE' THEN to_jsonb(OLD) ELSE to_jsonb(NEW) END;
    pred bigint := coalesce(item->>'predicate', item->>'id')::bigint;
    labels text[];
BEGIN
    SELECT circle_labels INTO labels FROM datalog.predicate WHERE id = pred;
    IF TG_TABLE_NAME = 'fact' THEN
        labels := CASE WHEN TG_OP = 'DELETE' THEN OLD.circle_labels ELSE NEW.circle_labels END;
    END IF;
    PERFORM pg_advisory_xact_lock(hashtext('datalog.event'), hashtext('delivery'));
    INSERT INTO datalog.event (predicate, kind, op, payload, circle_labels, private_owner, source_key,
                               actor, actor_kind, actor_meta)
    VALUES (pred, TG_TABLE_NAME, lower(TG_OP),
            CASE TG_TABLE_NAME WHEN 'fact' THEN item->'args' ELSE item END,
            labels, item->>'private_owner', item->>'source_key', current_setting('hub.actor'),
            current_setting('hub.actor_kind'), nullif(current_setting('hub.actor_meta', true), '')::jsonb);
    RETURN NULL;
END
$$;
CREATE CONSTRAINT TRIGGER record_event AFTER INSERT ON datalog.predicate DEFERRABLE INITIALLY DEFERRED
    FOR EACH ROW EXECUTE FUNCTION datalog.record_event();
CREATE CONSTRAINT TRIGGER record_event AFTER INSERT ON datalog.clause DEFERRABLE INITIALLY DEFERRED
    FOR EACH ROW EXECUTE FUNCTION datalog.record_event();
CREATE CONSTRAINT TRIGGER record_event AFTER INSERT OR DELETE ON datalog.fact DEFERRABLE INITIALLY DEFERRED
    FOR EACH ROW EXECUTE FUNCTION datalog.record_event();

REVOKE ALL ON ALL TABLES IN SCHEMA datalog FROM PUBLIC, hub, hub_web;
GRANT SELECT, INSERT ON datalog.predicate, datalog.clause, datalog.fact TO hub;
GRANT DELETE ON datalog.fact TO hub;
GRANT SELECT ON datalog.event TO hub;
REVOKE ALL ON FUNCTION datalog.record_event(), datalog.check_fact() FROM PUBLIC, hub, hub_web;

CREATE FUNCTION datalog.datalog_too_big(n bigint) RETURNS boolean
    LANGUAGE plpgsql SET search_path TO 'pg_catalog', 'pg_temp' AS $$
BEGIN
    RAISE EXCEPTION 'a recursion makes more than % facts: narrow it with a value', n USING ERRCODE = '54000';
END
$$;
CREATE FUNCTION datalog.datalog_facts(f jsonb) RETURNS SETOF jsonb
    LANGUAGE plpgsql IMMUTABLE ROWS 10000 SET search_path TO 'pg_catalog', 'pg_temp' AS $$
BEGIN
    RETURN QUERY SELECT jsonb_array_elements(f);
END
$$;

-- A number as a double, as dl's Val holds it; null for anything else.
CREATE FUNCTION datalog.datalog_num(j jsonb) returns float8 language sql immutable parallel safe
  as $$ select case when jsonb_typeof(j) = 'number' then j::float8 end $$;

-- A value as text: a string itself, a number or true and false as written.
CREATE FUNCTION datalog.datalog_text(j jsonb) returns text language sql immutable parallel safe
  as $$ select case jsonb_typeof(j) when 'string' then j #>> '{}' else j::text end $$;

-- Non-numeric operands and division by zero return null.
CREATE FUNCTION datalog.datalog_calc(op text, a jsonb, b jsonb default null) returns jsonb language sql immutable parallel safe as $$
  select to_jsonb(case op
    when '+' then x + y when '-' then x - y when '*' then x * y
    when '/' then x / nullif(y, 0) when '//' then floor(x / nullif(y, 0)) when 'mod' then x - y * floor(x / nullif(y, 0))
    when 'min' then case when x <= y then x when y < x then y end
    when 'max' then case when x >= y then x when y > x then y end
    when 'abs' then abs(x) when 'floor' then floor(x) when 'ceil' then ceil(x) end)
  from (select datalog.datalog_num(a) as x, datalog.datalog_num(b) as y) n
$$;

-- Stable code-point hash for the language builtin.
CREATE FUNCTION datalog.datalog_hash(j jsonb) returns jsonb language plpgsql immutable parallel safe as $$
declare
  h bigint := 7;
  c text;
begin
  if jsonb_typeof(j) is distinct from 'string' then return null; end if;
  foreach c in array string_to_array(j #>> '{}', null) loop
    h := (h * 31 + ascii(c)) % 1000003;
  end loop;
  return to_jsonb(h);
end $$;

-- A roll from 0 to 9999 for a seed and keys: xorshift over characters, each value ended by U+001F,
-- then a multiplication. << wraps and >> keeps the sign on bigint, as Rust's i64 wrapping_shl and >>.
CREATE FUNCTION datalog.datalog_rnd(variadic k jsonb[]) returns jsonb language plpgsql immutable parallel safe as $$
declare
  h bigint := 7;
  v jsonb;
  c text;
begin
  foreach v in array k loop
    foreach c in array string_to_array(datalog.datalog_text(v), null) || chr(31) loop
      h := h # ascii(c);
      h := h # (h << 13); h := h # (h >> 7); h := h # (h << 17);
    end loop;
  end loop;
  h := h # ((h & 2147483647) * 2146121005);
  h := h # (h << 13); h := h # (h >> 7); h := h # (h << 17);
  return to_jsonb(((h % 10000) + 10000) % 10000);
end $$;

CREATE FUNCTION datalog.datalog_concat(variadic k jsonb[]) returns jsonb language sql immutable parallel safe
  as $$ select to_jsonb(string_agg(datalog.datalog_text(v), '' order by n)) from unnest(k) with ordinality u(v, n) $$;

-- Zero-based Unicode word positions, folding a Cyrillic diaeresis variant.
CREATE FUNCTION datalog.datalog_words(j jsonb) returns table (i jsonb, w jsonb) language sql immutable parallel safe as $$
  select to_jsonb(n - 1), to_jsonb(m[1])
  from regexp_matches(replace(lower((j #>> '{}') collate pg_unicode_fast), chr(1105), chr(1077)) collate pg_unicode_fast, '[[:alnum:]]+', 'g')
    with ordinality r(m, n)
  where jsonb_typeof(j) = 'string'
$$;

-- Compare word stems by character.
CREATE FUNCTION datalog.datalog_same(a jsonb, b jsonb) returns boolean language plpgsql immutable parallel safe as $$
declare
  x text := a #>> '{}';
  y text := b #>> '{}';
  p int := 0;
begin
  if jsonb_typeof(a) is distinct from 'string' or jsonb_typeof(b) is distinct from 'string' then return null; end if;
  while p < least(length(x), length(y)) and substr(x, p + 1, 1) = substr(y, p + 1, 1) loop p := p + 1; end loop;
  return x = y or (p >= 3 and p >= least(length(x), length(y)) - 2 and p >= greatest(length(x), length(y)) - 4);
end $$;

-- product{V : …}: 1 of none, in the order asked (ascending, as eval.rs multiplies).
CREATE AGGREGATE datalog.datalog_product(float8) (sfunc = float8mul, stype = float8, initcond = '1');
