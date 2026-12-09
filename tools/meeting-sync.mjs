// Scheduled Teams source adapter. Produces the Hub's meeting import payload from Microsoft Graph.
import { createHash } from 'node:crypto';
import { readFile } from 'node:fs/promises';

const graphOrigin = 'https://graph.microsoft.com';
const minute = 60_000;
const day = 24 * 60 * minute;
const uuid = /^[0-9a-f]{8}-(?:[0-9a-f]{4}-){3}[0-9a-f]{12}$/i;

const isUserId = (value) => typeof value === 'string' && /^[A-Za-z0-9_-]{1,128}$/.test(value);
const isText = (value) => typeof value === 'string' && value.trim() !== '' && !/[\x00-\x1f\x7f]/.test(value);
const isPathId = (value) => isText(value) && value !== '.' && value !== '..';

function validateSeries(items) {
  if (!Array.isArray(items)) {
    throw new Error('Meeting manifest needs an explicit series allowlist');
  }
  const keys = new Set();
  for (const series of items) {
    if (!series || typeof series.key !== 'string' || !/^[a-z0-9][a-z0-9-]{0,39}$/.test(series.key) ||
        keys.has(series.key) || !isText(series.title)) {
      throw new Error('Meeting manifest series needs a unique key and title');
    }
    for (const field of ['organizer_id', 'online_meeting_id', 'calendar_series_id']) {
      if (!isPathId(series[field])) throw new Error(`Meeting manifest series requires ${field}`);
    }
    if (series.calendar_user_id !== undefined && !isPathId(series.calendar_user_id)) {
      throw new Error('Meeting manifest calendar_user_id is invalid');
    }
    if (!Array.isArray(series.readers) ||
        !series.readers.every(isUserId) || new Set(series.readers).size !== series.readers.length) {
      throw new Error('Meeting manifest series requires distinct readers with valid account IDs');
    }
    keys.add(series.key);
  }
}

function validateManifest(manifest) {
  if (!manifest || typeof manifest !== 'object' || Array.isArray(manifest)) {
    throw new Error('Meeting manifest must be an object');
  }
  if (manifest.lookback_days !== undefined &&
      (!Number.isInteger(manifest.lookback_days) || manifest.lookback_days < 1 || manifest.lookback_days > 365)) {
    throw new Error('Meeting manifest lookback_days must be an integer from 1 to 365');
  }
  return manifest;
}

export async function loadMeetingManifest(path) {
  const manifest = validateManifest(JSON.parse(await readFile(path, 'utf8')));
  if (manifest.series !== undefined) validateSeries(manifest.series);
  return manifest;
}

export function parseHubMeetingSeries(response) {
  try {
    if (!Array.isArray(response?.items)) throw new Error('Expected series items');
    const series = response.items.map(({ key, title, readers, binding, series_revision }) => {
      if (!binding || !Number.isSafeInteger(series_revision) || series_revision < 1) {
        throw new Error('Expected a binding and revision');
      }
      const { organizer_id, online_meeting_id, calendar_series_id, calendar_user_id } = binding;
      return { key, title, readers, series_revision, organizer_id, online_meeting_id, calendar_series_id,
        calendar_user_id: calendar_user_id ?? undefined };
    });
    validateSeries(series);
    return series;
  } catch {
    throw new Error('Invalid meeting series response');
  }
}

export async function getGraphAccessToken({ env = process.env, fetchImpl = fetch,
  scope = `${graphOrigin}/.default` } = {}) {
  const tenant = env.AZURE_TENANT_ID;
  const client = env.AZURE_CLIENT_ID;
  const tokenFile = env.AZURE_FEDERATED_TOKEN_FILE;
  if (!uuid.test(tenant ?? '') || !uuid.test(client ?? '') || !tokenFile) {
    throw new Error('Graph workload identity requires AZURE_TENANT_ID, AZURE_CLIENT_ID and AZURE_FEDERATED_TOKEN_FILE');
  }
  const assertion = (await readFile(tokenFile, 'utf8')).trim();
  if (!assertion) throw new Error('Graph workload identity assertion file is empty');
  const body = new URLSearchParams({
    client_id: client,
    client_assertion: assertion,
    client_assertion_type: 'urn:ietf:params:oauth:client-assertion-type:jwt-bearer',
    scope,
    grant_type: 'client_credentials',
  });
  const result = await fetchImpl(`https://login.microsoftonline.com/${tenant}/oauth2/v2.0/token`, {
    method: 'POST',
    body,
    redirect: 'error',
    signal: AbortSignal.timeout(30_000),
  });
  if (!result.ok) throw new Error(`Graph workload identity token exchange failed (HTTP ${result.status})`);
  const { access_token: token } = await result.json();
  if (!isText(token)) throw new Error('Graph workload identity response has no access token');
  return token;
}

function parseCueTime(value) {
  const match = /^(?:(\d{2,}):)?([0-5]\d):([0-5]\d)\.(\d{3})$/.exec(value);
  if (!match) throw new Error('Invalid WebVTT cue timestamp');
  const [, hours, minutes, seconds, millis] = match;
  const time = ((Number(hours ?? 0) * 60 + Number(minutes)) * 60 + Number(seconds)) * 1000 + Number(millis);
  if (!Number.isSafeInteger(time)) throw new Error('Invalid WebVTT cue timestamp');
  return time;
}

