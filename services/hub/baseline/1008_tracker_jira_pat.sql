-- A PAT write keeps the original actor, even when other people edit the same ticket before polling.
CREATE TABLE sync.jira_pat_projects (
    account text NOT NULL,
    hub_project text NOT NULL,
    PRIMARY KEY (account, hub_project)
);

CREATE TABLE sync.jira_pat_pending (
    -- The journal trigger supplies the ID; keep the journal's own TRUNCATE guard reachable.
    change_id bigint PRIMARY KEY,
    account text NOT NULL,
    ticket_seq bigint NOT NULL REFERENCES public.tickets(seq),
    hub_project text NOT NULL,
    value jsonb NOT NULL,
    attempts integer NOT NULL DEFAULT 0,
    next_try timestamp with time zone NOT NULL DEFAULT now(),
    last_error text
);

CREATE INDEX jira_pat_pending_ticket ON sync.jira_pat_pending (account, ticket_seq, hub_project, change_id);
CREATE INDEX jira_pat_pending_due ON sync.jira_pat_pending (account, next_try, change_id);

CREATE FUNCTION sync.jira_pat_enqueue() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path TO 'pg_catalog', 'pg_temp'
    AS $$
DECLARE
    v_project text;
    v_value jsonb;
BEGIN
    SELECT t.project, CASE WHEN NEW.field = 'created' THEN
        jsonb_build_object('summary', t.summary, 'body', t.body, 'status', t.status)
        ELSE NEW.new END
    INTO v_project, v_value
    FROM public.tickets t
    JOIN sync.jira_pat_projects p ON p.account = NEW.account AND p.hub_project = t.project
    WHERE t.seq = NEW.ticket_seq AND NEW.account = public.instance_account();
    IF NOT FOUND THEN
        RETURN NULL;
    END IF;

    IF NEW.edge_id IS NOT NULL THEN
        SELECT jsonb_build_object('rel', e.rel, 'target_seq', target.ticket_seq,
                                  'active', NEW.new ->> 'close_reason' IS NULL)
        INTO v_value
        FROM graph.edge e
        JOIN graph.ticket source ON source.account = e.account AND source.node_id = e.src
        JOIN graph.ticket target ON target.account = e.account AND target.node_id = e.dst
        WHERE e.account = NEW.account AND e.id = NEW.edge_id AND source.ticket_seq = NEW.ticket_seq
          AND NEW.field = 'edge:' || e.rel AND NEW.new ->> 'state' = 'confirmed'
          AND (NEW.new ->> 'close_reason' IS NULL OR NEW.old ->> 'state' = 'confirmed');
        IF NOT FOUND THEN
            RETURN NULL;
        END IF;
    ELSIF NEW.field NOT IN ('created', 'summary', 'status') THEN
        RETURN NULL;
    END IF;

    INSERT INTO sync.jira_pat_pending (change_id, account, ticket_seq, hub_project, value)
    VALUES (NEW.id, NEW.account, NEW.ticket_seq, v_project, v_value);
    RETURN NULL;
END;
$$;

CREATE TRIGGER jira_pat_enqueue AFTER INSERT ON public.ticket_change FOR EACH ROW
    WHEN (NEW.actor_kind IN ('human', 'agent') AND NEW.actor LIKE 'user:_%')
    EXECUTE FUNCTION sync.jira_pat_enqueue();

GRANT SELECT, INSERT, DELETE ON TABLE sync.jira_pat_projects TO hub;
GRANT SELECT, INSERT, UPDATE, DELETE ON TABLE sync.jira_pat_pending TO hub;
REVOKE ALL ON FUNCTION sync.jira_pat_enqueue() FROM PUBLIC;
GRANT EXECUTE ON FUNCTION sync.jira_pat_enqueue() TO hub;
