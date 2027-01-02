-- A local object's binding is immutable. Ordinary fact writes still require the
-- writer's existing RLS grant and cannot extend imported graph predicates.
ALTER POLICY native_only ON datalog.fact WITH CHECK (
    predicate IN (SELECT id FROM datalog.predicate WHERE NOT managed)
    OR (source_key='binding:v1' AND private_owner IS NULL AND circle_labels=ARRAY[writer_circle]
        AND starts_with(args->>0,'local:') AND args->>1=writer_circle
        AND predicate IN (SELECT id FROM datalog.predicate WHERE managed AND name='in_circle'))
);
CREATE UNIQUE INDEX one_local_circle ON datalog.fact ((args->0))
    WHERE source_key='binding:v1';

-- Follow the original ticket's current permissions, including in cursor replay.
CREATE FUNCTION datalog.ticket_ref_visible(source text, labels text[]) RETURNS boolean
LANGUAGE plpgsql STABLE SET search_path=pg_catalog,pg_temp AS $$
BEGIN
    IF source IS NULL OR NOT starts_with(source,'ticket-ref:') THEN RETURN true; END IF;
    RETURN EXISTS (SELECT FROM graph.node n
        WHERE n.account=public.instance_account() AND n.kind='ticket' AND n.retired_at IS NULL
          AND n.scope_id::text=split_part(source,':',2) AND labels=ARRAY[n.writer_circle]
          AND datalog.visible(n.circle_labels,n.work_owner));
END
$$;
REVOKE ALL ON FUNCTION datalog.ticket_ref_visible(text,text[]) FROM PUBLIC,hub_web;
GRANT EXECUTE ON FUNCTION datalog.ticket_ref_visible(text,text[]) TO hub;
CREATE POLICY ticket_ref ON datalog.fact AS RESTRICTIVE TO hub
    USING (datalog.ticket_ref_visible(source_key,circle_labels));
CREATE POLICY ticket_ref ON datalog.event AS RESTRICTIVE FOR SELECT TO hub
    USING (datalog.ticket_ref_visible(source_key,circle_labels));