function cueText(value) {
  const entities = { amp: '&', lt: '<', gt: '>', quot: '"', apos: "'", nbsp: ' ', lrm: '\u200e', rlm: '\u200f' };
  return value.replace(/<[^>]*>/g, '').replace(/&(#x[\da-f]+|#\d+|[a-z]+);/gi, (whole, entity) => {
    if (!entity.startsWith('#')) return Object.hasOwn(entities, entity) ? entities[entity] : whole;
    const point = /^#x/i.test(entity) ? Number.parseInt(entity.slice(2), 16) : Number(entity.slice(1));
    return point > 0 && point <= 0x10ffff && !(point >= 0xd800 && point <= 0xdfff) ? String.fromCodePoint(point) : whole;
  }).replace(/[\x00-\x1f\x7f\s]+/g, ' ').trim();
}

export function parseVtt(body) {
  const normalized = body.replace(/^\uFEFF/, '').replace(/\r\n?/g, '\n');
  if (!/^WEBVTT(?:[ \t][^\n]*)?(?:\n|$)/.test(normalized)) throw new Error('Expected WebVTT transcript');
  const segments = [];
  for (const block of normalized.split(/\n(?:[ \t]*\n)+/).slice(1)) {
    const lines = block.split('\n').map((line) => line.trim());
    if (/^(?:NOTE|STYLE|REGION)(?:\s|$)/.test(lines[0])) continue;
    const timingLine = lines[0].includes('-->') ? 0 : 1;
    const match = /^(\S+)\s+-->\s+(\S+)(?:\s.*)?$/.exec(lines[timingLine] ?? '');
    if (!match) continue;
    const start_ms = parseCueTime(match[1]);
    const end_ms = parseCueTime(match[2]);
    if (end_ms <= start_ms) throw new Error('Invalid WebVTT cue interval');
    const body = lines.slice(timingLine + 1).join(' ');
    const voice = /<v(?:\.[^\s>]+)*\s+([^>]+)>/.exec(body);
    const text = cueText(body);
    if (text) segments.push({ start_ms, end_ms, speaker: cueText(voice?.[1] ?? '') || 'Unknown', text });
  }
  return segments;
}

function graphTime(value) {
  if (typeof value === 'string') return Date.parse(value);
  if (value?.timeZone !== 'UTC' || typeof value.dateTime !== 'string') return NaN;
  return Date.parse(/(?:Z|[+-]\d\d:\d\d)$/i.test(value.dateTime) ? value.dateTime : `${value.dateTime}Z`);
}

const pathId = (value) => encodeURIComponent(value);
const occurrenceKey = (uid) => createHash('sha256').update(uid).digest('hex');

export function teamsCaptureForRevision(capture) {
  // Learning when an already imported Teams artifact was created does not invalidate its embeddings.
  if (capture.source !== 'teams') return capture;
  const properties = capture.properties?.filter(({ key }) => key !== 'capture_created_at');
  if (!properties || properties.length === capture.properties.length) return capture;
  if (properties.length) return { ...capture, properties };
  const { properties: _createdAt, ...content } = capture;
  return content;
}

function safeSourceUrl(value) {
  if (typeof value !== 'string') return undefined;
  try {
    const url = new URL(value);
    if (url.protocol === 'https:' && !url.username && !url.password) return url.href;
  } catch {
    // Invalid source links are omitted instead of being made clickable.
  }
  return undefined;
}

async function listGraph(start, request) {
  const path = new URL(start, graphOrigin).pathname;
  const seen = new Set();
  const values = [];
  for (let next = start; next;) {
    const url = new URL(next, graphOrigin);
    if (url.origin !== graphOrigin || url.username || url.password || url.hash ||
        decodeURIComponent(url.pathname) !== decodeURIComponent(path) || seen.has(url.href)) {
      throw new Error('Unexpected Microsoft Graph pagination URL');
    }
    seen.add(url.href);
    const response = await request(url, 'application/json');
    if (!response.ok) throw new Error(`Microsoft Graph list failed (HTTP ${response.status})`);
    const page = await response.json();
    if (!Array.isArray(page.value)) throw new Error('Microsoft Graph list is missing its value array');
    values.push(...page.value);
    next = page['@odata.nextLink'];
    if (next != null && typeof next !== 'string') throw new Error('Invalid Microsoft Graph pagination URL');
  }
  return values;
}

