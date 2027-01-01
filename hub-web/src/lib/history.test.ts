import { test } from 'node:test';
import assert from 'node:assert/strict';
import { changeText, groupHistory } from '#lib/history';
import type { HistoryRow } from '#lib/server/hub';

const row = (at: string, actor: string, field: string, old: unknown = null, now: unknown = null): HistoryRow => ({
  at,
  field,
  old,
  new: now,
  actor,
  actor_kind: 'agent',
  meta: null
});

test('history: one write is one event; a change in words', () => {
  const rows = [row('t2', 'user:1', 'status', 'open', 'doing'), row('t2', 'user:1', 'body'), row('t2', 'user:2', 'tags'), row('t1', 'user:1', 'created')];
  assert.deepEqual(
    groupHistory(rows).map((e) => [e.at, e.actor, e.rows.length]),
    [
      ['t2', 'user:1', 2],
      ['t2', 'user:2', 1],
      ['t1', 'user:1', 1]
    ]
  );
  assert.equal(changeText(rows[0]), 'status: open → doing');
  assert.equal(changeText(rows[1]), 'text changed');
  assert.equal(changeText(row('t', 'a', 'comment', null, 7)), 'commented');
  assert.equal(changeText(row('t', 'a', 'comment', 7)), 'comment withdrawn');
  assert.equal(changeText(row('t', 'a', 'tags', [], ['x', 'y'])), 'tags: — → x, y');
  assert.equal(changeText(row('t', 'a', 'edge:blocks', null, { src: 'a', dst: 'b', state: 'proposed', close_reason: null })), 'link blocks: a → b, proposed');
  assert.equal(changeText(row('t', 'a', 'estimate', null, { effort_sp: 3 })), 'estimate: {"effort_sp":3}');
});
