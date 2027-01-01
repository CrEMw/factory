-- Tickets that repeat. The next one is made when the current one is done, so no schedule has to run, and there are never
-- two open ones. The repetition moves to the next ticket: to finish the old one again makes nothing.

LOCK TABLE public.tickets IN ACCESS EXCLUSIVE MODE;

-- An ISO 8601 duration of one unit: P7D, P2W, P1M, P1Y.
ALTER TABLE public.tickets ADD COLUMN repeat_every text CHECK (repeat_every ~ '^P[1-9][0-9]{0,2}[DWMY]$'),
    -- The day of the month that the series began with. A date at the end of a shorter month does not show it.
    ADD COLUMN repeat_day smallint;

CREATE FUNCTION public.ticket_repeated() RETURNS trigger
    LANGUAGE plpgsql SET search_path TO 'pg_catalog', 'pg_temp' AS $$
DECLARE
    v_seq bigint := graph.next_node_id();
    v_today date := (now() AT TIME ZONE public.instance_timezone())::date;
    v_from date := coalesce(NEW.due_on, v_today);
    v_month_end date := (date_trunc('month', v_from) + interval '1 month - 1 day')::date;
    v_day smallint := CASE WHEN NEW.repeat_every ~ '[MY]$' THEN
        greatest(date_part('day', v_from), CASE WHEN v_from = v_month_end THEN NEW.repeat_day END) END;
    v_due date;
    v_step int := 0;
BEGIN
    -- Dates that have passed are left out.
    LOOP
        v_step := v_step + 1;
        v_due := (v_from + v_step * NEW.repeat_every::interval)::date;
        IF v_day IS NOT NULL THEN
            v_month_end := (date_trunc('month', v_due) + interval '1 month - 1 day')::date;
            v_due := least(date_trunc('month', v_due)::date + v_day - 1, v_month_end);
        END IF;
        EXIT WHEN v_due > v_today;
    END LOOP;
    -- The ticket trigger keeps a node that is already there, and with it the circle.
    INSERT INTO graph.node (id, kind, key, circle_labels, writer_circle)
    SELECT v_seq, 'ticket', v_seq::text, n.circle_labels, n.writer_circle
    FROM graph.ticket g JOIN graph.node n ON (n.account, n.id) = (g.account, g.node_id) WHERE g.ticket_seq = NEW.seq;
    INSERT INTO public.tickets (seq, code, project, summary, body, priority, tags) OVERRIDING SYSTEM VALUE
    VALUES (v_seq, graph.short_id(v_seq), NEW.project, NEW.summary, NEW.body, NEW.priority, NEW.tags);
    -- An update of its own, so that the journal has the date and reminds of it.
    UPDATE public.tickets SET due_on = v_due, repeat_every = NEW.repeat_every, repeat_day = v_day WHERE seq = v_seq;
    -- The circle of the ticket writes the copied links, so that whoever may finish the ticket may make them.
    INSERT INTO graph.edge (src, src_kind, rel, dst, dst_kind, writer_circle)
    SELECT v_seq, 'ticket', e.rel, e.dst, e.dst_kind, n.writer_circle
    FROM graph.ticket g JOIN graph.node n ON (n.account, n.id) = (g.account, g.node_id)
    JOIN graph.edge e ON (e.account, e.src) = (g.account, g.node_id)
    WHERE g.ticket_seq = NEW.seq AND e.rel IN ('assigned_to', 'in_component') AND e.state = 'confirmed' AND e.valid_to IS NULL;
    NEW.repeat_every := NULL;
    RETURN NEW;
END;
$$;
CREATE TRIGGER ticket_repeated BEFORE UPDATE OF status ON public.tickets FOR EACH ROW
    WHEN (NEW.status = 'done' AND OLD.status <> 'done' AND NEW.repeat_every IS NOT NULL) EXECUTE FUNCTION public.ticket_repeated();

-- A date or a repetition that people set begins the series anew. By its name it runs before ticket_repeated.
-- The next ticket of a series has no day before it gets one, so it keeps it.
CREATE FUNCTION public.ticket_due_changed() RETURNS trigger
    LANGUAGE plpgsql SET search_path TO 'pg_catalog', 'pg_temp' AS $$
BEGIN
    NEW.repeat_day := NULL;
    RETURN NEW;
END;
$$;
CREATE TRIGGER ticket_due_changed BEFORE UPDATE OF due_on, repeat_every ON public.tickets FOR EACH ROW
    WHEN (OLD.repeat_day IS NOT NULL AND (OLD.due_on, OLD.repeat_every) IS DISTINCT FROM (NEW.due_on, NEW.repeat_every))
    EXECUTE FUNCTION public.ticket_due_changed();

CREATE OR REPLACE VIEW datalog.ticket_object WITH (security_invoker = true) AS
SELECT o.ref AS c0, t.summary, t.project, t.body, t.priority, t.status, t.tags, o.writer_circle, o.private_owner,
       t.seq, t.created_at, t.updated_at, t.due_on, t.waiting_for, t.repeat_every
FROM datalog.object o JOIN graph.ticket g ON g.node_id = o.id JOIN public.tickets t ON t.seq = g.ticket_seq
WHERE o.kind = 'ticket';
CREATE VIEW datalog.hub_repeat WITH (security_invoker = true) AS
SELECT c0, to_jsonb(repeat_every) AS c1, writer_circle, private_owner FROM datalog.ticket_object WHERE repeat_every IS NOT NULL;
GRANT SELECT ON datalog.hub_repeat TO hub;

CREATE OR REPLACE FUNCTION public.ticket_change_log() RETURNS trigger
    LANGUAGE plpgsql SET search_path TO 'pg_catalog', 'pg_temp' AS $$
DECLARE
    v_who text[] := public.hub_actor();
BEGIN
    INSERT INTO public.ticket_change(ticket_seq, field, old, new, actor, actor_kind, body_before)
    SELECT NEW.seq, c.field, c.old, c.new, v_who[1], v_who[2], CASE c.field WHEN 'body' THEN OLD.body END
    FROM (VALUES
        ('project', to_jsonb(OLD.project), to_jsonb(NEW.project)),
        ('summary', to_jsonb(OLD.summary), to_jsonb(NEW.summary)),
        ('status', to_jsonb(OLD.status), to_jsonb(NEW.status)),
        ('priority', to_jsonb(OLD.priority), to_jsonb(NEW.priority)),
        ('tags', to_jsonb(OLD.tags), to_jsonb(NEW.tags)),
        ('due', to_jsonb(OLD.due_on), to_jsonb(NEW.due_on)),
        ('waiting', to_jsonb(OLD.waiting_for), to_jsonb(NEW.waiting_for)),
        ('repeat', to_jsonb(OLD.repeat_every), to_jsonb(NEW.repeat_every)),
        ('transcript_ref', to_jsonb(OLD.transcript_ref), to_jsonb(NEW.transcript_ref)),
        ('body', jsonb_build_object('bytes', octet_length(OLD.body), 'md5', md5(OLD.body)),
                 jsonb_build_object('bytes', octet_length(NEW.body), 'md5', md5(NEW.body)))
    ) AS c(field, old, new)
    WHERE c.old IS DISTINCT FROM c.new;
    RETURN NULL;
END;
$$;

-- hub_view is the second declaration, after hub_note, that people write facts for.
ALTER POLICY read ON datalog.predicate USING (graph.fact_visible(circle_labels)
    OR ((managed OR name IN ('hub_note', 'hub_view')) AND current_setting('hub.actor_kind', true) IN ('human', 'agent')));
