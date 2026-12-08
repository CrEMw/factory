import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import { test } from 'node:test';
import { publishMeetings } from './meeting-worker.mjs';

test('a late artifact or a ticket catalog change triggers precise reprocessing', async () => {
  const documents = new Map();
  let embeddings = 0;
  let ticketTitle = 'Issue';
  const fetchImpl = async (url, options) => {
    assert.equal(url.origin, 'http://hub-service:8000');
    assert.equal(options.redirect, 'error');
    assert.equal(options.headers['x-hub-caller'], 'hub-meetings');
    if (url.pathname === '/api/meetings/tickets') {
      assert.equal(url.searchParams.get('project'), 'app');
      return Response.json({ items: [{ legacy_id: 'EX-1', summary: ticketTitle }], total: 1 });
    }
    if (options.method === 'PUT') {
      if (url.pathname.endsWith('/reject')) return new Response(null, { status: 422 });
      documents.set(url.pathname, JSON.parse(options.body));
      return new Response(null, { status: 204 });
    }
    return documents.has(url.pathname) ? Response.json(documents.get(url.pathname)) : new Response(null, { status: 404 });
  };
  const payload = {
    series_title: 'Engineering planning', title: 'Engineering planning', starts_at: '2026-01-20T12:00:00Z',
    readers: ['alice'], captures: [{ source: 'calendar', external_id: 'one',
      segments: [{ start_ms: 0, end_ms: 3000, text: 'We discussed EX-1.' }] }],
  };
  const input = {
    meetings: [{ series: 'eng', occurrence: 'call', payload }], ticketProject: 'app', model: 'vectors', dimensions: 2,
    secret: 'example-internal-test-secret-more-than-32', fetchImpl,
    embed: async (texts) => { embeddings += 1; return texts.map(() => [1, 0]); },
  };
  const legacyRevision = createHash('sha256').update(JSON.stringify(['meeting-evidence-3', input.model,
    input.dimensions, input.ticketProject, payload.series_title, payload.title, payload.starts_at,
    null, null, payload.readers, payload.captures])).digest('hex');
  const catalogRevision = createHash('sha256').update(JSON.stringify([{ legacy_id: 'EX-1', summary: ticketTitle }])).digest('hex');
  const path = '/api/meetings/eng/call';
  documents.set(path, { ...payload, properties: [
    { key: 'source_revision', value: legacyRevision },
    { key: 'ticket_catalog_revision', value: catalogRevision },
  ] });
  assert.deepEqual(await publishMeetings(input), { published: 1, unchanged: 0, failed: 0 });
  assert.deepEqual(documents.get(path).captures[0].embedding, [1, 0]);
  assert.ok(documents.get(path).captures[0].properties.some(({ key, value }) => key === 'segment_count' && value === 1));
  assert.deepEqual(await publishMeetings(input), { published: 0, unchanged: 1, failed: 0 });
  payload.captures.push({ ...payload.captures[0], external_id: 'two' });
  assert.deepEqual(await publishMeetings(input), { published: 1, unchanged: 0, failed: 0 });
  ticketTitle = 'Updated issue';
  input.meetings.unshift({ ...input.meetings[0], occurrence: 'reject' });
  assert.deepEqual(await publishMeetings(input), { published: 1, unchanged: 0, failed: 1 });
  assert.equal(embeddings, 4);
  assert.equal(documents.size, 1);
});
