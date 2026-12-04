-- Write provenance (src/tx.rs): every journal row and every estimate and WSJF version keeps the actor meta of its
-- transaction. hub sets `hub.actor_meta` next to `hub.actor` (src/tx.rs); the column default reads it, so the existing
-- log triggers fill the column without a change. Writers that set no meta (seeds, services) leave it null.
-- The first migration after the baseline (docs/migrations.md): catalog.txt stays the catalog of version 1000, which
-- `hub migrate --adopt` compares before this file runs.
-- ADD and SET DEFAULT are two statements: rows that exist keep null instead of the value of this session.

ALTER TABLE public.ticket_change ADD COLUMN meta jsonb;
ALTER TABLE public.ticket_change ALTER COLUMN meta SET DEFAULT nullif(current_setting('hub.actor_meta', true), '')::jsonb;
ALTER TABLE public.ticket_change ADD CONSTRAINT ticket_change_meta_check
    CHECK (meta IS NULL OR (jsonb_typeof(meta) = 'object' AND octet_length(meta::text) <= 4096));

ALTER TABLE plan.ticket_estimate ADD COLUMN meta jsonb;
ALTER TABLE plan.ticket_estimate ALTER COLUMN meta SET DEFAULT nullif(current_setting('hub.actor_meta', true), '')::jsonb;
ALTER TABLE plan.ticket_estimate ADD CONSTRAINT ticket_estimate_meta_check
    CHECK (meta IS NULL OR (jsonb_typeof(meta) = 'object' AND octet_length(meta::text) <= 4096));

ALTER TABLE plan.ticket_wsjf ADD COLUMN meta jsonb;
ALTER TABLE plan.ticket_wsjf ALTER COLUMN meta SET DEFAULT nullif(current_setting('hub.actor_meta', true), '')::jsonb;
ALTER TABLE plan.ticket_wsjf ADD CONSTRAINT ticket_wsjf_meta_check
    CHECK (meta IS NULL OR (jsonb_typeof(meta) = 'object' AND octet_length(meta::text) <= 4096));
