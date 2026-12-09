import assert from 'node:assert/strict';
import { mkdtemp, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import test from 'node:test';
import { collectMeetingTranscripts, getGraphAccessToken, loadMeetingManifest, parseVtt } from './meeting-sync.mjs';

const manifest = {
  series: [{
    key: 'design-review',
    title: 'Design review',
    organizer_id: 'organizer',
    online_meeting_id: 'meeting',
    calendar_series_id: 'calendar',
    calendar_user_id: 'calendar-owner',
    readers: ['alice'],
  }],
  lookback_days: 14,
};
const now = new Date('2026-07-07T18:00:00Z');
const start = '2026-07-06T15:00:00.000Z';
const end = '2026-07-06T16:00:00.000Z';
const vtt = 'WEBVTT\r\n\r\n1\r\n00:01.100 --> 00:04.300 align:start\r\n<v Alice &amp; Bob>Review <c>this</c>\r\nsecond line.</v>\r\n\r\nNOTE ignore this block\r\n00:05.000 --> 00:06.000\r\nignored\r\n';
const segment = { start_ms: 1100, end_ms: 4300, speaker: 'Alice & Bob', text: 'Review this second line.' };

const json = (body) => Response.json(body);

test('parses attributed WebVTT cues without retaining cue markup', async () => {
  assert.deepEqual(parseVtt(vtt), [segment]);
  assert.throws(() => parseVtt('<html>sign in</html>'), /WebVTT/);
});

function sources({ missingContent = false, foreignCursor = false } = {}) {
  const seen = [];
  const fetchImpl = async (input, options) => {
    const url = new URL(input);
    seen.push({ url, options });
    if (url.pathname.endsWith('/instances')) {
      if (foreignCursor) return json({ value: [], '@odata.nextLink': 'https://example.com/cursor' });
      assert.equal(url.pathname, '/v1.0/users/calendar-owner/events/calendar/instances');
      assert.match(options.headers.prefer, /IdType="ImmutableId"/);
      const visit = { iCalUId: 'visit', subject: 'Renamed design review', start: { dateTime: '2026-07-06T15:00:00', timeZone: 'UTC' }, end: { dateTime: '2026-07-06T16:00:00', timeZone: 'UTC' }, webLink: 'https://outlook.example.com/event' };
      return json({ value: [
        { iCalUId: 'earlier-visit', start: { dateTime: '2026-07-05T15:00:00', timeZone: 'UTC' }, end: { dateTime: '2026-07-05T16:00:00', timeZone: 'UTC' } },
        visit, visit,
      ] });
    }
    if (url.pathname.endsWith('/transcripts')) {
      if (url.searchParams.has('$skiptoken')) return json({ value: [
        { id: 'later', callId: 'same-call', createdDateTime: '2026-07-06T15:04:00Z', endDateTime: '2026-07-06T15:59:00Z' },
      ] });
      return json({
        value: [
          { id: 'opener', callId: 'same-call', createdDateTime: '2026-07-06T14:59:00Z', endDateTime: '2026-07-06T15:04:00Z' },
        ],
        '@odata.nextLink': `${url.origin}${url.pathname}?%24skiptoken=next`,
      });
    }
    if (url.pathname.endsWith('/later/content') && missingContent) return new Response(null, { status: 404 });
    if (url.pathname.endsWith('/content')) return new Response(vtt);
    throw new Error('unexpected fixture URL');
  };
  return { fetchImpl, seen };
}

test('joins paginated transcript artifacts under one named calendar occurrence', async () => {
  const { fetchImpl, seen } = sources();
  const result = await collectMeetingTranscripts(manifest, { token: 'example-token', fetchImpl, now });
  assert.equal(result.meetings.length, 2);
  const meeting = result.meetings.find(({ payload }) => payload.captures.length > 0);
  assert.equal(meeting.series, 'design-review');
  assert.match(meeting.occurrence, /^[a-f0-9]{64}$/);
  assert.deepEqual(meeting.payload, {
    series_title: 'Design review',
    title: 'Renamed design review',
    starts_at: start,
    ends_at: end,
    source_url: 'https://outlook.example.com/event',
    readers: ['alice'],
    captures: [
      { source: 'teams', external_id: 'opener', segments: [segment],
        properties: [{ key: 'capture_created_at', value: '2026-07-06T14:59:00Z' }] },
      { source: 'teams', external_id: 'later', segments: [segment],
        properties: [{ key: 'capture_created_at', value: '2026-07-06T15:04:00Z' }] },
    ],
  });
  assert.equal(seen.filter(({ url }) => url.pathname.endsWith('/transcripts')).length, 2);
  assert.ok(seen.every(({ options }) => options.redirect === 'error'));
});

test('reports completed calendar slots that have no transcript artifacts', async () => {
  const completed = { iCalUId: 'completed', start, end };
  const fetchImpl = async (input) => {
    const url = new URL(input);
    if (url.pathname.endsWith('/instances')) return json({ value: [
      completed,
      { ...completed, iCalUId: 'cancelled', isCancelled: true },
      { iCalUId: 'future', start: '2026-07-08T15:00:00Z', end: '2026-07-08T16:00:00Z' },
    ] });
    assert.ok(url.pathname.endsWith('/transcripts'));
    return json({ value: [] });
  };
  const { meetings, skipped } = await collectMeetingTranscripts(manifest, { token: 'example-token', fetchImpl, now });
  assert.equal(meetings.length, 1);
  const [{ series, occurrence, payload }] = meetings;
  assert.deepEqual(payload, {
    series_title: 'Design review', title: 'Design review', starts_at: start, ends_at: end, readers: ['alice'], captures: [],
  });
  assert.deepEqual(skipped, [{ series, occurrence, reason: 'No matching transcript artifacts' }]);
});

test('withholds partial occurrences when a listed capture is unavailable', async () => {
  const { fetchImpl } = sources({ missingContent: true });
  const result = await collectMeetingTranscripts(manifest, { token: 'example-token', fetchImpl, now });
  assert.deepEqual(result.meetings.map(({ payload }) => payload.starts_at), ['2026-07-05T15:00:00.000Z']);
  assert.ok(result.skipped.some(({ reason }) => reason.includes('404')));
});

test('rejects a pagination cursor on a different origin before sending its token', async () => {
  const { fetchImpl, seen } = sources({ foreignCursor: true });
  await assert.rejects(collectMeetingTranscripts(manifest, { token: 'example-token', fetchImpl, now }), /pagination URL/);
  assert.ok(seen.every(({ url }) => url.origin === 'https://graph.microsoft.com'));
});

test('loads an explicit allowlist and exchanges a workload identity assertion', async () => {
  const temp = await mkdtemp(join(tmpdir(), 'meeting-adapter-'));
  try {
    const configFile = join(temp, 'manifest.json');
    await writeFile(configFile, JSON.stringify(manifest));
    assert.deepEqual(await loadMeetingManifest(configFile), manifest);
    await writeFile(configFile, JSON.stringify({ series: [{ ...manifest.series[0], readers: [] }] }));
    assert.deepEqual((await loadMeetingManifest(configFile)).series[0].readers, []);
    await writeFile(configFile, JSON.stringify({ series: [] }));
    assert.deepEqual((await loadMeetingManifest(configFile)).series, []);
    await writeFile(configFile, JSON.stringify({ lookback_days: 14 }));
    assert.deepEqual(await loadMeetingManifest(configFile), { lookback_days: 14 });
    await writeFile(configFile, JSON.stringify({ series: null }));
    await assert.rejects(loadMeetingManifest(configFile), /allowlist/);
    const assertionFile = join(temp, 'assertion');
    await writeFile(assertionFile, 'example-assertion\n');
    const tenantId = '00000000-0000-0000-0000-000000000001';
    const clientId = '00000000-0000-0000-0000-000000000002';
    const token = await getGraphAccessToken({
      env: { AZURE_TENANT_ID: tenantId, AZURE_CLIENT_ID: clientId, AZURE_FEDERATED_TOKEN_FILE: assertionFile },
      fetchImpl: async (url, options) => {
        assert.equal(String(url), `https://login.microsoftonline.com/${tenantId}/oauth2/v2.0/token`);
        assert.equal(options.redirect, 'error');
        assert.equal(options.body.get('client_assertion'), 'example-assertion');
        assert.equal(options.body.get('scope'), 'https://graph.microsoft.com/.default');
        return json({ access_token: 'example-token' });
      },
    });
    assert.equal(token, 'example-token');
  } finally {
    await rm(temp, { recursive: true, force: true });
  }
});
