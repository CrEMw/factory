-- Run against an empty, migrated test database as the installation owner.
BEGIN;

SELECT public.seed_instance('scope-test', 'UTC', 20, NULL, '{}');
SELECT set_config('hub.actor', 'fixture', true), set_config('hub.actor_kind', 'seed', true);
INSERT INTO graph.node_kind (kind) VALUES ('scope_record');
INSERT INTO graph.node_write_policy (kind) VALUES ('scope_record');
INSERT INTO graph.rel_shape (rel, src_kind, dst_kind) VALUES ('scope_relation', 'scope_record', 'scope_record');
INSERT INTO graph.node (kind, key) VALUES ('scope_record', 'unknown-a'), ('scope_record', 'unknown-b');
INSERT INTO public.tickets (code, project, summary) VALUES ('legacy-test', 'scope-test', 'Unclassified ticket');

SET LOCAL ROLE hub;
SELECT set_config('hub.actor', 'user:alice', true), set_config('hub.actor_kind', 'human', true);
DO $$ BEGIN
    IF EXISTS (SELECT FROM graph.node) OR EXISTS (SELECT FROM public.tickets) THEN
        RAISE EXCEPTION 'missing home exposed graph data';
    END IF;
    IF graph.scope_ready() OR NOT graph.scoped() OR cardinality(graph.visible_circles()) <> 0 THEN
        RAISE EXCEPTION 'missing home did not fail closed';
    END IF;
    BEGIN
        INSERT INTO graph.node (kind, key) VALUES ('scope_record', 'missing-home-write');
        RAISE EXCEPTION 'missing home allowed a graph write';
    EXCEPTION WHEN insufficient_privilege OR SQLSTATE 'GRDEN' OR SQLSTATE 'GRCIR' THEN
        NULL;
    END;
    BEGIN
        PERFORM graph.publish_events();
        RAISE EXCEPTION 'missing home allowed event publication';
    EXCEPTION WHEN SQLSTATE 'GRDEN' THEN
        NULL;
    END;
END $$;

RESET ROLE;
INSERT INTO graph.circle (id, home) VALUES ('main', true), ('alpha', false), ('beta', false);
INSERT INTO graph.circle_parent (child, parent) VALUES ('alpha', 'main');
INSERT INTO graph.circle_member (circle, principal, can_write, agent_read) VALUES
    ('alpha', 'user:alice', true, true), ('beta', 'user:bob', true, true);

SET LOCAL ROLE hub;
DO $$ BEGIN
    IF graph.scope_ready() OR cardinality(graph.visible_circles()) <> 0 THEN
        RAISE EXCEPTION 'disconnected topology did not fail closed';
    END IF;
END $$;

RESET ROLE;
INSERT INTO graph.circle_parent (child, parent) VALUES ('beta', 'main');
CREATE TEMP TABLE unclassified_id AS SELECT id, scope_id FROM graph.node WHERE key = 'unknown-a';
UPDATE graph.node SET circle_labels = ARRAY['alpha'], writer_circle = 'alpha' WHERE key = 'unknown-a';
DO $$ BEGIN
    IF NOT EXISTS (SELECT FROM graph.node n JOIN unclassified_id i USING (id, scope_id)) THEN
        RAISE EXCEPTION 'reviewed classification changed identity';
    END IF;
END $$;

SET LOCAL ROLE hub;
INSERT INTO graph.node (kind, key, circle_labels, writer_circle)
    VALUES ('scope_record', 'alpha-new', ARRAY['alpha'], 'alpha');
INSERT INTO graph.edge (src, src_kind, rel, dst, dst_kind)
SELECT a.id, a.kind, 'scope_relation', b.id, b.kind FROM graph.node a, graph.node b
    WHERE a.key = 'unknown-a' AND b.key = 'alpha-new';
DO $$ BEGIN
    IF NOT graph.scope_ready() OR (SELECT count(*) FROM graph.node) <> 2
        OR (SELECT count(*) FROM graph.edge_v) <> 1 OR EXISTS (SELECT FROM public.tickets)
        OR graph.publish_events() = 0 THEN
        RAISE EXCEPTION 'classified data was not isolated from unknown records';
    END IF;
END $$;

SELECT set_config('hub.actor', 'user:bob', true);
DO $$ BEGIN
    IF EXISTS (SELECT FROM graph.node) OR EXISTS (SELECT FROM graph.edge_v) OR EXISTS (SELECT FROM graph.event)
        OR graph.publish_events() <> 0 THEN
        RAISE EXCEPTION 'another circle exposed nodes, edges or their change events';
    END IF;
    BEGIN
        INSERT INTO graph.node (kind, key, circle_labels, writer_circle)
            VALUES ('scope_record', 'wrong-circle-write', ARRAY['alpha'], 'alpha');
        RAISE EXCEPTION 'another circle allowed a graph write';
    EXCEPTION WHEN insufficient_privilege OR SQLSTATE 'GRDEN' OR SQLSTATE 'GRCIR' THEN
        NULL;
    END;
