import { createHash } from 'node:crypto';

const VERSION = 'meeting-evidence-4';
const hash = (value) => createHash('sha256').update(JSON.stringify(value)).digest('hex');
const property = (key, value) => ({ key, value });
const words = (value) => (value.toLowerCase().match(/[\p{L}\p{N}]+/gu) ?? []).join(' ');
const common = new Set(['and', 'the', 'for', 'with', 'from', 'move', 'fix', 'verify', 'create', 'update', 'enable']);
const stem = (word) => word.length < 6 ? word : word.replace(/(?:ing|er|ed)$/, '').replace(/(.)\1$/, '$1');
const terms = (value) => new Set(words(value.replace(/\b[a-z0-9][a-z0-9.-]*\.(?:com|net|org|dev|io)\b/gi, ''))
  .split(' ').filter((word) => word.length >= 3 && !common.has(word)).map(stem));
const orderedCaptures = (items) => [...items].sort((a, b) =>
  a.source.localeCompare(b.source) || a.external_id.localeCompare(b.external_id));

export function meetingRevision(payload, { model, dimensions, ticketProject }) {
  // Learning when an already imported artifact was created does not invalidate its embeddings.
  const captures = orderedCaptures(payload.captures).map((capture) => {
    if (capture.source !== 'teams') return capture;
    const properties = capture.properties?.filter(({ key }) => key !== 'capture_created_at');
    if (!properties || properties.length === capture.properties.length) return capture;
    if (properties.length) return { ...capture, properties };
    const { properties: _createdAt, ...content } = capture;
    return content;
  });
  const input = [VERSION, model, dimensions, ticketProject, payload.series_title, payload.title,
    payload.starts_at, payload.ends_at ?? null, payload.source_url ?? null,
    [...payload.readers].sort(), captures];
  if (payload.series_revision !== undefined) input.push(payload.series_revision);
  return hash(input);
}

function uniqueTitles(catalog) {
  const byTitle = new Map();
  for (const ticket of catalog) {
    const title = words(ticket.summary);
    if (title.split(' ').length < 3) continue;
    byTitle.set(title, byTitle.has(title) ? null : ticket);
  }
  return [...byTitle].filter(([, ticket]) => ticket).map(([title, ticket]) => [title, ticket, terms(ticket.summary)]);
}

function corroboratedTitle(anchor, nearby, titles) {
  const inAnchor = terms(anchor);
  const inLine = terms(nearby);
  const matches = [];
  for (const [, ticket, titleTerms] of titles) {
    if (![...titleTerms].some((term) => inAnchor.has(term))) continue;
    const shared = [...titleTerms].filter((term) => inLine.has(term)).length;
    const score = shared / titleTerms.size;
    if (shared >= 3 && score >= 0.6) matches.push({ ticket, score });
  }
  matches.sort((a, b) => b.score - a.score);
  return matches.length && (!matches[1] || matches[0].score - matches[1].score >= 0.15) ? matches[0] : null;
}

function meanEmbedding(segments) {
  if (!segments.length) return undefined;
  const sums = new Array(segments[0].embedding.length).fill(0);
  for (const { embedding } of segments) {
    for (let dimension = 0; dimension < sums.length; dimension += 1) {
      sums[dimension] += embedding[dimension];
    }
  }
  return sums.map((sum) => sum / segments.length);
}

