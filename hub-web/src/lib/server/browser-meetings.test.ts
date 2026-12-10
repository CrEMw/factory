import assert from 'node:assert/strict';
import { test } from 'node:test';
import { canonicalCaptureId, loadBrowserMeeting, loadBrowserMeetings } from '#lib/server/browser-meetings';

process.env.HUB_HTTP = 'http://hub.test';
delete process.env.HUB_CALLER_SECRET_FILE;

const locals = { user: { id: 'reader', email: 'reader@example.test', name: 'Reader' }, sessionCreatedAt: Date.now() };
const ontology = { node_kinds: [], edge_types: [] };
const empty = { items: [], total: 0 };
const occurrence = {
  series: 'eng:weekly', series_title: 'Engineering', occurrence: 'first', title: 'Review',
  starts_at: '2026-01-05T13:00:00Z', ends_at: null, source_url: null,
  properties: [], series_properties: [], ticket_annotations: [], ticket_links: []
};

function fixture(reply: (url: URL) => Response) {
  const seen: string[] = [];
  const fetchImpl: typeof fetch = async (input, init) => {
    const url = new URL(input instanceof Request ? input.url : input);
    const headers = new Headers(init?.headers);
    assert.equal(url.origin, 'http://hub.test');
    assert.equal(init?.method, 'GET');
    assert.equal(headers.get('x-hub-caller'), 'hub-web');
    assert.equal(headers.get('x-hub-actor'), 'user:reader');
    assert.equal(headers.get('x-hub-actor-kind'), 'human');
    assert.equal(headers.get('x-hub-fresh'), '1');
    url.searchParams.sort();
    seen.push(url.pathname + url.search);
    return reply(url);
  };
  return { fetchImpl, seen };
}

test('browser meeting lists execute one GraphQL operation and preserve filters and optional series', async () => {
  const { fetchImpl, seen } = fixture(url => {
    if (url.pathname === '/api/ontology') return Response.json(ontology);
    if (url.pathname === '/api/meetings/series') return new Response(null, { status: 404 });
    assert.equal(url.pathname, '/api/meetings');
    return Response.json(empty);
  });
  assert.deepEqual(structuredClone(await loadBrowserMeetings(fetchImpl, locals, { series: 'eng:weekly', offset: 0, limit: 50 })),
    { result: empty, seriesNodes: [] });
  assert.deepEqual(seen, [
    '/api/ontology', '/api/meetings?limit=50&offset=0&series=eng%3Aweekly', '/api/meetings/series?limit=100&series=eng%3Aweekly'
  ]);
  seen.length = 0;
  assert.deepEqual(structuredClone(await loadBrowserMeetings(fetchImpl, locals, { ticket: 'AIM-3', offset: 50, limit: 50 })),
    { result: empty, seriesNodes: [] });
  assert.deepEqual(seen, ['/api/ontology', '/api/meetings?limit=50&offset=50&ticket=AIM-3']);
});

test('browser meeting detail preserves pagination and encodes transcript and part IDs once', async () => {
  const { fetchImpl, seen } = fixture(url => {
    if (url.pathname === '/api/ontology') return Response.json(ontology);
    assert.equal(url.pathname, '/api/meetings/eng%3Aweekly/first');
    const show = url.searchParams.has('include_transcript');
    return Response.json({ ...occurrence, captures: [{
      id: 'A', node_id: '5998', external_id: 'A', source: 'teams', segment_count: 1, properties: [],
      parts: [{ node_id: '5999', external_id: 'A', segment_count: 1, segment_offset: 0, properties: [] }],
      ...(show && { segments: [{
        start_ms: 2_500_000_000, end_ms: 2_500_001_000, timeline_start_ms: 50, timeline_end_ms: 1050,
        capture_id: 'A', segment_index: 0, speaker: null, text: 'Synthetic cue',
        properties: [{ key: 'fixture', value: { canonicalKey: true } }]
      }] })
    }] });
  });
  const meeting = await loadBrowserMeeting(fetchImpl, locals, 'eng:weekly', 'first', { offset: 0, limit: 50 });
  const [capture] = meeting.captures;
  assert.equal(capture.node_id, '5ve');
  assert.equal(capture.parts?.[0].node_id, '5vf');
  assert.deepEqual(structuredClone(capture.segments?.[0]), {
    start_ms: 2_500_000_000, end_ms: 2_500_001_000, timeline_start_ms: 50, timeline_end_ms: 1050,
    capture_id: 'A', segment_index: 0, speaker: null, text: 'Synthetic cue',
    properties: [{ key: 'fixture', value: { canonicalKey: true } }]
  });
  for (const id of ['5ve', '5VE', '5998', 'AAAAAAAAAALW4']) assert.equal(canonicalCaptureId(meeting, id), '5ve');
  assert.equal(canonicalCaptureId(meeting, '5VF'), '5vf');
  assert.equal(canonicalCaptureId(meeting, 'A'), 'A', 'source capture IDs remain exact');
  assert.deepEqual(seen, [
    '/api/ontology', '/api/meetings/eng%3Aweekly/first?include_transcript=true&segment_limit=50&segment_offset=0'
  ]);
  seen.length = 0;
  const summary = await loadBrowserMeeting(fetchImpl, locals, 'eng:weekly', 'first');
  assert.equal(summary.captures[0].segments, undefined);
  assert.deepEqual(seen, ['/api/ontology', '/api/meetings/eng%3Aweekly/first']);
});

test('browser meetings preserve sign-in, scoped restrictions and Hub read denials', async () => {
  const scoped = fixture(() => Response.json({ ...ontology, scoped: true }));
  await assert.rejects(loadBrowserMeetings(scoped.fetchImpl, { user: null }, { offset: 0, limit: 50 }), { status: 401 });
  assert.deepEqual(scoped.seen, []);
  await assert.rejects(loadBrowserMeeting(scoped.fetchImpl, locals, 'series', 'first'), { status: 403 });
  assert.deepEqual(scoped.seen, ['/api/ontology']);

  const denied = fixture(url => url.pathname === '/api/ontology' ? Response.json(ontology)
    : Response.json({ error: 'forbidden' }, { status: 403 }));
  await assert.rejects(loadBrowserMeetings(denied.fetchImpl, locals, { ticket: 'AIM-3', offset: 0, limit: 50 }), { status: 403 });
  assert.deepEqual(denied.seen, ['/api/ontology', '/api/meetings?limit=50&offset=0&ticket=AIM-3']);
});
