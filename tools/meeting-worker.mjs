import { createHash } from 'node:crypto';
import { readFile } from 'node:fs/promises';
import { pathToFileURL } from 'node:url';
import {
  collectTeamsTranscripts, getGraphAccessToken, loadMeetingManifest, parseHubMeetingSeries, teamsCaptureForRevision,
} from './meeting-sync.mjs';
import { createEmbeddingClient, enrichMeeting, meetingRevision } from './meeting-enrich.mjs';

const hubOrigin = 'http://hub-service:8000';
const tokenScope = 'https://cognitiveservices.azure.com/.default';

function client(secret, fetchImpl) {
  if (secret.length < 32) throw new Error('meeting worker Hub secret is missing or too short');
  return async (path, body) => {
    const url = new URL(path, hubOrigin);
    if (url.origin !== hubOrigin) throw new Error('invalid meeting worker Hub route');
    const response = await fetchImpl(url, {
      method: body === undefined ? 'GET' : 'PUT', redirect: 'error', signal: AbortSignal.timeout(60000),
      headers: { authorization: `Bearer ${secret}`, 'x-hub-caller': 'hub-meetings', 'content-type': 'application/json' },
      body: body === undefined ? undefined : JSON.stringify(body),
    });
    if (response.status === 404 && body === undefined) return null;
    if (!response.ok) throw new Error(`meeting worker Hub HTTP ${response.status}`);
    return response.status === 204 ? null : response.json();
  };
}

async function ticketCatalog(hub, project) {
  if (!/^[a-z][a-z0-9-]{0,39}$/.test(project ?? '')) throw new Error('invalid meeting ticket project');
  const tickets = [];
  let total = 0;
  do {
    const page = await hub(`/api/meetings/tickets?project=${project}&limit=200&offset=${tickets.length}`);
    if (!Array.isArray(page?.items) || !Number.isSafeInteger(page.total) || page.total < 0 ||
        (page.total > tickets.length && page.items.length === 0)) {
      throw new Error('invalid meeting ticket catalog page');
    }
    tickets.push(...page.items.map(({ legacy_id, summary }) => ({ legacy_id, summary })));
    total = page.total;
  } while (tickets.length < total);
  return tickets.sort((a, b) => a.legacy_id.localeCompare(b.legacy_id));
}

export async function publishMeetings({
  meetings, ticketProject, model, dimensions, embed, secret, fetchImpl = fetch,
  captureForRevision = teamsCaptureForRevision,
}) {
  if (!meetings.length) return { published: 0, unchanged: 0, failed: 0 };
  const hub = client(secret, fetchImpl);
  const catalog = await ticketCatalog(hub, ticketProject);
  const catalogRevision = createHash('sha256').update(JSON.stringify(catalog)).digest('hex');
  const options = { model, dimensions, ticketProject, embed, captureForRevision };
  let published = 0;
  let unchanged = 0;
  let failed = 0;
  for (const { series, occurrence, payload } of meetings) {
    try {
      const path = `/api/meetings/${encodeURIComponent(series)}/${encodeURIComponent(occurrence)}`;
      const revision = meetingRevision(payload, options);
      const stored = await hub(path);
      const current = new Map(stored?.properties?.map(({ key, value }) => [key, value]));
      if ((!payload.captures.length && stored?.captures?.length) ||
          (current.get('source_revision') === revision && current.get('ticket_catalog_revision') === catalogRevision)) {
        unchanged += 1;
        continue;
      }
      const document = await enrichMeeting(payload, catalog, { ...options, sourceRevision: revision });
      document.properties.push({ key: 'ticket_catalog_revision', value: catalogRevision });
      await hub(path, document);
      published += 1;
    } catch (error) {
      failed += 1;
      const reason = /^(meeting worker Hub HTTP \d{3}|meeting embeddings HTTP \d{3})$/.exec(error?.message ?? '');
      console.error(JSON.stringify({ event: 'meeting_sync_occurrence_failed', series, occurrence,
        reason: reason?.[0] ?? 'import_failed' }));
    }
  }
  return { published, unchanged, failed };
}

export async function runMeetingSync({ manifest, secret, fetchImpl = fetch, getAccessToken = getGraphAccessToken, now }) {
  const model = manifest.embedding_model;
  const dimensions = manifest.embedding_dimensions ?? 256;
  if (manifest.data_zone !== 'eu') throw new Error('meeting analysis requires an EU deployment');
  const hub = client(secret, fetchImpl);
  const graphOwned = manifest.series === undefined;
  const series = graphOwned ? parseHubMeetingSeries(await hub('/api/meeting-series')) : manifest.series;
  if (!graphOwned) {
    await hub('/api/meeting-series', { items: series.map(({ key, title, readers }) => ({ key, title, readers })) });
  }
  const active = series.filter(({ readers }) => readers.length > 0);
  if (!active.length) return { published: 0, unchanged: 0, failed: 0, unavailable: 0 };

  const graphToken = await getAccessToken({ fetchImpl });
  const { meetings, skipped } = await collectTeamsTranscripts({ ...manifest, series: active },
    { token: graphToken, fetchImpl, now });
  if (graphOwned) {
    const revisions = new Map(active.map(({ key, series_revision }) => [key, series_revision]));
    for (const { series, payload } of meetings) payload.series_revision = revisions.get(series);
  }
  const embed = createEmbeddingClient({ endpoint: manifest.embedding_endpoint, model, dimensions, fetchImpl,
    token: await getAccessToken({ fetchImpl, scope: tokenScope }) });
  const counts = await publishMeetings({ meetings, ticketProject: manifest.ticket_project,
    model, dimensions, embed, secret, fetchImpl });
  return { ...counts, unavailable: skipped.length };
}

async function main() {
  const manifest = await loadMeetingManifest(process.env.MEETING_MANIFEST ?? '/config/meetings.json');
  const secret = (await readFile(process.env.HUB_MEETINGS_SECRET_FILE ?? '/secrets/hub/token', 'utf8')).trim();
  const counts = await runMeetingSync({ manifest, secret });
  console.log(JSON.stringify({ event: 'meeting_sync', ...counts }));
  if (counts.failed) process.exitCode = 1;
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  main().catch((error) => {
    // Error details from external providers may include transcript text or sensitive URLs.
    const message = error instanceof Error ? error.message : '';
    const safe = /^(Invalid meeting series response|meeting worker Hub HTTP \d{3}|meeting embeddings HTTP \d{3}|Graph workload identity token exchange failed \(HTTP \d{3}\)|Microsoft Graph list failed \(HTTP \d{3}\))$/.exec(message);
    console.error(safe?.[0] ?? 'Meeting sync failed; check the declared series, workload identity and Hub configuration.');
    process.exitCode = 1;
  });
}
