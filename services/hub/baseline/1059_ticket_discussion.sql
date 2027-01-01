-- The previous text of a ticket, the discussion of a ticket, and the inbox of a person. All three hang on the journal
-- public.ticket_change, which every writer of tickets and links fills, so no writer changes.

-- The order of every writer: tickets, then the journal. The previous release still writes while this runs.
LOCK TABLE public.tickets IN ACCESS EXCLUSIVE MODE;

-- Full-text search folds letter case by the locale of the database, and locale C folds ASCII only: a capitalized Russian
-- word was not found. Both sides fold it themselves now, and the stored words are computed again.
CREATE OR REPLACE FUNCTION public.search_words(title text, body text) RETURNS tsvector
    LANGUAGE sql IMMUTABLE PARALLEL SAFE
    RETURN setweight(to_tsvector('pg_catalog.russian'::regconfig, left(lower(title COLLATE pg_unicode_fast), 1048575 / 10)), 'A')
        || setweight(to_tsvector('pg_catalog.russian'::regconfig,
            left(lower(body COLLATE pg_unicode_fast), greatest(1048575 / 10 - length(title), 0))), 'D');
CREATE FUNCTION public.search_query(text text) RETURNS tsquery
    LANGUAGE sql IMMUTABLE PARALLEL SAFE
    RETURN websearch_to_tsquery('pg_catalog.russian'::regconfig, lower(text COLLATE pg_unicode_fast));
ALTER TABLE public.tickets ALTER COLUMN words SET EXPRESSION AS (public.search_words(summary, body));
ALTER TABLE public.documents ALTER COLUMN words SET EXPRESSION AS (public.search_words(title, body));

-- Previous text. old and new keep the size and md5; the text after a change is the next body_before or the current body.
-- NULL: changed before this migration. Rows are kept for good, like the journal.
ALTER TABLE public.ticket_change ADD COLUMN body_before text;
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
        ('transcript_ref', to_jsonb(OLD.transcript_ref), to_jsonb(NEW.transcript_ref)),
        ('body', jsonb_build_object('bytes', octet_length(OLD.body), 'md5', md5(OLD.body)),
                 jsonb_build_object('bytes', octet_length(NEW.body), 'md5', md5(NEW.body)))
    ) AS c(field, old, new)
    WHERE c.old IS DISTINCT FROM c.new;
    RETURN NULL;
END;
$$;

CREATE VIEW datalog.hub_text_before WITH (security_invoker = true) AS
SELECT DISTINCT o.ref AS c0, to_jsonb(c.field) AS c1, to_jsonb(c.at) AS c2, to_jsonb(coalesce(c.meta->>'owner', c.actor)) AS c3,
       CASE c.field WHEN 'body' THEN to_jsonb(c.body_before) ELSE c.old END AS c4, o.writer_circle, o.private_owner
FROM public.ticket_change c JOIN graph.ticket g ON (g.account, g.ticket_seq) = (c.account, c.ticket_seq)
JOIN datalog.object o ON o.id = g.node_id
WHERE c.field = 'summary' OR (c.field = 'body' AND c.body_before <> '');

-- Discussion. A comment has no circle of its own: whoever sees the ticket reads it, whoever writes the ticket writes it.
CREATE TABLE public.ticket_comment (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    ticket_seq bigint NOT NULL REFERENCES public.tickets(seq),
    text text NOT NULL CHECK (btrim(text) <> ''),
    actor text NOT NULL DEFAULT (public.hub_actor())[1],
    actor_kind text NOT NULL DEFAULT (public.hub_actor())[2],
    meta jsonb DEFAULT nullif(current_setting('hub.actor_meta', true), '')::jsonb,
    at timestamptz NOT NULL DEFAULT now(),
    words tsvector GENERATED ALWAYS AS (public.search_words('', text)) STORED
);
CREATE INDEX ticket_comment_ticket ON public.ticket_comment (ticket_seq, id);

-- A person and the person's agent share the actor: the person may withdraw what the agent wrote, not the other way.
CREATE FUNCTION public.own_comment(p_actor text, p_kind text) RETURNS boolean
    LANGUAGE sql STABLE SET search_path TO 'pg_catalog', 'pg_temp' AS $$
    SELECT p_actor = current_setting('hub.actor', true)
       AND (current_setting('hub.actor_kind', true) = 'human' OR (p_kind, current_setting('hub.actor_kind', true)) = ('agent', 'agent'))
$$;
REVOKE ALL ON FUNCTION public.own_comment(text, text) FROM PUBLIC, hub_web;
GRANT EXECUTE ON FUNCTION public.own_comment(text, text) TO hub;

ALTER TABLE public.ticket_comment ENABLE ROW LEVEL SECURITY;
CREATE POLICY ticket_comment_read ON public.ticket_comment FOR SELECT TO hub USING (
    EXISTS (SELECT FROM graph.ticket g WHERE g.account = (SELECT public.instance_account()) AND g.ticket_seq = ticket_comment.ticket_seq));