END $$;

RESET ROLE;
SELECT set_config('hub.actor', 'fixture', true), set_config('hub.actor_kind', 'seed', true);
INSERT INTO graph.rel_shape (rel, src_kind, dst_kind) VALUES ('scope_reviewed', 'scope_record', 'scope_record');
INSERT INTO graph.edge (src, src_kind, rel, dst, dst_kind, circle_labels, writer_circle)
    SELECT a.id, a.kind, 'scope_reviewed', b.id, b.kind, ARRAY['main', 'beta', 'alpha'], 'alpha'
    FROM graph.node a, graph.node b WHERE a.key = 'unknown-a' AND b.key = 'alpha-new';

SET LOCAL ROLE hub;
SELECT set_config('hub.actor', 'user:alice', true), set_config('hub.actor_kind', 'human', true);
DO $$ BEGIN
    IF EXISTS (SELECT FROM graph.edge WHERE rel = 'scope_reviewed') THEN
        RAISE EXCEPTION 'a tighter edge was visible through its endpoints';
    END IF;
END $$;

-- A broad-audience write and retry must behave identically whether the tighter edge exists or not.
INSERT INTO graph.edge (src, src_kind, rel, dst, dst_kind)
    SELECT a.id, a.kind, 'scope_reviewed', b.id, b.kind FROM graph.node a, graph.node b
    WHERE a.key = 'unknown-a' AND b.key = 'alpha-new';
INSERT INTO graph.edge (src, src_kind, rel, dst, dst_kind)
    SELECT a.id, a.kind, 'scope_reviewed', b.id, b.kind FROM graph.node a, graph.node b
    WHERE a.key = 'unknown-a' AND b.key = 'alpha-new'
    ON CONFLICT (account, src, rel, dst, (graph.canonical_edge_labels(circle_labels)))
    WHERE valid_to IS NULL DO NOTHING;
DO $$ BEGIN
    IF (SELECT count(*) FROM graph.edge WHERE rel = 'scope_reviewed') <> 1 THEN
        RAISE EXCEPTION 'a same-audience retry did not reuse the existing edge';
    END IF;
END $$;

RESET ROLE;
INSERT INTO graph.edge (src, src_kind, rel, dst, dst_kind, circle_labels, writer_circle)
    SELECT a.id, a.kind, 'scope_reviewed', b.id, b.kind, ARRAY['alpha', 'beta', 'alpha', 'main'], 'alpha'
    FROM graph.node a, graph.node b WHERE a.key = 'unknown-a' AND b.key = 'alpha-new'
    ON CONFLICT (account, src, rel, dst, (graph.canonical_edge_labels(circle_labels)))
    WHERE valid_to IS NULL DO NOTHING;
DO $$ BEGIN
    IF (SELECT count(*) FROM graph.edge WHERE rel = 'scope_reviewed') <> 2 THEN
        RAISE EXCEPTION 'a broader edge did not preserve the existing tighter edge';
    END IF;
END $$;

SELECT set_config('hub.actor', 'fixture', true), set_config('hub.actor_kind', 'seed', true);
SELECT set_config('fixture.ticket_seq', (SELECT seq::text FROM public.tickets WHERE code = 'legacy-test'), true);
UPDATE graph.node SET circle_labels = ARRAY['alpha'], writer_circle = 'alpha'
    WHERE id = (SELECT t.node_id FROM graph.ticket t JOIN public.tickets d ON d.seq = t.ticket_seq WHERE d.code = 'legacy-test');
INSERT INTO plan.ticket_estimate (ticket_seq, effort_sp) SELECT seq, 3 FROM public.tickets WHERE code = 'legacy-test';
INSERT INTO plan.ticket_wsjf (ticket_seq, business_value, time_criticality, risk_opportunity)
    SELECT seq, 5, 3, 2 FROM public.tickets WHERE code = 'legacy-test';
INSERT INTO graph.circle_member (circle, principal, agent_read) VALUES ('alpha', 'user:carol', true);
INSERT INTO graph.node (kind, key, circle_labels, writer_circle) VALUES
    ('meeting_series', 'planning', ARRAY['alpha'], 'alpha'),
    ('meeting', 'import/planning/first', ARRAY['alpha'], 'alpha');
INSERT INTO graph.meeting_series (series, node_id, title, readers, properties)
    SELECT 'planning', id, 'Planning', ARRAY['alice', 'carol'], '[]' FROM graph.node WHERE key = 'planning';
INSERT INTO graph.meeting_occurrence (series, occurrence, node_id, title, starts_at, properties)
    SELECT 'planning', 'first', id, 'Meeting', now(), '[]' FROM graph.node WHERE key = 'import/planning/first';
