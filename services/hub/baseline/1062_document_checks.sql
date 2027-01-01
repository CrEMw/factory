-- People say that a document is still right. Its text stays in git, so only the check is stored here.
CREATE TABLE public.document_check (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    repo text NOT NULL,
    path text NOT NULL,
    actor text NOT NULL DEFAULT (public.hub_actor())[1],
    actor_kind text NOT NULL DEFAULT (public.hub_actor())[2],
    meta jsonb DEFAULT nullif(current_setting('hub.actor_meta', true), '')::jsonb,
    at timestamptz NOT NULL DEFAULT now(),
    FOREIGN KEY (repo, path) REFERENCES public.documents(repo, path)
);
CREATE INDEX document_check_document ON public.document_check (repo, path, at);
ALTER TABLE public.document_check ENABLE ROW LEVEL SECURITY;
-- Row security of documents decides who sees a document, and only who writes in its circle checks it.
CREATE POLICY read ON public.document_check FOR SELECT TO hub USING (
    EXISTS (SELECT FROM public.documents d WHERE (d.repo, d.path) = (document_check.repo, document_check.path)));
CREATE POLICY assert ON public.document_check FOR INSERT TO hub WITH CHECK (
    EXISTS (SELECT FROM graph.document d JOIN graph.node n ON (n.account, n.id) = (d.account, d.node_id)
            WHERE d.account = (SELECT public.instance_account()) AND (d.repo, d.path) = (document_check.repo, document_check.path)
              AND graph.writable(n.circle_labels, n.writer_circle)));
REVOKE ALL ON public.document_check FROM hub, hub_web;
GRANT SELECT, INSERT (repo, path) ON public.document_check TO hub;
