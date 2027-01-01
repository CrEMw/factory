-- Commits of the registered repositories and the tickets they name. They come with the document snapshot, under the same
-- caller, and reach only tickets of the home circle.
CREATE TABLE public.commit_ticket (
    repo text NOT NULL REFERENCES public.document_repository(repo),
    sha text NOT NULL CHECK (sha ~ '^[a-f0-9]{40}$'),
    ticket_seq bigint NOT NULL REFERENCES public.tickets(seq),
    title text NOT NULL,
    closes boolean NOT NULL,
    at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (repo, sha, ticket_seq)
);
CREATE INDEX commit_ticket_ticket ON public.commit_ticket (ticket_seq);
ALTER TABLE public.commit_ticket ENABLE ROW LEVEL SECURITY;
CREATE POLICY read ON public.commit_ticket FOR SELECT TO hub USING (
    EXISTS (SELECT FROM graph.ticket g WHERE g.account = (SELECT public.instance_account()) AND g.ticket_seq = commit_ticket.ticket_seq));
REVOKE ALL ON public.commit_ticket FROM hub, hub_web;
GRANT SELECT ON public.commit_ticket TO hub;

-- A commit names a ticket in its title, `fix(api): 1a2: ...`, or closes it with a line `Closes: 1a2, 1a3` of its own
-- outside of code blocks. A line with other words than codes closes nothing.
-- Every commit counts once, so a ticket that people open again stays open when the same commits come again.
CREATE FUNCTION public.sync_commits(p_repo text, p_ancestors jsonb, p_commits jsonb) RETURNS integer
    LANGUAGE plpgsql SET search_path TO 'pg_catalog', 'pg_temp' AS $$
DECLARE
    v_closed integer := 0;
    v_row public.commit_ticket;
BEGIN
    IF jsonb_typeof(p_commits) <> 'array' OR jsonb_array_length(p_commits) > 1000 OR EXISTS (
        SELECT FROM jsonb_array_elements(p_commits) c
        WHERE jsonb_typeof(c->'message') IS DISTINCT FROM 'string' OR jsonb_typeof(c->'sha') IS DISTINCT FROM 'string'
           OR NOT p_ancestors ? (c->>'sha')) THEN
        RAISE EXCEPTION 'invalid commits' USING ERRCODE = 'DSINV';
    END IF;
    FOR v_row IN
        INSERT INTO public.commit_ticket (repo, sha, ticket_seq, title, closes)
        SELECT p_repo, c->>'sha', t.seq, left(split_part(c->>'message', E'\n', 1), 300), bool_or(n.closes)
        FROM jsonb_array_elements(p_commits) c
        CROSS JOIN LATERAL (
            SELECT m[1] AS codes, true AS closes FROM regexp_matches(public.doc_strip_code(c->>'message'),
                '^closes:[ \t]*([0-9a-z]{1,4}(?:[ \t]*,[ \t]*[0-9a-z]{1,4})*)[ \t]*$', 'gin') m
            UNION ALL
            SELECT substring(split_part(c->>'message', E'\n', 1) FROM '^[a-z]+(?:\([^)]*\))?!?: ([0-9a-z]{1,4}(?:, ?[0-9a-z]{1,4})*): '), false
        ) n
        CROSS JOIN LATERAL regexp_split_to_table(lower(n.codes), '[ \t]*,[ \t]*') AS named(code)
        JOIN public.tickets t ON t.code = named.code
        WHERE public.doc_ticket_linkable(t.seq)
        GROUP BY 2, 3, 4
        ON CONFLICT DO NOTHING RETURNING *
    LOOP
        CONTINUE WHEN NOT v_row.closes;
        UPDATE public.tickets SET status = 'done', updated_at = now()
        WHERE seq = v_row.ticket_seq AND status NOT IN ('done', 'cancelled');
        CONTINUE WHEN NOT FOUND;
        INSERT INTO public.ticket_comment (ticket_seq, text)
        VALUES (v_row.ticket_seq, v_row.title || E'\n\n' || v_row.repo || '@' || left(v_row.sha, 12));
        v_closed := v_closed + 1;
    END LOOP;
    RETURN v_closed;
END;
$$;
REVOKE ALL ON FUNCTION public.sync_commits(text, jsonb, jsonb) FROM PUBLIC, hub, hub_web;

CREATE OR REPLACE FUNCTION public.sync_caller_documents(snapshot jsonb) RETURNS jsonb
    LANGUAGE plpgsql SECURITY DEFINER SET search_path TO 'pg_catalog', 'pg_temp' AS $$
DECLARE
    v_repo text := CASE WHEN jsonb_typeof(snapshot->'repo') = 'string' THEN snapshot->>'repo' END;
    v_caller text;
    v_tx xid8;
    v_result jsonb;
BEGIN
    SELECT r.caller INTO v_caller FROM public.document_repository r WHERE r.repo = v_repo;
    IF v_caller IS NULL THEN
        RAISE EXCEPTION 'unsupported document repository: %', v_repo USING ERRCODE = 'DSREP';
    END IF;
    IF v_caller NOT LIKE 'docs-%'
        OR current_setting('hub.actor', true) IS DISTINCT FROM v_caller
        OR current_setting('hub.actor_kind', true) IS DISTINCT FROM 'service:' || v_caller THEN
        RAISE EXCEPTION 'caller does not own %', v_repo USING ERRCODE = 'DSCAL';
    END IF;
    v_tx := pg_current_xact_id();
    INSERT INTO public.document_sync_grant (tx, actor, repo) VALUES (v_tx, v_caller, v_repo);
    v_result := public.sync_repository_documents(snapshot);
    IF snapshot ? 'commits' THEN
        v_result := v_result || jsonb_build_object('closed', public.sync_commits(v_repo, snapshot->'ancestors', snapshot->'commits'));
    END IF;
    DELETE FROM public.document_sync_grant WHERE tx = v_tx;
    RETURN v_result;
END
$$;

CREATE VIEW datalog.hub_commit WITH (security_invoker = true) AS
SELECT o.c0, to_jsonb(c.at) AS c1, to_jsonb(c.repo) AS c2, to_jsonb(c.sha) AS c3, to_jsonb(c.title) AS c4, o.writer_circle, o.private_owner
FROM public.commit_ticket c JOIN datalog.ticket_object o ON o.seq = c.ticket_seq;
GRANT SELECT ON datalog.hub_commit TO hub;
