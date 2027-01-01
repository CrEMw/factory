import assert from 'node:assert/strict';
import { test } from 'node:test';
import { parseTags } from './tags.ts';

test('tags are split by commas, trimmed and unique', () => {
  assert.deepEqual(parseTags(' bug, big  tag ,,bug, '), ['bug', 'big  tag']);
  assert.deepEqual(parseTags(''), []);
});