INSERT INTO graph.meeting_capture (series, occurrence, external_id, source, segments, private_owner, embedding) VALUES
    ('planning', 'first', 'shared', 'teams', '[]', NULL, ARRAY[1.0, 0.0]::real[]),
    ('planning', 'first', 'personal:private', 'personal', '[]', 'user:alice', ARRAY[0.0, 1.0]::real[]);
UPDATE graph.node n SET circle_labels = ARRAY['alpha'], writer_circle = 'alpha'
    FROM graph.meeting_capture c WHERE c.node_id = n.id;
INSERT INTO graph.rel_shape (rel, src_kind, dst_kind) VALUES ('scope_capture', 'ticket', 'transcript');
INSERT INTO graph.edge (src, src_kind, rel, dst, dst_kind)
    SELECT t.node_id, 'ticket', 'scope_capture', c.node_id, 'transcript'
    FROM graph.ticket t CROSS JOIN graph.meeting_capture c WHERE c.private_owner IS NOT NULL;

SET LOCAL ROLE hub;
SELECT set_config('hub.actor', 'user:alice', true), set_config('hub.actor_kind', 'human', true);
INSERT INTO public.ticket_change (ticket_seq, field, new, actor, actor_kind)
    VALUES (current_setting('fixture.ticket_seq')::bigint, 'summary', '"Scoped title"', 'user:alice', 'human');
DO $$ BEGIN
    IF EXISTS (SELECT FROM sync.dirty) THEN
        RAISE EXCEPTION 'runtime read raw tracker outbox data';
    END IF;
    BEGIN
        PERFORM sync.touch(public.instance_account(), current_setting('fixture.ticket_seq')::bigint, 'summary');
        RAISE EXCEPTION 'runtime wrote the tracker outbox directly';
    EXCEPTION WHEN insufficient_privilege THEN
        NULL;
    END;
END $$;

RESET ROLE;
DO $$ BEGIN
    IF NOT EXISTS (SELECT FROM sync.dirty WHERE ticket_seq = current_setting('fixture.ticket_seq')::bigint
        AND fields = ARRAY['summary']) THEN
        RAISE EXCEPTION 'authorized journaling did not enqueue the tracker outbox';
    END IF;
END $$;

SET LOCAL ROLE hub;
SELECT set_config('hub.actor', 'user:alice', true), set_config('hub.actor_kind', 'agent', true);
DO $$ BEGIN
    IF (SELECT count(*) FROM public.tickets) <> 1 OR (SELECT count(*) FROM plan.ticket_wsjf) <> 1
        OR (SELECT count(*) FROM plan.ticket_estimate) <> 1 OR (SELECT count(*) FROM graph.meeting_capture) <> 2
        OR (SELECT count(*) FROM graph.edge_v WHERE rel = 'scope_capture') <> 1
        OR plan.ticket_readiness('scope-test', current_setting('fixture.ticket_seq')::bigint) IS NOT NULL
        OR NOT EXISTS (SELECT FROM graph.meeting_capture WHERE private_owner = 'user:alice' AND embedding = ARRAY[0.0, 1.0]::real[])
    THEN
        RAISE EXCEPTION 'a classified native ticket or an owner-private transcript was not visible';
    END IF;
END $$;

SELECT set_config('hub.actor', 'user:carol', true);
DO $$ BEGIN
    IF (SELECT count(*) FROM graph.meeting_capture) <> 1
        OR EXISTS (SELECT FROM graph.meeting_capture WHERE private_owner IS NOT NULL OR embedding = ARRAY[0.0, 1.0]::real[])
        OR EXISTS (SELECT FROM graph.edge WHERE rel = 'scope_capture')
    THEN
        RAISE EXCEPTION 'a reader in the same circle could see another owner''s capture, vector or edge';
    END IF;
END $$;

SELECT set_config('hub.actor', 'user:bob', true);
DO $$ BEGIN
    IF EXISTS (SELECT FROM public.tickets) OR EXISTS (SELECT FROM plan.ticket_wsjf)
        OR EXISTS (SELECT FROM graph.meeting_series) OR EXISTS (SELECT FROM graph.meeting_occurrence)
        OR EXISTS (SELECT FROM graph.meeting_capture)
        OR plan.ticket_readiness('scope-test', current_setting('fixture.ticket_seq')::bigint) IS NOT NULL
    THEN
        RAISE EXCEPTION 'underlying data bypassed circle isolation';
    END IF;
END $$;

RESET ROLE;
DELETE FROM graph.circle_member WHERE (circle, principal) = ('alpha', 'user:alice');
SET LOCAL ROLE hub;
SELECT set_config('hub.actor', 'user:alice', true);
DO $$ BEGIN
    IF cardinality(graph.visible_circles()) <> 0 OR EXISTS (SELECT FROM graph.node)
        OR EXISTS (SELECT FROM graph.edge_v) OR EXISTS (SELECT FROM graph.event) THEN
        RAISE EXCEPTION 'revoked membership retained graph access';
    END IF;
END $$;

ROLLBACK;
