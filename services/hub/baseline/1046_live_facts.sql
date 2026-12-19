-- Only installations with a managed catalog participate. Serialize reconciliation
-- with the seed too. Under repeatable read a stale writer must retry (40001).
CREATE TABLE datalog.graph_epoch (singleton boolean PRIMARY KEY CHECK (singleton));
INSERT INTO datalog.graph_epoch VALUES (true);
CREATE TABLE datalog.graph_dirty (writer xid8 PRIMARY KEY);
REVOKE ALL ON datalog.graph_epoch, datalog.graph_dirty FROM PUBLIC, hub, hub_web;

CREATE FUNCTION datalog.reconcile_graph() RETURNS bigint
LANGUAGE plpgsql SET search_path = pg_catalog, pg_temp AS $$
DECLARE
    removed bigint;
    additions datalog.graph_rows[];
BEGIN
    UPDATE datalog.graph_epoch SET singleton=true;
    -- Read the classified source once. Both differences use the same snapshot.
    -- Insert only after retiring old values of functional predicates.
    WITH live AS MATERIALIZED (TABLE datalog.graph_rows),
    retired AS (
        DELETE FROM datalog.fact f WHERE starts_with(f.source_key,'legacy:graph:')
          AND NOT EXISTS (SELECT FROM live r WHERE r.predicate=f.predicate
            AND r.source_key=f.source_key AND r.args=f.args AND r.circle_labels=f.circle_labels
            AND r.writer_circle=f.writer_circle AND r.private_owner IS NOT DISTINCT FROM f.private_owner)
        RETURNING 1
    ), missing AS (
        TABLE live EXCEPT
        SELECT predicate,args,circle_labels,writer_circle,private_owner,source_key
        FROM datalog.fact WHERE starts_with(source_key,'legacy:graph:')
    )
    SELECT (SELECT count(*) FROM retired), ARRAY(SELECT ROW(m.*)::datalog.graph_rows FROM missing m)
    INTO removed, additions;
    INSERT INTO datalog.fact(predicate,args,circle_labels,writer_circle,private_owner,source_key)
        SELECT * FROM unnest(additions);
    RETURN removed + cardinality(additions);
END
$$;
REVOKE ALL ON FUNCTION datalog.reconcile_graph() FROM PUBLIC, hub, hub_web;

-- One deferred reconciliation per transaction. Keep the marker outside the
-- caller's control and never publish intermediate states from multi-step imports.
CREATE FUNCTION datalog.mark_graph() RETURNS trigger
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, pg_temp AS $$
BEGIN
    IF EXISTS (SELECT FROM datalog.predicate WHERE managed) THEN
        INSERT INTO datalog.graph_dirty VALUES (pg_current_xact_id()) ON CONFLICT DO NOTHING;
    END IF;
    RETURN NULL;
END
$$;
CREATE FUNCTION datalog.flush_graph() RETURNS trigger
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, pg_temp AS $$
BEGIN
    DELETE FROM datalog.graph_dirty WHERE writer=NEW.writer;
    PERFORM datalog.reconcile_graph();
    RETURN NULL;
END
$$;
REVOKE ALL ON FUNCTION datalog.mark_graph(), datalog.flush_graph() FROM PUBLIC, hub, hub_web;
CREATE CONSTRAINT TRIGGER flush_graph AFTER INSERT ON datalog.graph_dirty
    DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION datalog.flush_graph();

DO $$
DECLARE
    src regclass;
BEGIN
    FOREACH src IN ARRAY ARRAY['graph.node','graph.edge','graph.ticket','public.tickets',
      'graph.meeting_capture','graph.meeting_occurrence','graph.meeting_series','graph.meeting_ticket']::regclass[]
    LOOP
        EXECUTE format('CREATE TRIGGER mark_graph AFTER INSERT OR UPDATE OR DELETE OR TRUNCATE ON %s
            FOR EACH STATEMENT EXECUTE FUNCTION datalog.mark_graph()',src);
    END LOOP;
END
$$;
