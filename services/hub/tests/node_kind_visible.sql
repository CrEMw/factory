-- Run against an empty, migrated test database as the installation owner. The rel_shape_scope policy must show the
-- same relation shapes as before migration 1044: a shape is visible only with both of its node kinds.
BEGIN;

SELECT public.seed_instance('kind-test', 'UTC', 20, NULL, '{}');
SELECT set_config('hub.actor', 'fixture', true), set_config('hub.actor_kind', 'seed', true);
INSERT INTO graph.circle (id, home) VALUES ('main', true), ('alpha', false), ('beta', false);
INSERT INTO graph.circle_parent (child, parent) VALUES ('alpha', 'main'), ('beta', 'main');
INSERT INTO graph.circle_member (circle, principal, can_write, agent_read) VALUES
    ('alpha', 'user:alice', true, true), ('beta', 'user:bob', true, true);
INSERT INTO graph.node_kind (kind, circle_labels) VALUES ('kind_alpha', ARRAY['alpha']), ('kind_beta', ARRAY['beta']);
INSERT INTO graph.rel_shape (rel, src_kind, dst_kind, circle_labels) VALUES
    ('kind_link', 'kind_alpha', 'kind_alpha', ARRAY['alpha']),
    ('kind_link', 'kind_alpha', 'kind_beta', ARRAY['alpha']),
    ('kind_link', 'kind_beta', 'kind_alpha', ARRAY['alpha']),
    ('kind_link', 'kind_beta', 'kind_beta', ARRAY['beta']);

-- The policy before migration 1044, evaluated by the owner, who is not subject to row security.
CREATE TEMP TABLE kind_expected (actor text, rel text, src_kind text, dst_kind text);
GRANT SELECT ON kind_expected TO hub;
CREATE FUNCTION pg_temp.kind_expect(p_actor text) RETURNS void LANGUAGE plpgsql AS $$
BEGIN
    PERFORM set_config('hub.actor', p_actor, true), set_config('hub.actor_kind', 'human', true);
    INSERT INTO kind_expected SELECT p_actor, r.rel, r.src_kind, r.dst_kind FROM graph.rel_shape r
    WHERE r.account = public.instance_account() AND graph.visible(r.circle_labels)
      AND EXISTS (SELECT FROM graph.node_kind n WHERE (n.account, n.kind) = (r.account, r.src_kind)
          AND n.account = public.instance_account() AND graph.visible(n.circle_labels))
      AND EXISTS (SELECT FROM graph.node_kind n WHERE (n.account, n.kind) = (r.account, r.dst_kind)
          AND n.account = public.instance_account() AND graph.visible(n.circle_labels));
END $$;
SELECT pg_temp.kind_expect('user:alice');
SELECT pg_temp.kind_expect('user:bob');
SELECT pg_temp.kind_expect('user:nobody');

SET LOCAL ROLE hub;
DO $$
DECLARE
    a text;
    diff bigint;
BEGIN
    FOREACH a IN ARRAY ARRAY['user:alice', 'user:bob', 'user:nobody'] LOOP
        PERFORM set_config('hub.actor', a, true), set_config('hub.actor_kind', 'human', true);
        SELECT count(*) INTO diff FROM (
            (SELECT rel, src_kind, dst_kind FROM graph.rel_shape
             EXCEPT ALL SELECT rel, src_kind, dst_kind FROM kind_expected WHERE actor = a)
            UNION ALL
            (SELECT rel, src_kind, dst_kind FROM kind_expected WHERE actor = a
             EXCEPT ALL SELECT rel, src_kind, dst_kind FROM graph.rel_shape)) d;
        IF diff <> 0 THEN
            RAISE EXCEPTION '% sees % relation shapes that differ from the previous policy', a, diff;
        END IF;
    END LOOP;
    PERFORM set_config('hub.actor', 'user:alice', true);
    IF (SELECT array_agg(src_kind || '>' || dst_kind) FROM graph.rel_shape WHERE rel = 'kind_link')
        IS DISTINCT FROM ARRAY['kind_alpha>kind_alpha'] THEN
        RAISE EXCEPTION 'the member of alpha does not see exactly the alpha shape';
    END IF;
    PERFORM set_config('hub.actor', 'user:nobody', true);
    IF EXISTS (SELECT FROM graph.rel_shape) THEN
        RAISE EXCEPTION 'a non-member sees relation shapes';
    END IF;
END $$;

ROLLBACK;
