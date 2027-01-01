import assert from 'node:assert/strict';
import { test } from 'node:test';
import { exportTickets } from '#lib/server/ticket-export';
import { ticketFilters, ticketQuery } from '#lib/server/ticket-filters';

const item = { code: '4r', project: 'demo', summary: '=HYPERLINK("x")\n| a', status: 'open', priority: null, tags: ['-1', 'b'], updated_at: '2027-01-01T00:00:00Z' };

test('a ticket file quotes cells and runs no formula', () => {
  const [head, row] = exportTickets([item], 'csv').split('\r\n');
  assert.ok(head.startsWith('\ufeff"code","project"'));
  assert.equal(row.slice(0, 60), `"4r","demo","'=HYPERLINK(""x"")\n| a","open","","'-1, b","","`.slice(0, 60));
  const lines = exportTickets([item], 'md').trimEnd().split('\n');
  assert.equal(lines.length, 3);
  assert.match(lines[2], /^\| 4r \| demo \| =HYPERLINK\("x"\) \\\| a \| open \|/);
});

test('filters of the URL become the query of the hub', () => {
  const f = ticketFilters(new URLSearchParams('q= late &waiting=any&ready=true&offset=-4&view=list'));
  assert.deepEqual([f.status, f.ready, f.offset], ['open,doing', true, 0]);
  assert.equal(String(ticketQuery(f, { status: 'open', limit: 5 })), 'q=late&waiting=any&status=open&limit=5');
});
