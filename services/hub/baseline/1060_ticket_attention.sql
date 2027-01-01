-- Who holds a ticket, whom it waits for, when it is due, and its changes as facts. Who holds a ticket is not stored: the
-- journal already has the change that took it into work.

-- The order of every writer: tickets, then the journal. The previous release still writes while this runs.
LOCK TABLE public.tickets IN ACCESS EXCLUSIVE MODE;

ALTER TABLE public.tickets ADD COLUMN due_on date, ADD COLUMN waiting_for text;
CREATE INDEX tickets_due ON public.tickets (due_on) WHERE due_on IS NOT NULL;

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
        ('transcript_ref', to_jsonb(OLD.transcript_ref), to_jsonb(NEW.transcript_ref)),
        ('body', jsonb_build_object('bytes', octet_length(OLD.body), 'md5', md5(OLD.body)),
                 jsonb_build_object('bytes', octet_length(NEW.body), 'md5', md5(NEW.body)))
    ) AS c(field, old, new)
    WHERE c.old IS DISTINCT FROM c.new;
    RETURN NULL;
END;
$$;

-- The same rule as before, as a condition that the planner checks once for all rows and not as a function per row: the
-- lists below read the whole journal.
ALTER POLICY ticket_change_read ON public.ticket_change USING (
    account = (SELECT public.instance_account())
    AND EXISTS (SELECT FROM graph.ticket g WHERE g.account = (SELECT public.instance_account()) AND g.ticket_seq = ticket_change.ticket_seq)
    AND (edge_id IS NULL OR EXISTS (SELECT FROM graph.edge e WHERE e.account = ticket_change.account AND e.id = ticket_change.edge_id)));

-- A finished ticket waits for nobody.
CREATE FUNCTION public.ticket_finished() RETURNS trigger
    LANGUAGE plpgsql SET search_path TO 'pg_catalog', 'pg_temp' AS $$
BEGIN
    NEW.waiting_for := NULL;
    RETURN NEW;
END;
$$;
CREATE TRIGGER ticket_finished BEFORE UPDATE ON public.tickets FOR EACH ROW
    WHEN (NEW.waiting_for IS NOT NULL AND NEW.status IN ('done', 'cancelled')) EXECUTE FUNCTION public.ticket_finished();

-- The answer of the person that the ticket waits for, not of the person's agent, ends the wait.
CREATE FUNCTION public.ticket_answered() RETURNS trigger
    LANGUAGE plpgsql SET search_path TO 'pg_catalog', 'pg_temp' AS $$
BEGIN
    UPDATE public.tickets SET waiting_for = NULL, updated_at = now() WHERE seq = NEW.ticket_seq AND waiting_for = NEW.meta->>'owner';
    RETURN NULL;
END;
$$;
CREATE TRIGGER ticket_answered AFTER INSERT ON public.ticket_comment FOR EACH ROW
    WHEN (NEW.actor_kind = 'human') EXECUTE FUNCTION public.ticket_answered();

-- The last change that took a ticket into work: whose it is, which session the agent named, and since when.
CREATE VIEW public.ticket_holder WITH (security_invoker = true) AS
SELECT t.seq AS ticket_seq, h.holder, h.session, h.since
FROM public.tickets t CROSS JOIN LATERAL (
    SELECT coalesce(c.meta->>'owner', c.actor) AS holder, c.meta #>> '{claim,session}' AS session, c.at AS since
    FROM public.ticket_change c
    WHERE c.account = (SELECT public.instance_account()) AND c.ticket_seq = t.seq
      AND ((c.field = 'status' AND c.new = '"doing"') OR (c.field = 'created' AND c.new->>'status' = 'doing'))
    ORDER BY c.id DESC LIMIT 1) h
WHERE t.status = 'doing';
REVOKE ALL ON public.ticket_holder FROM hub, hub_web;
GRANT SELECT ON public.ticket_holder TO hub;

CREATE OR REPLACE VIEW datalog.ticket_object WITH (security_invoker = true) AS
SELECT o.ref AS c0, t.summary, t.project, t.body, t.priority, t.status, t.tags, o.writer_circle, o.private_owner,
       t.seq, t.created_at, t.updated_at, t.due_on, t.waiting_for
