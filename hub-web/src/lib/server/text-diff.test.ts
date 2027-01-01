import { test } from 'node:test';
import assert from 'node:assert/strict';
import { textDiff } from '#lib/server/text-diff';

const show = (before: string, after: string) => textDiff(before, after).map((l) => `${{ same: ' ', del: '-', ins: '+', gap: '~' }[l.kind]}${l.text}`);

test('text diff: removed, added and nearby lines, far lines as one gap', () => {
  assert.deepEqual(show('1\n2\n3\n4\n5\n6\nold', '1\n2\n3\n4\n5\n6\nnew'), ['~', ' 4', ' 5', ' 6', '-old', '+new']);
  assert.deepEqual(show('a', 'a\nb'), [' a', '+b']);
  assert.deepEqual(show('same', 'same'), ['~']);
});

test('text diff: a very long pair stays complete without the slow comparison', () => {
  const long = (c: string) => Array.from({ length: 50_000 }, (_, i) => c + i).join('\n');
  const lines = textDiff(long('x'), long('y'));
  assert.equal(lines.length, 100_000);
  assert.deepEqual([lines[0].kind, lines[99_999].kind], ['del', 'ins']);
});
