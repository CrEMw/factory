import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import { test } from 'node:test';
import { publishMeetings, runMeetingSync } from './meeting-worker.mjs';

const secret = 'example-internal-test-secret-more-than-32';
const installation = {
  data_zone: 'eu', ticket_project: 'app', embedding_model: 'vectors', embedding_dimensions: 2,
  embedding_endpoint: 'https://acme.openai.azure.com', lookback_days: 14,
};
const seriesItem = {
  key: 'eng', title: 'Engineering planning', readers: ['alice'], series_revision: 7,
  binding: { organizer_id: 'organizer', online_meeting_id: 'meeting', calendar_series_id: 'calendar', calendar_user_id: null },
};

test('reads Graph-owned bindings with the worker caller and sends the revision on import', async () => {
  const series = { ...seriesItem, binding: { ...seriesItem.binding, calendar_user_id: 'attendee' } };
  const calls = [];
  let document;
  const counts = await runMeetingSync({
    manifest: installation, secret, now: new Date('2026-07-07T18:00:00Z'),
    getAccessToken: async ({ scope }) => scope ? 'example-foundry-token' : 'example-graph-token',
    fetchImpl: async (url, options) => {
      calls.push([options.method ?? 'GET', url.href]);
      if (url.hostname === 'hub-service') {
        assert.equal(options.headers.authorization, `Bearer ${secret}`);
        assert.equal(options.headers['x-hub-caller'], 'hub-meetings');
        if (url.pathname === '/api/meeting-series') {
          assert.equal(options.method, 'GET');
          return Response.json({ items: [series, { ...seriesItem, key: 'paused', readers: [] }] });
        }
        if (url.pathname === '/api/meetings/tickets') return Response.json({ items: [], total: 0 });
        assert.match(url.pathname, /^\/api\/meetings\/eng\/[a-f0-9]{64}$/);
        if (options.method === 'GET') return new Response(null, { status: 404 });
        document = JSON.parse(options.body);
        return new Response(null, { status: 204 });
      }
      if (url.hostname === 'graph.microsoft.com') {
        assert.equal(options.headers.authorization, 'Bearer example-graph-token');
        if (url.pathname === '/v1.0/users/attendee/events/calendar/instances') return Response.json({ value: [
          { iCalUId: 'occurrence', start: '2026-07-06T15:00:00Z', end: '2026-07-06T16:00:00Z' },
        ] });
        if (url.pathname === '/v1.0/users/organizer/onlineMeetings/meeting/transcripts') return Response.json({ value: [
          { id: 'capture', createdDateTime: '2026-07-06T15:00:00Z' },
        ] });
        assert.equal(url.pathname, '/v1.0/users/organizer/onlineMeetings/meeting/transcripts/capture/content');
        return new Response('WEBVTT\n\n00:01.100 --> 00:04.300\n<v Alice>Example caption.\n');
      }
      assert.equal(url.hostname, 'acme.openai.azure.com');
      assert.equal(options.headers.authorization, 'Bearer example-foundry-token');
      return Response.json({ data: JSON.parse(options.body).input.map((_, index) => ({ index, embedding: [1, 0] })) });
    },
  });
  assert.deepEqual(counts, { published: 1, unchanged: 0, failed: 0, unavailable: 0 });
  assert.deepEqual(calls[0], ['GET', 'http://hub-service:8000/api/meeting-series']);
  assert.equal(document.series_revision, 7);
  assert.deepEqual(document.readers, ['alice']);
  assert.equal(document.binding, undefined);
  assert.deepEqual(document.series_properties.map(({ key }) => key), ['analyzer_version', 'embedding_model', 'input_sha256']);
  assert.equal(document.captures[0].segments[0].text, 'Example caption.');
  assert.deepEqual(document.captures[0].properties.find(({ key }) => key === 'capture_created_at'),
    { key: 'capture_created_at', value: '2026-07-06T15:00:00Z' });
});

