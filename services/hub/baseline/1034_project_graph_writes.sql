-- Projects are ordinary graph records, and repository membership is an ordinary edge.
--
-- Built-in kinds stay closed to generic writes because their identity is owned by a domain table (ticket, person,
-- document, meeting). A project has no such table: tickets, the document registry, plans and flows refer to it by
-- its key alone. The key is the project slug, node identity is already immutable (graph.node_guard), and the
-- insert check below keeps every new project key a slug, also when an older Hub writes during a rollout.

CREATE OR REPLACE FUNCTION graph.check_node_write_policy() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path TO 'pg_catalog', 'pg_temp'
    AS $$
BEGIN
    IF NEW.kind <> 'project' AND EXISTS (SELECT 1 FROM graph.node_kind WHERE account = 'template' AND kind = NEW.kind) THEN
        RAISE EXCEPTION 'kind: built-in node types cannot be enabled for generic writes' USING ERRCODE = 'GPRVL';
    END IF;
    RETURN NEW;
END;
$$;

CREATE FUNCTION graph.check_project_key() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path TO 'pg_catalog', 'pg_temp'
    AS $$
BEGIN
    -- The same slug as public.tickets.project and the other project references.
    IF NEW.key !~ '^[a-z0-9][a-z0-9-]{0,39}$' THEN
        RAISE EXCEPTION 'key: a project key is a slug of lowercase letters, digits and hyphens' USING ERRCODE = 'GPRVL';
    END IF;
    RETURN NEW;
END;
$$;

REVOKE ALL ON FUNCTION graph.check_project_key() FROM PUBLIC;

CREATE TRIGGER check_project_key BEFORE INSERT ON graph.node FOR EACH ROW
WHEN (NEW.kind = 'project') EXECUTE FUNCTION graph.check_project_key();

CREATE FUNCTION graph.install_project_writes() RETURNS trigger
    LANGUAGE plpgsql SET search_path TO 'pg_catalog', 'pg_temp' AS $$
BEGIN
    INSERT INTO graph.node_kind (account, kind) VALUES (NEW.account, 'project') ON CONFLICT DO NOTHING;
    INSERT INTO graph.node_write_policy (account, kind) VALUES (NEW.account, 'project') ON CONFLICT DO NOTHING;
    RETURN NULL;
END;
$$;

REVOKE ALL ON FUNCTION graph.install_project_writes() FROM PUBLIC;
CREATE TRIGGER install_project_writes AFTER INSERT ON public.instance
FOR EACH ROW EXECUTE FUNCTION graph.install_project_writes();

INSERT INTO graph.node_kind (account, kind) SELECT account, 'project' FROM public.instance ON CONFLICT DO NOTHING;
INSERT INTO graph.node_write_policy (account, kind) SELECT account, 'project' FROM public.instance ON CONFLICT DO NOTHING;

-- Repository membership belongs to the graph: a signed-in writer connects and disconnects it under the circle
-- policies of graph.edge. The other delivery links still cite source evidence and stay with the delivery importer.
CREATE OR REPLACE FUNCTION graph.delivery_edge_guard() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path TO 'pg_catalog', 'pg_temp'
    AS $$
BEGIN
    IF (NEW.src_kind, NEW.rel, NEW.dst_kind) = ('repository', 'in_project', 'project') THEN
        RETURN NEW;
    END IF;
    IF current_setting('hub.actor_kind', true) IS DISTINCT FROM 'seed'
        OR current_setting('hub.actor', true) IS DISTINCT FROM 'seed:delivery' THEN
        RAISE EXCEPTION 'delivery_seed_required' USING ERRCODE = 'GRDEL';
    END IF;
    RETURN NEW;
END;
$$;

-- Installation property declarations from the seed (`ontology.json`), applied by `hub migrate` as the owner.
-- Same entry shape as the `properties` section of applyOntology. A definition takes the scope of its target type.
-- Repeating a declaration adds nothing; a different descriptor for an existing key is a conflict.
CREATE FUNCTION graph.seed_property_definitions(p_definitions jsonb) RETURNS jsonb
    LANGUAGE plpgsql SET search_path TO 'pg_catalog', 'pg_temp' AS $$