FROM datalog.object o JOIN graph.ticket g ON g.node_id = o.id JOIN public.tickets t ON t.seq = g.ticket_seq
WHERE o.kind = 'ticket';
CREATE VIEW datalog.hub_due WITH (security_invoker = true) AS
SELECT c0, to_jsonb(due_on) AS c1, writer_circle, private_owner FROM datalog.ticket_object WHERE due_on IS NOT NULL;
CREATE VIEW datalog.hub_waiting WITH (security_invoker = true) AS
SELECT c0, to_jsonb(waiting_for) AS c1, writer_circle, private_owner FROM datalog.ticket_object WHERE waiting_for IS NOT NULL;
CREATE VIEW datalog.hub_holder WITH (security_invoker = true) AS
SELECT o.c0, to_jsonb(h.holder) AS c1, to_jsonb(coalesce(h.session, '')) AS c2, to_jsonb(h.since) AS c3, o.writer_circle, o.private_owner
FROM datalog.ticket_object o JOIN public.ticket_holder h ON h.ticket_seq = o.seq;
CREATE VIEW datalog.hub_created WITH (security_invoker = true) AS
SELECT c0, to_jsonb(created_at) AS c1, writer_circle, private_owner FROM datalog.ticket_object;
-- The last change of any kind: fields, links and comments.
CREATE VIEW datalog.hub_updated WITH (security_invoker = true) AS
SELECT o.c0, to_jsonb(greatest(o.updated_at, (SELECT max(c.at) FROM public.ticket_change c
       WHERE c.account = (SELECT public.instance_account()) AND c.ticket_seq = o.seq))) AS c1, o.writer_circle, o.private_owner