test('rejects invalid Graph-owned rows before getting workload tokens or making Graph requests', async () => {
  for (const invalid of [{ ...seriesItem, series_revision: 0 }, { ...seriesItem, binding: null },
    { ...seriesItem, binding: { ...seriesItem.binding, calendar_series_id: '..' } }]) {
    const calls = [];
    await assert.rejects(runMeetingSync({
      manifest: installation, secret,
      getAccessToken: async () => { throw new Error('unexpected workload token'); },
      fetchImpl: async (url, options) => {
        calls.push([options.method, url.href]);
        return Response.json({ items: [seriesItem, { ...invalid, key: 'invalid' }] });
      },
    }), /invalid meeting series response/i);
    assert.deepEqual(calls, [['GET', 'http://hub-service:8000/api/meeting-series']]);
  }
});

test('preserves explicit legacy manifest writes and never uses an empty Hub list as a manifest write', async () => {
  for (const { manifest, method } of [
    { manifest: { ...installation, series: [] }, method: 'PUT' },
    { manifest: installation, method: 'GET' },
  ]) {
    const calls = [];
    const counts = await runMeetingSync({
      manifest, secret, getAccessToken: async () => { throw new Error('unexpected workload token'); },
      fetchImpl: async (url, options) => {
        calls.push([options.method, url.href]);
        assert.equal(options.body, method === 'PUT' ? '{"items":[]}' : undefined);
        return Response.json({ items: [] });
      },
    });
    assert.deepEqual(counts, { published: 0, unchanged: 0, failed: 0, unavailable: 0 });
    assert.deepEqual(calls, [[method, 'http://hub-service:8000/api/meeting-series']]);
  }
});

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
    readers: ['alice'], captures: [{ source: 'teams', external_id: 'one',
      segments: [{ start_ms: 0, end_ms: 3000, text: 'We discussed EX-1.' }] }],
  };
  const input = {
    meetings: [{ series: 'eng', occurrence: 'call', payload }], ticketProject: 'app', model: 'vectors', dimensions: 2,
    secret, fetchImpl,
    embed: async (texts) => { embeddings += 1; return texts.map(() => [1, 0]); },
  };
  const revisionFor = (version) => createHash('sha256').update(JSON.stringify([version, input.model,
    input.dimensions, input.ticketProject, payload.series_title, payload.title, payload.starts_at,
    null, null, payload.readers, payload.captures])).digest('hex');
  const previousRevision = revisionFor('meeting-evidence-4');
  const catalogRevision = createHash('sha256').update(JSON.stringify([{ legacy_id: 'EX-1', summary: ticketTitle }])).digest('hex');
  const path = '/api/meetings/eng/call';
  documents.set(path, { ...payload, properties: [
    { key: 'source_revision', value: revisionFor('meeting-evidence-3') },
    { key: 'ticket_catalog_revision', value: catalogRevision },
  ] });
  assert.deepEqual(await publishMeetings(input), { published: 1, unchanged: 0, failed: 0 });
  assert.equal(documents.get(path).properties.find(({ key }) => key === 'source_revision').value, previousRevision);
  assert.deepEqual(documents.get(path).captures[0].embedding, [1, 0]);
  assert.ok(documents.get(path).captures[0].properties.some(({ key, value }) => key === 'segment_count' && value === 1));
  payload.captures[0].properties = [{ key: 'capture_created_at', value: '2026-01-20T12:00:00Z' }];
  assert.deepEqual(await publishMeetings(input), { published: 0, unchanged: 1, failed: 0 });
  const secondPart = [{ key: 'capture_created_at', value: '2026-01-20T12:15:00Z' },
    { key: 'content_correlation_id', value: 'provider-recording-two' }];
  payload.captures.push({ ...payload.captures[0], external_id: 'two', properties: secondPart });
  assert.deepEqual(await publishMeetings(input), { published: 1, unchanged: 0, failed: 0 });
  assert.deepEqual(documents.get(path).captures.map(({ external_id }) => external_id), ['one', 'two']);
  assert.deepEqual(documents.get(path).captures[1].properties.slice(0, secondPart.length), secondPart);
  ticketTitle = 'Updated issue';
  input.meetings.unshift({ ...input.meetings[0], occurrence: 'reject' });
  assert.deepEqual(await publishMeetings(input), { published: 1, unchanged: 0, failed: 1 });
  assert.equal(embeddings, 4);
  assert.equal(documents.size, 1);
});
