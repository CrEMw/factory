import assert from 'node:assert/strict';
import { test } from 'node:test';
import { createEmbeddingClient, enrichMeeting, meetingRevision } from './meeting-enrich.mjs';

const payload = {
  series_title: 'Engineering planning', title: 'Engineering planning',
  starts_at: '2026-01-20T12:00:00Z', readers: ['alice'],
  captures: [{ source: 'calendar', external_id: 'sample', segments: [
    { start_ms: 0, end_ms: 3000, text: 'We agreed to fix the expired session tracker under EX-4.' },
    { start_ms: 3100, end_ms: 5100, text: 'The cart badge layout needs a follow-up.' },
  ] }],
};
const catalog = [
  { legacy_id: 'EX-4', summary: 'Fix the expired session tracker' },
  { legacy_id: 'EX-5', summary: 'Cart badge layout' },
  { legacy_id: 'EX-6', summary: 'Improve tests' },
];

test('links exact evidence automatically and keeps semantic-only matches as mentions', async () => {
  const embed = (texts) => Promise.resolve(texts.map((_, i) => [i + 1, 0]));
  const result = await enrichMeeting(payload, catalog, { embed, model: 'embedding-v1', ticketProject: 'app' });
  assert.deepEqual(result.ticket_links.map(({ legacy_id, relation, capture_id, segment_index }) =>
    [legacy_id, relation, capture_id, segment_index]), [
    ['EX-4', 'discussed_in', 'sample', 0], ['EX-5', 'mentioned_in', 'sample', 1],
  ]);
  assert.equal(result.ticket_annotations.length, 2);
  assert.deepEqual(result.embeddings.series, [1, 0]);
  assert.ok(result.captures[0].segments[0].embedding);
  assert.ok(result.captures[0].segments[0].properties.some(({ key }) => key === 'decision_language'));
});

test('aggregates every cue within its own transcript and keeps capture properties typed', async () => {
  const first = payload.captures[0];
  const source = { ...payload, captures: [
    { ...first, external_id: 'second', segments: first.segments.slice(1) }, first,
  ] };
  const result = await enrichMeeting(source, [], {
    embed: async (inputs) => inputs.map((_, i) => [i + 1, (i + 1) * 2]), model: 'vectors', ticketProject: 'app',
  });
  const [whole, partial] = result.captures;
  assert.deepEqual(whole.embedding, [3.5, 7]);
  assert.deepEqual(partial.embedding, [5, 10]);
  const properties = Object.fromEntries(whole.properties.map(({ key, value }) => [key, value]));
  assert.equal(properties.segment_count, 2);
  assert.equal(properties.embedding_model, 'vectors');
  assert.match(properties.input_sha256, /^[a-f0-9]{64}$/);
  assert.equal(first.embedding, undefined);
  assert.equal(first.properties, undefined);
});

test('revision changes for captions, access and model, and ignores artifact arrival order', () => {
  const params = { model: 'embedding-v1', dimensions: 256, ticketProject: 'app' };
  const original = meetingRevision(payload, params);
  assert.notEqual(meetingRevision({ ...payload, readers: ['bob'] }, params), original);
  assert.notEqual(meetingRevision(payload, { ...params, model: 'embedding-v2' }), original);
  assert.notEqual(meetingRevision({ ...payload, captures: [] }, params), original);
  assert.notEqual(meetingRevision({ ...payload, series_revision: 1 }, params), original);
  assert.notEqual(meetingRevision({ ...payload, series_revision: 2 }, params),
    meetingRevision({ ...payload, series_revision: 1 }, params));
  const captures = [...payload.captures, { ...payload.captures[0], external_id: 'other' }];
  assert.equal(meetingRevision({ ...payload, captures }, params),
    meetingRevision({ ...payload, captures: [...captures].reverse() }, params));
  const teams = { ...payload.captures[0], source: 'teams' };
  const withTimestamp = { ...teams, properties: [{ key: 'capture_created_at', value: payload.starts_at }] };
  assert.notEqual(meetingRevision({ ...payload, captures: [teams] }, params),
    meetingRevision({ ...payload, captures: [withTimestamp] }, params));
});

test('only an unambiguous set of distinctive ticket title terms can add a mention', async () => {
  const source = { ...payload, captures: [{ ...payload.captures[0], segments: [
    { start_ms: 0, end_ms: 3000, text: 'Production should migrate from the old cluster to the new gateway.' },
  ] }] };
  const options = { embed: async (inputs) => inputs.map(() => [1, 0]), model: 'v1', ticketProject: 'app' };
  const match = { legacy_id: 'EX-8', summary: 'Move production gateway to its cluster' };
  assert.equal((await enrichMeeting(source, [match], options)).ticket_links[0]?.relation, 'mentioned_in');
  assert.deepEqual((await enrichMeeting(source, [match, {
    legacy_id: 'EX-9', summary: 'Replace gateway in production cluster',
  }], options)).ticket_links, []);
});

test('links a discussion split across adjacent captions even when no issue key was spoken', async () => {
  const source = { ...payload, captures: [{ ...payload.captures[0], segments: [
    { start_ms: 1000, end_ms: 2400, text: 'Migrate to the new gateway.' },
    { start_ms: 3000, end_ms: 4500, text: 'From the old cluster.' },
    { start_ms: 8000, end_ms: 9500, text: 'Use the separate cluster for production.' },
  ] }] };
  const result = await enrichMeeting(source, [{ legacy_id: 'EX-8', summary: 'Move public production.example.com gateway from the old cluster' }], {
    embed: async (inputs) => inputs.map(() => [1, 0]), model: 'v1', ticketProject: 'app',
  });
  assert.equal(result.ticket_links[0]?.legacy_id, 'EX-8');
  assert.equal(result.ticket_links[0]?.segment_index, 0);
});

test('embedding transport restores response order and keeps credentials on the declared host', async () => {
  const embed = createEmbeddingClient({
    endpoint: 'https://acme.openai.azure.com', model: 'vectors', dimensions: 2,
    token: 'example-token', fetchImpl: async (url, options) => {
      assert.equal(String(url), 'https://acme.openai.azure.com/openai/v1/embeddings');
      assert.equal(options.headers.authorization, 'Bearer example-token');
      assert.equal(options.redirect, 'error');
      return Response.json({ data: [{ index: 1, embedding: [0, 1] }, { index: 0, embedding: [1, 0] }] });
    },
  });
  assert.deepEqual(await embed(['a', 'b']), [[1, 0], [0, 1]]);
  assert.throws(() => createEmbeddingClient({ endpoint: 'https://acme.example.com', model: 'x', token: 'z' }));
});