FROM datalog.ticket_object o;
CREATE VIEW datalog.hub_change WITH (security_invoker = true) AS
SELECT DISTINCT o.c0, to_jsonb(c.at) AS c1, to_jsonb(c.field) AS c2, to_jsonb(coalesce(c.meta->>'owner', c.actor)) AS c3,
       to_jsonb(c.actor_kind) AS c4, to_jsonb(coalesce(c.meta #>> '{claim,session}', '')) AS c5,
       to_jsonb(coalesce(c.old #>> '{}', '')) AS c6, to_jsonb(coalesce(c.new #>> '{}', '')) AS c7, o.writer_circle, o.private_owner
FROM public.ticket_change c JOIN datalog.ticket_object o ON o.seq = c.ticket_seq;
GRANT SELECT ON datalog.hub_due, datalog.hub_waiting, datalog.hub_holder, datalog.hub_created, datalog.hub_updated, datalog.hub_change TO hub;

ALTER TABLE public.notification DROP CONSTRAINT notification_reason_check,
    ADD CONSTRAINT notification_reason_check CHECK (reason IN ('assigned', 'mentioned', 'comment', 'status', 'waiting', 'due'));

CREATE OR REPLACE FUNCTION public.notify_people() RETURNS trigger
    LANGUAGE plpgsql SECURITY DEFINER SET search_path TO 'pg_catalog', 'pg_temp' AS $$
DECLARE
    v_text text COLLATE pg_unicode_fast; -- letters and case of every script, also in a database with locale C
BEGIN
    IF NEW.field = 'comment' THEN
        IF NEW.new IS NULL THEN RETURN NULL; END IF;
        SELECT c.text INTO v_text FROM public.ticket_comment c WHERE c.id = (NEW.new #>> '{}')::bigint;
    ELSIF NEW.field IN ('created', 'summary', 'body') THEN
        SELECT t.summary || E'\n' || t.body INTO v_text FROM public.tickets t WHERE t.seq = NEW.ticket_seq;
    END IF;
    INSERT INTO public.notification (recipient, reason, change_id)
    SELECT DISTINCT ON (r.recipient) r.recipient, r.reason, NEW.id
    FROM (
        SELECT 1 AS rank, 'assigned' AS reason, 'user:' || l.user_id AS recipient
        FROM graph.edge e
        JOIN graph.person p ON (p.account, p.node_id) = (e.account, e.dst)
        JOIN graph.person_login l ON (l.account, l.handle) = (p.account, p.handle) AND l.retired_at IS NULL
        WHERE NEW.field = 'edge:assigned_to' AND e.id = NEW.edge_id AND e.valid_to IS NULL
          AND NEW.new->>'state' = 'confirmed' AND NEW.old->>'state' IS DISTINCT FROM 'confirmed'
        UNION ALL
        SELECT 1, 'waiting', 'user:' || l.user_id
        FROM graph.person_login l
        WHERE NEW.field = 'waiting' AND l.account = NEW.account AND l.handle = NEW.new #>> '{}' AND l.retired_at IS NULL
        UNION ALL
        SELECT 2, 'mentioned', 'user:' || l.user_id
        FROM graph.person p
        JOIN graph.person_login l ON (l.account, l.handle) = (p.account, p.handle) AND l.retired_at IS NULL
        WHERE strpos(v_text, '@') > 0 AND p.account = NEW.account
          AND EXISTS (SELECT FROM unnest(p.handle || p.aliases) name
                      WHERE v_text ~* ('(^|[^[:alnum:]_.@/-])@' || regexp_replace(name, '([^[:alnum:]])', '\\\1', 'g') || '\.*($|[^[:alnum:]_.-])'))
          AND (NEW.field = 'comment' OR NOT EXISTS (
              SELECT FROM public.notification n JOIN public.ticket_change c ON c.id = n.change_id
              WHERE n.recipient = 'user:' || l.user_id AND n.reason = 'mentioned' AND c.ticket_seq = NEW.ticket_seq AND c.field <> 'comment'))
        UNION ALL
        SELECT 3, NEW.field, who.actor
        FROM (
            SELECT 'user:' || l.user_id AS actor
            FROM graph.ticket g
            JOIN graph.edge e ON (e.account, e.src, e.rel) = (g.account, g.node_id, 'assigned_to') AND e.state = 'confirmed' AND e.valid_to IS NULL
            JOIN graph.person p ON (p.account, p.node_id) = (e.account, e.dst)
            JOIN graph.person_login l ON (l.account, l.handle) = (p.account, p.handle) AND l.retired_at IS NULL
            WHERE (g.account, g.ticket_seq) = (NEW.account, NEW.ticket_seq)
            UNION ALL
            SELECT c.actor FROM public.ticket_change c
            WHERE (c.account, c.ticket_seq) = (NEW.account, NEW.ticket_seq) AND c.field = 'created'
            UNION ALL
            SELECT c.actor FROM public.ticket_comment c WHERE NEW.field = 'comment' AND c.ticket_seq = NEW.ticket_seq
        ) who
        WHERE NEW.field IN ('comment', 'status') AND who.actor LIKE 'user:%'
    ) r
    WHERE r.recipient <> NEW.actor OR (r.reason = 'waiting' AND NEW.actor_kind = 'agent') -- an agent acts under the login of its person
    ORDER BY r.recipient, r.rank;
    RETURN NULL;
END;
$$;

-- Reminds the actor of due dates. An entry names the change that set the date, so each date reminds once, and a moved
-- date reminds again. SECURITY DEFINER: only this function and the trigger above write entries.
CREATE FUNCTION public.remind_due(p_days_ahead integer) RETURNS void
    LANGUAGE sql SECURITY DEFINER SET search_path TO 'pg_catalog', 'pg_temp' AS $$
    INSERT INTO public.notification (recipient, reason, change_id)
    SELECT me.actor, 'due', d.id
    FROM (SELECT current_setting('hub.actor', true) AS actor) me
    CROSS JOIN public.tickets t
    CROSS JOIN LATERAL (
        SELECT c.id, c.actor FROM public.ticket_change c
        WHERE (c.account, c.ticket_seq) = (public.instance_account(), t.seq) AND c.field = 'due' ORDER BY c.id DESC LIMIT 1) d
    WHERE t.due_on <= (now() AT TIME ZONE public.instance_timezone())::date + p_days_ahead
      AND t.status IN ('open', 'doing') AND me.actor LIKE 'user:%'
      AND (d.actor = me.actor
        OR EXISTS (SELECT FROM public.ticket_change c
            WHERE (c.account, c.ticket_seq) = (public.instance_account(), t.seq) AND c.field = 'created' AND c.actor = me.actor)
        OR EXISTS (SELECT FROM graph.ticket g
            JOIN graph.edge e ON (e.account, e.src, e.rel) = (g.account, g.node_id, 'assigned_to') AND e.state = 'confirmed' AND e.valid_to IS NULL
            JOIN graph.person p ON (p.account, p.node_id) = (e.account, e.dst)
            JOIN graph.person_login l ON (l.account, l.handle) = (p.account, p.handle) AND l.retired_at IS NULL
            WHERE (g.account, g.ticket_seq) = (public.instance_account(), t.seq) AND 'user:' || l.user_id = me.actor))
    ON CONFLICT (recipient, change_id) DO NOTHING
$$;
REVOKE ALL ON FUNCTION public.remind_due(integer) FROM PUBLIC, hub_web;
GRANT EXECUTE ON FUNCTION public.remind_due(integer) TO hub;