// For the organizer's calendar, callId groups restarted recordings but has no calendar UID.
// Match a call once against its time window in this explicitly configured calendar series.
function matchCaptures(events, rows) {
  const calls = new Map();
  const artifactIds = new Set();
  for (const artifact of rows) {
    if (!isPathId(artifact?.id) || artifactIds.has(artifact.id)) continue;
    artifactIds.add(artifact.id);
    const key = artifact.callId || artifact.id;
    if (!calls.has(key)) calls.set(key, []);
    calls.get(key).push(artifact);
  }
  const byOccurrence = new Map();
  for (const artifacts of calls.values()) {
    const times = artifacts.map((artifact) => graphTime(artifact.createdDateTime)).filter(Number.isFinite);
    if (!times.length) continue;
    const start = Math.min(...times);
    const matches = events.filter((event) => start >= event.start - 10 * minute && start < event.end);
    if (matches.length !== 1) continue;
    const { occurrence } = matches[0];
    const previous = byOccurrence.get(occurrence) ?? [];
    byOccurrence.set(occurrence, previous.concat(artifacts));
  }
  return byOccurrence;
}

export async function collectTeamsTranscripts(manifest, { token, fetchImpl = fetch, now = new Date() } = {}) {
  validateManifest(manifest);
  validateSeries(manifest.series);
  if (!isText(token)) throw new Error('A Microsoft Graph access token is required');
  const until = new Date(now);
  if (!Number.isFinite(until.valueOf())) throw new Error('Invalid meeting sync date');
  const since = new Date(until.valueOf() - (manifest.lookback_days ?? 60) * day);
  const meetings = [];
  const skipped = [];
  const request = (target, accept) => {
    const url = new URL(target, graphOrigin);
    if (url.origin !== graphOrigin || url.username || url.password || url.hash) {
      throw new Error('Unexpected Microsoft Graph request URL');
    }
    return fetchImpl(url, {
      headers: { authorization: `Bearer ${token}`, accept, prefer: 'IdType="ImmutableId", outlook.timezone="UTC"' },
      redirect: 'error',
      signal: AbortSignal.timeout(60_000),
    });
  };

  for (const config of manifest.series) {
    const series = config.key;
    const organizer = pathId(config.organizer_id);
    const mailbox = pathId(config.calendar_user_id ?? config.organizer_id);
    const calendar = pathId(config.calendar_series_id);
    const meeting = pathId(config.online_meeting_id);
    const query = new URLSearchParams({
      startDateTime: since.toISOString(),
      endDateTime: until.toISOString(),
      $select: 'iCalUId,subject,start,end,isCancelled,webLink',
    });
    const calendarPath = `/v1.0/users/${mailbox}/events/${calendar}/instances?${query}`;
    const transcriptPath = `/v1.0/users/${organizer}/onlineMeetings/${meeting}/transcripts`;
    const candidates = (await listGraph(calendarPath, request))
      .filter((event) => !event.isCancelled && isText(event.iCalUId))
      .map((event) => ({
        occurrence: occurrenceKey(event.iCalUId),
        start: graphTime(event.start),
        end: graphTime(event.end),
        title: isText(event.subject) ? event.subject : config.title,
        source_url: safeSourceUrl(event.webLink),
      }))
      .filter((event) => event.start < event.end && event.end <= until.valueOf());
    const events = [...new Map(candidates.map((event) => [event.occurrence, event])).values()];
    if (!events.length) continue;

    const capturesByOccurrence = matchCaptures(events, await listGraph(transcriptPath, request));
    for (const event of events) {
      const { occurrence, title, source_url } = event;
      const artifacts = capturesByOccurrence.get(occurrence) ?? [];
      if (!artifacts.length) {
        skipped.push({ series, occurrence, reason: 'No matching transcript artifacts' });
      }
      const captures = [];
      let incomplete;
      for (const artifact of artifacts.sort((a, b) => graphTime(a.createdDateTime) - graphTime(b.createdDateTime))) {
        const response = await request(`${transcriptPath}/${pathId(artifact.id)}/content`, 'text/vtt');
        if ([403, 404, 410].includes(response.status)) {
          incomplete = `Transcript artifact unavailable (HTTP ${response.status})`;
          break;
        }
        if (!response.ok) throw new Error(`Microsoft Graph transcript failed (HTTP ${response.status})`);
        const vtt = await response.text();
        let segments;
        try {
          segments = parseVtt(vtt);
        } catch {
          incomplete = 'Transcript artifact is not valid WebVTT';
          break;
        }
        if (!segments.length) continue;
        const capture = { source: 'teams', external_id: artifact.id, segments };
        const createdAt = graphTime(artifact.createdDateTime);
        if (Number.isFinite(createdAt)) {
          capture.properties = [{ key: 'capture_created_at', value: typeof artifact.createdDateTime === 'string'
            ? artifact.createdDateTime : new Date(createdAt).toISOString() }];
        }
        captures.push(capture);
      }
      if (incomplete || (artifacts.length && !captures.length)) {
        skipped.push({ series, occurrence, reason: incomplete ?? 'No transcript cues' });
        continue;
      }
      meetings.push({
        series,
        occurrence,
        payload: {
          series_title: config.title,
          title,
          starts_at: new Date(event.start).toISOString(),
          ends_at: new Date(event.end).toISOString(),
          ...(source_url ? { source_url } : {}),
          readers: config.readers,
          captures,
        },
      });
    }
  }
  return { meetings, skipped };
}

export { collectTeamsTranscripts as collectMeetingTranscripts };