CREATE POLICY ticket_comment_write ON public.ticket_comment FOR INSERT TO hub WITH CHECK (graph.ticket_writable(ticket_seq));
CREATE POLICY ticket_comment_withdraw ON public.ticket_comment FOR DELETE TO hub
USING (public.own_comment(actor, actor_kind) AND graph.ticket_writable(ticket_seq));
-- The default privileges of the schema give everything. The author and the time come only from the column defaults.
REVOKE ALL ON public.ticket_comment FROM hub, hub_web;
GRANT SELECT, DELETE, INSERT (ticket_seq, text) ON public.ticket_comment TO hub;

-- The journal keeps that there was a comment, not its text: a withdrawn text is gone.
CREATE FUNCTION public.ticket_comment_log() RETURNS trigger
    LANGUAGE plpgsql SET search_path TO 'pg_catalog', 'pg_temp' AS $$
DECLARE
    v_who text[] := public.hub_actor();
BEGIN
    INSERT INTO public.ticket_change(ticket_seq, field, old, new, actor, actor_kind)
    VALUES (CASE TG_OP WHEN 'DELETE' THEN OLD.ticket_seq ELSE NEW.ticket_seq END, 'comment', CASE TG_OP WHEN 'DELETE' THEN to_jsonb(OLD.id) END,
            CASE TG_OP WHEN 'INSERT' THEN to_jsonb(NEW.id) END, v_who[1], v_who[2]);
    RETURN NULL;
END;
$$;
CREATE TRIGGER ticket_comment_log AFTER INSERT OR DELETE ON public.ticket_comment
    FOR EACH ROW EXECUTE FUNCTION public.ticket_comment_log();
-- Wakes the subscriptions. The ticket itself stays unchanged, so an open edit of it is not refused.
CREATE TRIGGER record_comment_event AFTER INSERT ON public.ticket_change
    FOR EACH ROW WHEN (NEW.field = 'comment') EXECUTE FUNCTION plan.record_ticket_event();

CREATE VIEW datalog.hub_comment WITH (security_invoker = true) AS
SELECT DISTINCT o.ref AS c0, to_jsonb(c.text) AS c1, o.writer_circle, o.private_owner
FROM public.ticket_comment c JOIN graph.ticket g ON g.account = (SELECT public.instance_account()) AND g.ticket_seq = c.ticket_seq
JOIN datalog.object o ON o.id = g.node_id;
CREATE VIEW datalog.hub_discussion WITH (security_invoker = true) AS
SELECT DISTINCT o.ref AS c0, to_jsonb(c.at) AS c1, to_jsonb(coalesce(c.meta->>'owner', c.actor)) AS c2, to_jsonb(c.actor_kind) AS c3,
       to_jsonb(c.text) AS c4, o.writer_circle, o.private_owner
FROM public.ticket_comment c JOIN graph.ticket g ON g.account = (SELECT public.instance_account()) AND g.ticket_seq = c.ticket_seq
JOIN datalog.object o ON o.id = g.node_id;
GRANT SELECT ON datalog.hub_text_before, datalog.hub_comment, datalog.hub_discussion TO hub;

-- Inbox. A row names a journal row and a person, never a text: what the person may not see stays out at reading time.
CREATE TABLE public.notification (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    recipient text NOT NULL,
    reason text NOT NULL CHECK (reason IN ('assigned', 'mentioned', 'comment', 'status')),
    change_id bigint NOT NULL REFERENCES public.ticket_change(id),
    read_at timestamptz,
    UNIQUE (recipient, change_id)
);
CREATE INDEX notification_unread ON public.notification (recipient) WHERE read_at IS NULL;
ALTER TABLE public.notification ENABLE ROW LEVEL SECURITY;
CREATE POLICY notification_own ON public.notification FOR SELECT TO hub USING (recipient = current_setting('hub.actor', true));
-- An agent acts under the same name and must not clear the inbox of its person.
CREATE POLICY notification_mark ON public.notification FOR UPDATE TO hub
USING (recipient = current_setting('hub.actor', true) AND current_setting('hub.actor_kind', true) = 'human');
REVOKE ALL ON public.notification FROM hub, hub_web;
GRANT SELECT, UPDATE (read_at) ON public.notification TO hub;

-- Who hears of a change: a new assignee, people named as @handle or @alias, and for a comment or a new status the
-- assignee, the creator and (for a comment) those who commented before. Never the author of the change. One reason per
-- person, the most personal one. An edit repeats no mention that the person already got from the text of this ticket.
-- SECURITY DEFINER: the writer does not see the logins of others.
CREATE FUNCTION public.notify_people() RETURNS trigger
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
    WHERE r.recipient <> NEW.actor
    ORDER BY r.recipient, r.rank;
    RETURN NULL;
END;
$$;
REVOKE ALL ON FUNCTION public.notify_people() FROM PUBLIC, hub, hub_web;
CREATE TRIGGER notify_people AFTER INSERT ON public.ticket_change FOR EACH ROW
    WHEN (NEW.actor_kind <> 'seed') EXECUTE FUNCTION public.notify_people();
