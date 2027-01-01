import assert from 'node:assert/strict';
import { test } from 'node:test';
import { isMonth, monthDays } from './month.ts';

test('a month has whole weeks from Monday', () => {
  const january = monthDays('2027-01');
  assert.deepEqual([january.first, january.last, january.before, january.after], ['2027-01-01', '2027-01-31', '2026-12', '2027-02']);
  assert.equal(january.weeks.length, 5);
  assert.equal(monthDays('2027-04').weeks[0][0], '2027-03-29');
  assert.equal(january.weeks[4][6], '2027-01-31');
  assert.equal(monthDays('2027-02').weeks.length, 4);
  assert.equal(monthDays('2028-02').last, '2028-02-29');
  assert.deepEqual(['2027-13', '2027-1', '0000-01', 'x'].map(isMonth), [false, false, false, false]);
});
