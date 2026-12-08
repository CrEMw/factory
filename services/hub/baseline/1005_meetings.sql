-- Imported meetings keep transcript evidence and reader grants outside the human edge workflow.
INSERT INTO graph.node_kind (account, kind)
SELECT account, 'meeting_series' FROM graph.node_kind WHERE kind = 'meeting'
ON CONFLICT DO NOTHING;

CREATE TABLE graph.meeting_series (
    account text NOT NULL DEFAULT public.instance_account(),
    series text NOT NULL,
    node_id bigint NOT NULL UNIQUE,
    kind text NOT NULL DEFAULT 'meeting_series' CHECK (kind = 'meeting_series'),
    title text NOT NULL,
    readers text[] NOT NULL,
    properties jsonb NOT NULL,
    embedding real[],
    PRIMARY KEY (account, series),
    FOREIGN KEY (account, node_id, kind) REFERENCES graph.node (account, id, kind)
);

CREATE TABLE graph.meeting_occurrence (
    account text NOT NULL DEFAULT public.instance_account(),
    series text NOT NULL,
    occurrence text NOT NULL,
    node_id bigint NOT NULL UNIQUE,
    kind text NOT NULL DEFAULT 'meeting' CHECK (kind = 'meeting'),
    title text NOT NULL,
    starts_at timestamptz NOT NULL,
    ends_at timestamptz CHECK (ends_at >= starts_at),
    source_url text,
    properties jsonb NOT NULL,
    embedding real[],
    PRIMARY KEY (account, series, occurrence),
    FOREIGN KEY (account, series) REFERENCES graph.meeting_series ON DELETE CASCADE,
    FOREIGN KEY (account, node_id, kind) REFERENCES graph.node (account, id, kind)
);

CREATE INDEX meeting_occurrence_recent ON graph.meeting_occurrence (account, starts_at DESC, series, occurrence);

CREATE TABLE graph.meeting_capture (
    account text NOT NULL DEFAULT public.instance_account(),
    series text NOT NULL,
    occurrence text NOT NULL,
    external_id text NOT NULL,
    source text NOT NULL,
    segments jsonb NOT NULL,
    properties jsonb NOT NULL DEFAULT '[]'::jsonb,
    embedding real[],
    PRIMARY KEY (account, series, occurrence, external_id),
    FOREIGN KEY (account, series, occurrence) REFERENCES graph.meeting_occurrence ON DELETE CASCADE
);

CREATE TABLE graph.meeting_ticket (
    account text NOT NULL DEFAULT public.instance_account(),
    series text NOT NULL,
    occurrence text NOT NULL,
    ticket_seq bigint NOT NULL REFERENCES public.tickets ON DELETE CASCADE,
    relation text NOT NULL CHECK (relation IN ('discussed_in', 'raised_in', 'decided_in', 'mentioned_in')),
    capture_id text NOT NULL,
    segment_index integer NOT NULL CHECK (segment_index >= 0),
    PRIMARY KEY (account, series, occurrence, ticket_seq, relation, capture_id, segment_index),
    FOREIGN KEY (account, series, occurrence, capture_id) REFERENCES graph.meeting_capture ON DELETE CASCADE
);

CREATE INDEX meeting_ticket_lookup ON graph.meeting_ticket (account, ticket_seq, series, occurrence);

CREATE TABLE graph.meeting_ticket_annotation (
    account text NOT NULL DEFAULT public.instance_account(),
    series text NOT NULL,
    occurrence text NOT NULL,
    ticket_seq bigint NOT NULL REFERENCES public.tickets ON DELETE CASCADE,
    properties jsonb NOT NULL,
    embedding real[],
    PRIMARY KEY (account, series, occurrence, ticket_seq),
    FOREIGN KEY (account, series, occurrence) REFERENCES graph.meeting_occurrence ON DELETE CASCADE
);

GRANT SELECT, INSERT, UPDATE, DELETE ON graph.meeting_series, graph.meeting_occurrence,
    graph.meeting_capture, graph.meeting_ticket, graph.meeting_ticket_annotation TO hub;