DECLARE
    v_account text := public.instance_account();
    v_entry jsonb;
    v_kind text;
    v_rel text;
    v_src text;
    v_dst text;
    v_key text;
    v_descriptor jsonb;
    v_old jsonb;
    v_added integer := 0;
    v_revision integer;
BEGIN
    IF jsonb_typeof(p_definitions) IS DISTINCT FROM 'object' OR p_definitions - 'properties' <> '{}'::jsonb
        OR jsonb_typeof(coalesce(p_definitions -> 'properties', '[]')) <> 'array'
    THEN
        RAISE EXCEPTION 'ontology seed: expected {"properties": [...]}' USING ERRCODE = '22023';
    END IF;
    PERFORM set_config('hub.actor', 'seed:ontology', true), set_config('hub.actor_kind', 'seed', true);
    PERFORM pg_advisory_xact_lock(hashtextextended('graph.ontology.names', 0));
    FOR v_entry IN SELECT value FROM jsonb_array_elements(coalesce(p_definitions -> 'properties', '[]')) LOOP
        v_kind := v_entry ->> 'nodeKind';
        v_rel := v_entry ->> 'edgeType';
        v_src := v_entry ->> 'from';
        v_dst := v_entry ->> 'to';
        v_key := v_entry ->> 'key';
        IF NOT (graph.valid_ontology_entry(v_entry, ARRAY['nodeKind','key','type'], ARRAY['required'])
            OR graph.valid_ontology_entry(v_entry, ARRAY['edgeType','from','to','key','type'], ARRAY['required']))
            OR v_key !~ '^[A-Za-z][A-Za-z0-9_]{0,99}$'
            OR (v_entry ? 'required' AND jsonb_typeof(v_entry -> 'required') <> 'boolean')
        THEN
            RAISE EXCEPTION 'ontology seed: invalid property definition %', v_entry USING ERRCODE = '22023';
        END IF;
        IF NOT (CASE WHEN v_kind IS NOT NULL
            THEN EXISTS (SELECT FROM graph.node_kind WHERE (account, kind) = (v_account, v_kind))
            ELSE EXISTS (SELECT FROM graph.rel_shape WHERE (account, rel, src_kind, dst_kind) = (v_account, v_rel, v_src, v_dst))
        END) THEN
            RAISE EXCEPTION 'ontology seed: unknown target of %', v_entry USING ERRCODE = '22023';
        END IF;
        v_descriptor := jsonb_build_object('type', v_entry ->> 'type',
            'required', coalesce((v_entry ->> 'required')::boolean, false));
        SELECT d.descriptor || jsonb_build_object('required', coalesce(d.descriptor -> 'required', 'false'::jsonb))
        INTO v_old FROM graph.property_definition d
        WHERE (d.account, d.node_kind, d.rel, d.src_kind, d.dst_kind, d.key) IS NOT DISTINCT FROM
            (v_account, v_kind, v_rel, v_src, v_dst, v_key);
        IF FOUND THEN
            IF v_old <> v_descriptor THEN
                RAISE EXCEPTION 'ontology seed: % conflicts with the catalog', v_entry USING ERRCODE = 'GRCFL';
            END IF;
            CONTINUE;
        END IF;
        INSERT INTO graph.property_definition (account, node_kind, rel, src_kind, dst_kind, key, descriptor)
        VALUES (v_account, v_kind, v_rel, v_src, v_dst, v_key, v_descriptor);
        IF graph.ontology_field_name_conflicts(v_account, v_kind, v_rel, v_src, v_dst, v_key) THEN
            RAISE EXCEPTION 'ontology seed: % conflicts with the catalog', v_entry USING ERRCODE = 'GRCFL';
        END IF;
        v_added := v_added + 1;
    END LOOP;
    SELECT revision INTO v_revision FROM graph.ontology_revision WHERE singleton FOR UPDATE;
    IF v_added > 0 THEN
        v_revision := v_revision + 1;
        UPDATE graph.ontology_revision SET revision = v_revision WHERE singleton;
        INSERT INTO graph.ontology_edit_audit (circle, revision, actor, actor_kind, definitions)
        VALUES (NULL, v_revision, 'seed:ontology', 'seed', p_definitions);
    END IF;
    RETURN jsonb_build_object('revision', v_revision, 'added', v_added);
END;
$$;

REVOKE ALL ON FUNCTION graph.seed_property_definitions(jsonb) FROM PUBLIC, hub, hub_web;
