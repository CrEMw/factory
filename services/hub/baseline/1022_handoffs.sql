-- A handoff and every copy of its source material stay under the initiating identity.
ALTER TABLE graph.node ADD COLUMN work_owner text,
    ADD COLUMN work_ticket bigint REFERENCES graph.node(id),
    ADD CONSTRAINT work_owner_required CHECK (
        (kind IN ('handoff', 'work_session', 'work_message', 'work_evidence', 'work_decision')) = (work_owner IS NOT NULL)
        AND (work_owner IS NULL) = (work_ticket IS NULL)
        AND (work_owner IS NULL OR work_owner ~ '^user:[A-Za-z0-9_-]{1,128}$')
    );
CREATE UNIQUE INDEX handoff_request_key ON graph.node(account, work_owner, (properties->>'request_key'))
WHERE kind = 'handoff';

CREATE FUNCTION graph.work_principal() RETURNS text
    LANGUAGE sql STABLE SET search_path TO 'pg_catalog', 'pg_temp' AS $$
    SELECT current_setting('hub.actor', true)
    WHERE current_setting('hub.actor_kind', true) IN ('human', 'agent')
      AND current_setting('hub.actor', true) ~ '^user:[A-Za-z0-9_-]{1,128}$'
$$;

CREATE FUNCTION graph.work_write(p_owner text) RETURNS boolean
    LANGUAGE sql STABLE SET search_path TO 'pg_catalog', 'pg_temp' AS $$
    SELECT p_owner = graph.work_principal() AND current_setting('hub.handoff_write', true) = 'on'
$$;

CREATE FUNCTION graph.work_ticket_readable(p_account text, p_ticket bigint) RETURNS boolean
    LANGUAGE sql STABLE SECURITY DEFINER SET search_path TO 'pg_catalog', 'pg_temp' AS $$
    SELECT EXISTS (SELECT FROM graph.node n
        WHERE (n.account,n.id,n.kind) = (p_account,p_ticket,'ticket') AND n.retired_at IS NULL
          AND graph.node_readable(n.account,n.kind,n.id,n.key,n.circle_labels))
$$;

CREATE POLICY work_node_read ON graph.node AS RESTRICTIVE FOR SELECT TO hub
USING (work_owner IS NULL OR (
    work_owner = graph.work_principal() AND graph.work_ticket_readable(account,work_ticket)));
CREATE POLICY work_node_create ON graph.node AS RESTRICTIVE FOR INSERT TO hub
WITH CHECK (work_owner IS NULL OR graph.work_write(work_owner));
CREATE POLICY work_node_update ON graph.node AS RESTRICTIVE FOR UPDATE TO hub
USING (work_owner IS NULL OR graph.work_write(work_owner))
WITH CHECK (work_owner IS NULL OR graph.work_write(work_owner));

CREATE FUNCTION graph.work_edge_write(p_account text, p_src bigint, p_dst bigint) RETURNS boolean
    LANGUAGE sql STABLE SECURITY DEFINER SET search_path TO 'pg_catalog', 'pg_temp' AS $$
    SELECT NOT EXISTS (SELECT FROM graph.node n
        WHERE n.account = p_account AND n.id IN (p_src, p_dst) AND n.work_owner IS NOT NULL
          AND NOT coalesce(graph.work_write(n.work_owner), false))
$$;

CREATE POLICY work_edge_create ON graph.edge AS RESTRICTIVE FOR INSERT TO hub
WITH CHECK (graph.work_edge_write(account, src, dst));
CREATE POLICY work_edge_update ON graph.edge AS RESTRICTIVE FOR UPDATE TO hub
USING (graph.work_edge_write(account, src, dst))
WITH CHECK (graph.work_edge_write(account, src, dst));

CREATE TABLE graph.handoff_outbox (
    node_id bigint PRIMARY KEY REFERENCES graph.node (id),
    state text NOT NULL DEFAULT 'queued'
        CHECK (state IN ('queued', 'dispatching', 'accepted', 'delivered', 'acknowledged', 'completed', 'released')),
    receipt text,
    CHECK (state <> 'accepted' OR receipt IS NOT NULL),
    CHECK (state NOT IN ('queued', 'dispatching') OR receipt IS NULL),
    UNIQUE(receipt)
);
CREATE TABLE graph.handoff_event (
    node_id bigint NOT NULL REFERENCES graph.handoff_outbox,
    event_key text NOT NULL,
    kind text NOT NULL,
    input jsonb NOT NULL,
    actor text NOT NULL DEFAULT graph.work_principal(),
    recorded_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    actor_meta jsonb DEFAULT nullif(current_setting('hub.actor_meta', true), '')::jsonb,
    PRIMARY KEY (node_id, event_key)
);
ALTER TABLE graph.handoff_outbox ENABLE ROW LEVEL SECURITY;
ALTER TABLE graph.handoff_event ENABLE ROW LEVEL SECURITY;
CREATE POLICY handoff_outbox_read ON graph.handoff_outbox FOR SELECT TO hub
USING (EXISTS (SELECT FROM graph.node n WHERE n.id = node_id));
CREATE POLICY handoff_outbox_write ON graph.handoff_outbox FOR ALL TO hub
USING (EXISTS (SELECT FROM graph.node n WHERE n.id = node_id AND graph.work_write(n.work_owner)))
WITH CHECK (EXISTS (SELECT FROM graph.node n WHERE n.id = node_id AND graph.work_write(n.work_owner)));
CREATE POLICY handoff_event_read ON graph.handoff_event FOR SELECT TO hub
USING (EXISTS (SELECT FROM graph.node n WHERE n.id = node_id));
CREATE POLICY handoff_event_record ON graph.handoff_event FOR INSERT TO hub
WITH CHECK (actor = graph.work_principal() AND
    EXISTS (SELECT FROM graph.node n WHERE n.id = node_id AND graph.work_write(n.work_owner)));