export async function enrichMeeting(payload, catalog, { embed, model, dimensions, ticketProject }) {
  const catalogByKey = new Map(catalog.map((ticket) => [ticket.legacy_id.toUpperCase(), ticket]));
  const titles = uniqueTitles(catalog);
  const captures = orderedCaptures(payload.captures).map((capture) => ({
    ...capture, segments: capture.segments.map((segment) => ({ ...segment })),
  }));
  const ticketLinks = new Map();
  const segments = [];
  for (const capture of captures) {
    const generated = [
      property('analyzer_version', VERSION), property('embedding_model', model),
      property('input_sha256', hash(capture.segments)), property('segment_count', capture.segments.length),
    ];
    capture.properties = [...new Map([...(capture.properties ?? []), ...generated].map((row) => [row.key, row])).values()];
    capture.segments.forEach((segment, index) => {
      const evidence = { explicit: new Set(), title: new Set() };
      for (const key of segment.text.toUpperCase().match(/\b[A-Z][A-Z0-9]+-\d+\b/g) ?? []) {
        const ticket = catalogByKey.get(key);
        if (ticket) evidence.explicit.add(ticket.legacy_id);
      }
      const line = ` ${words(segment.text)} `;
      for (const [title, ticket] of titles) {
        if (line.includes(` ${title} `) && !evidence.explicit.has(ticket.legacy_id)) {
          evidence.title.add(ticket.legacy_id);
        }
      }
      // One caption is often a clause fragment, so use adjacent captions as context, anchored to this cue.
      const nearby = capture.segments.filter((cue) => Math.abs(cue.start_ms - segment.start_ms) <= 15000)
        .map((cue) => cue.text).join(' ');
      const corroboration = !evidence.explicit.size && !evidence.title.size ?
        corroboratedTitle(segment.text, nearby, titles) : null;
      if (corroboration) evidence.title.add(corroboration.ticket.legacy_id);
      for (const [kind, keys] of Object.entries(evidence)) {
        for (const key of keys) {
          if (ticketLinks.has(key) && kind === 'title') continue;
          if (ticketLinks.get(key)?.relation === 'discussed_in') continue;
          ticketLinks.set(key, {
            legacy_id: key, relation: kind === 'explicit' ? 'discussed_in' : 'mentioned_in',
            capture_id: capture.external_id, segment_index: index,
          });
        }
      }
      segment.properties = [
        property('analyzer_version', VERSION),
        property('input_sha256', hash([segment.start_ms, segment.end_ms, segment.speaker, segment.text])),
        property('decision_language', /\b(agreed|decided|approved)\b/i.test(segment.text)),
        property('ticket_key_present', evidence.explicit.size > 0),
        ...(corroboration ? [property('title_term_coverage', corroboration.score)] : []),
      ];
      segments.push(segment);
    });
  }

  const tickets = [...ticketLinks.keys()].map((key) => catalogByKey.get(key.toUpperCase()));
  const occurrenceText = [payload.title, ...segments.map((segment) => segment.text)].join('\n').slice(0, 10000);
  const inputs = [payload.series_title, occurrenceText, ...segments.map((s) => s.text),
    ...tickets.map((ticket) => `${ticket.legacy_id} ${ticket.summary}`)];
  const vectors = await embed(inputs);
  if (vectors.length !== inputs.length) throw new Error('incomplete meeting embedding batch');
  segments.forEach((segment, index) => { segment.embedding = vectors[index + 2]; });
  for (const capture of captures) capture.embedding = meanEmbedding(capture.segments);
  return {
    ...payload, captures, ticket_links: [...ticketLinks.values()],
    embeddings: { series: vectors[0], occurrence: vectors[1] },
    properties: [
      property('analyzer_version', VERSION), property('embedding_model', model),
      property('source_revision', meetingRevision(payload, { model, dimensions, ticketProject })),
      property('has_ticket_discussion', [...ticketLinks.values()].some((link) => link.relation === 'discussed_in')),
      property('transcript_available', segments.length > 0),
    ],
    series_properties: [property('analyzer_version', VERSION), property('embedding_model', model),
      property('input_sha256', hash(payload.series_title)), property('recurring', true)],
    ticket_annotations: tickets.map((ticket, index) => ({
      legacy_id: ticket.legacy_id, embedding: vectors[index + 2 + segments.length],
      properties: [property('analyzer_version', VERSION), property('embedding_model', model),
        property('input_sha256', hash([ticket.legacy_id, ticket.summary])),
        property('has_meeting_evidence', true)],
    })),
  };
}

export function createEmbeddingClient({ endpoint, model, dimensions = 256, token, fetchImpl = fetch }) {
  const origin = new URL(endpoint);
  if (origin.protocol !== 'https:' || origin.username || origin.password || origin.port ||
      !/^[a-z0-9-]+\.(openai\.azure\.com|cognitiveservices\.azure\.com|services\.ai\.azure\.com)$/.test(origin.hostname) ||
      origin.pathname !== '/' || origin.search || origin.hash || !model || !token ||
      !Number.isInteger(dimensions) || dimensions < 1 || dimensions > 1024) {
    throw new Error('invalid meeting embedding configuration');
  }
  const url = new URL('/openai/v1/embeddings', origin);
  return async (texts) => {
    const vectors = [];
    for (let offset = 0; offset < texts.length; offset += 32) {
      const input = texts.slice(offset, offset + 32).map((value) => value.slice(0, 10000));
      const response = await fetchImpl(url, {
        method: 'POST', redirect: 'error', signal: AbortSignal.timeout(60000),
        headers: { authorization: `Bearer ${token}`, 'content-type': 'application/json' },
        body: JSON.stringify({ model, input, dimensions, encoding_format: 'float' }),
      });
      if (!response.ok) throw new Error(`meeting embeddings HTTP ${response.status}`);
      const result = await response.json();
      const batch = [...(result.data ?? [])].sort((a, b) => a.index - b.index);
      if (batch.length !== input.length || batch.some((item, index) => item.index !== index ||
          !Array.isArray(item.embedding) || item.embedding.length !== dimensions ||
          !item.embedding.every(Number.isFinite))) {
        throw new Error('invalid meeting embeddings');
      }
      vectors.push(...batch.map((item) => item.embedding));
    }
    return vectors;
  };
}
