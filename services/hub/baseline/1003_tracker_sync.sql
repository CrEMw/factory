-- Outbox of the tracker sync (src/tracker.rs, docs/configuration.md "Tracker sync"): one row per ticket that has a
-- write the outside tracker has not seen yet. Every journal row (public.ticket_change) marks its ticket: field edits,
-- `created` and edge writes alike, since edge_change_log journals an edge as `edge:<rel>` on both endpoints. `marked`
-- counts the marks, `done` the last mark the worker pushed, `fields` collects the journal fields since the last push.
-- Rows written by the seed or by the sync itself (`service:tracker`, `service:jira`) do not mark: the loop guard.
-- An install without a tracker gets rows here too (one per ticket); nothing reads them.
-- A baseline migration after 1002 (docs/migrations.md): catalog.txt stays the catalog of version 1000.

CREATE SCHEMA sync;

CREATE TABLE sync.dirty (
    account text DEFAULT public.instance_account() NOT NULL,
    ticket_seq bigint NOT NULL REFERENCES public.tickets(seq),
    marked bigint DEFAULT 1 NOT NULL,
    done bigint DEFAULT 0 NOT NULL,
    fields text[] DEFAULT '{}'::text[] NOT NULL,
    since timestamp with time zone DEFAULT now() NOT NULL,
    attempts integer DEFAULT 0 NOT NULL,
    next_try timestamp with time zone DEFAULT now() NOT NULL,
    last_error text,
    PRIMARY KEY (account, ticket_seq),
    CHECK (0 <= done AND done <= marked)
);

CREATE INDEX dirty_pending ON sync.dirty USING btree (next_try) WHERE (marked > done);

-- One mark: a new row, or one more mark on a pending row; a row that was clean starts a new round (since, attempts).
CREATE FUNCTION sync.touch(p_account text, p_seq bigint, p_field text) RETURNS void
    LANGUAGE sql
    SET search_path TO 'pg_catalog', 'pg_temp'
    AS $$
    INSERT INTO sync.dirty AS d (account, ticket_seq, fields) VALUES (p_account, p_seq, ARRAY[p_field])
    ON CONFLICT (account, ticket_seq) DO UPDATE
        SET marked = d.marked + 1,
            fields = CASE WHEN p_field = ANY (d.fields) THEN d.fields ELSE d.fields || p_field END,
            since = CASE WHEN d.marked = d.done THEN now() ELSE d.since END,
            attempts = CASE WHEN d.marked = d.done THEN 0 ELSE d.attempts END,
            next_try = CASE WHEN d.marked = d.done THEN now() ELSE d.next_try END,
            last_error = CASE WHEN d.marked = d.done THEN NULL ELSE d.last_error END
$$;

CREATE FUNCTION sync.journal_dirty() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path TO 'pg_catalog', 'pg_temp'
    AS $$
BEGIN
    PERFORM sync.touch(NEW.account, NEW.ticket_seq, NEW.field);
    RETURN NULL;
END;
$$;

CREATE TRIGGER sync_dirty AFTER INSERT ON public.ticket_change FOR EACH ROW
    WHEN (NEW.actor_kind <> ALL (ARRAY['seed'::text, 'service:tracker'::text, 'service:jira'::text]))
    EXECUTE FUNCTION sync.journal_dirty();

GRANT USAGE ON SCHEMA sync TO hub;
GRANT SELECT, INSERT, UPDATE ON TABLE sync.dirty TO hub;
REVOKE ALL ON FUNCTION sync.touch(p_account text, p_seq bigint, p_field text) FROM PUBLIC;
GRANT ALL ON FUNCTION sync.touch(p_account text, p_seq bigint, p_field text) TO hub;
REVOKE ALL ON FUNCTION sync.journal_dirty() FROM PUBLIC;
GRANT ALL ON FUNCTION sync.journal_dirty() TO hub;