REVOKE ALL ON FUNCTION graph.work_principal(), graph.work_write(text), graph.work_ticket_readable(text,bigint),
    graph.work_edge_write(text,bigint,bigint) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION graph.work_principal(), graph.work_write(text), graph.work_ticket_readable(text,bigint),
    graph.work_edge_write(text,bigint,bigint) TO hub;
GRANT SELECT, INSERT, UPDATE ON graph.handoff_outbox TO hub;
GRANT SELECT, INSERT ON graph.handoff_event TO hub;

-- Register on the actual installation account. These types inherit the ticket's
-- fact scope rather than the installation-wide scope of built-in types.
CREATE FUNCTION graph.install_work_catalog() RETURNS trigger
    LANGUAGE plpgsql SET search_path TO 'pg_catalog', 'pg_temp' AS $$
DECLARE
    installation text := NEW.account;
BEGIN
INSERT INTO graph.node_kind (account, kind)
SELECT installation, label
FROM unnest(ARRAY['ticket','project','handoff','work_session','work_message','work_evidence','work_decision']) label
ON CONFLICT DO NOTHING;

INSERT INTO graph.node_write_policy(account, kind)
VALUES (installation, 'handoff') ON CONFLICT DO NOTHING;

INSERT INTO graph.rel_shape (account, rel, src_kind, dst_kind)
SELECT installation, shape.rel, shape.src, shape.dst FROM (VALUES
    ('handoff_ticket', 'handoff', 'ticket'),
    ('handoff_request', 'handoff', 'work_message'),
    ('handoff_source', 'handoff', 'work_session'),
    ('handoff_destination', 'handoff', 'work_session'),
    ('handoff_evidence', 'handoff', 'work_evidence'),
    ('handoff_decision', 'handoff', 'work_decision'),
    ('work_message_session', 'work_message', 'work_session'),
    ('work_decision_source', 'work_decision', 'work_message'),
    ('work_decision_project', 'work_decision', 'project'),
    ('ticket_implements', 'ticket', 'work_decision')
) shape(rel,src,dst) ON CONFLICT DO NOTHING;

INSERT INTO graph.property_definition(account, node_kind, key, descriptor)
SELECT n.account, n.kind, field.key, jsonb_build_object('type', field.typ)
FROM graph.node_kind n JOIN (VALUES
    ('handoff','request_key','string'),
    ('handoff','ticket_code','string'),
    ('handoff','source_session','string'),
    ('handoff','destination_session','string'),
    ('handoff','message_ref','string'),
    ('handoff','message_author','string'),
    ('handoff','message_text','string'),
    ('handoff','message_sha256','string'),
    ('handoff','message_at','datetime'),
    ('handoff','decision','string'),
    ('handoff','decision_ref','string'),
    ('handoff','reason','string'),
    ('handoff','transition','string'),
    ('handoff','event_key','string'),
    ('handoff','receipt','string'),
    ('handoff','observed_at','datetime'),
    ('handoff','evidence','array'),
    ('handoff','delivery_state','string'),
    ('work_session','source_ref','string'),
    ('work_message','source_ref','string'),
    ('work_message','source_author','string'),
    ('work_message','submitted_by','string'),
    ('work_message','message_text','string'),
    ('work_message','message_sha256','string'),
    ('work_message','message_at','datetime'),
    ('work_decision','source_ref','string'),
    ('work_evidence','source_ref','string'),
    ('work_evidence','evidence_kind','string'),
    ('work_evidence','observed_at','datetime'),
    ('work_evidence','revision','string')
) field(kind,key,typ) ON n.kind = field.kind
WHERE n.account = installation ON CONFLICT DO NOTHING;
    RETURN NULL;
END;
$$;

REVOKE ALL ON FUNCTION graph.install_work_catalog() FROM PUBLIC;
CREATE TRIGGER install_work_catalog AFTER INSERT ON public.instance
FOR EACH ROW EXECUTE FUNCTION graph.install_work_catalog();
-- Already-initialized installations use the same registration as a fresh seed.
CREATE TRIGGER install_work_catalog_upgrade AFTER UPDATE OF account ON public.instance
FOR EACH ROW EXECUTE FUNCTION graph.install_work_catalog();
UPDATE public.instance SET account = account;
DROP TRIGGER install_work_catalog_upgrade ON public.instance;

CREATE POLICY work_node_delete ON graph.node AS RESTRICTIVE FOR DELETE TO hub USING (work_owner IS NULL);
CREATE POLICY work_edge_delete ON graph.edge AS RESTRICTIVE FOR DELETE TO hub
USING (graph.work_edge_write(account, src, dst));

-- The legacy ticket history is broader than an owner-private handoff. Its
-- trigger must never copy these edges or the actor's private write claim.
DROP TRIGGER edge_change ON graph.edge;
CREATE TRIGGER edge_change AFTER INSERT OR UPDATE ON graph.edge FOR EACH ROW
WHEN (NEW.src_kind NOT IN ('handoff', 'work_session', 'work_message', 'work_evidence', 'work_decision')
  AND NEW.dst_kind NOT IN ('handoff', 'work_session', 'work_message', 'work_evidence', 'work_decision'))
EXECUTE FUNCTION public.edge_change_log();
