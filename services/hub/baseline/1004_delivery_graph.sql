-- Register delivery nodes and relationships for existing and newly seeded installations.
INSERT INTO graph.node_kind (account, kind)
SELECT scopes.account, kinds.kind
FROM (SELECT 'template' AS account UNION SELECT account FROM public.instance WHERE id) scopes
CROSS JOIN (VALUES ('repository'), ('pull_request'), ('jira_issue'), ('replit_task')) kinds(kind)
ON CONFLICT DO NOTHING;

-- Each PR key already contains its canonical repository URL.
INSERT INTO graph.rel_shape (account, rel, src_kind, dst_kind, single, acyclic, needs_confirm)
SELECT scopes.account, shapes.rel, shapes.src_kind, shapes.dst_kind, false, false, false
FROM (SELECT 'template' AS account UNION SELECT account FROM public.instance WHERE id) scopes
CROSS JOIN (VALUES
    ('in_project', 'repository', 'project'),
    ('in_repository', 'pull_request', 'repository'),
    ('tracks', 'pull_request', 'jira_issue'),
    ('from_replit_task', 'pull_request', 'replit_task')
) shapes(rel, src_kind, dst_kind)
ON CONFLICT DO NOTHING;

-- Delivery links cite externally verified facts from the installation seed. Generic edge writes must not
-- add or remove that evidence. A future importer needs its own explicitly authorized actor.
CREATE FUNCTION graph.delivery_edge_guard() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path TO 'pg_catalog', 'pg_temp'
    AS $$
BEGIN
    IF current_setting('hub.actor_kind', true) IS DISTINCT FROM 'seed'
        OR current_setting('hub.actor', true) IS DISTINCT FROM 'seed:delivery' THEN
        RAISE EXCEPTION 'delivery_seed_required' USING ERRCODE = 'GRDEL';
    END IF;
    RETURN NEW;
END;
$$;

REVOKE ALL ON FUNCTION graph.delivery_edge_guard() FROM PUBLIC;
GRANT EXECUTE ON FUNCTION graph.delivery_edge_guard() TO hub;

CREATE TRIGGER delivery_edge_guard BEFORE INSERT OR UPDATE ON graph.edge FOR EACH ROW
WHEN ((NEW.src_kind, NEW.rel, NEW.dst_kind) IN (
    ('repository', 'in_project', 'project'),
    ('pull_request', 'in_repository', 'repository'),
    ('pull_request', 'tracks', 'jira_issue'),
    ('pull_request', 'from_replit_task', 'replit_task')
)) EXECUTE FUNCTION graph.delivery_edge_guard();
