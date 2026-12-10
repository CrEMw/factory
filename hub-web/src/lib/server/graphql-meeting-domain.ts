import { createHash } from 'node:crypto';
import { GraphQLError } from 'graphql';
import { list, object, required, type DomainField, type DomainOperation } from '#lib/server/graphql-domain';
import { encodeMeetingNodes, meetingPath, type Meeting } from '#lib/server/meetings';
import { decodeNodeId, encodeNodeId } from '#lib/server/node-id';

const property = object('MeetingProperty', { key: required('string'), value: 'json' });
const properties = list(property);
const embedding = list('number');

const cueBody = {
  startMs: { type: 'number', key: 'start_ms', required: true },
  endMs: { type: 'number', key: 'end_ms', required: true },
  speaker: 'string',
  text: required('string'),
  properties
} satisfies Record<string, DomainField>;
const cue = object('MeetingCue', {
  ...cueBody,
  timelineStartMs: { type: 'number', key: 'timeline_start_ms' },
  timelineEndMs: { type: 'number', key: 'timeline_end_ms' },
  captureId: { type: 'string', key: 'capture_id' },
  segmentIndex: { type: 'integer', key: 'segment_index' }
});
const cueInput = object('TranscriptSegment', { ...cueBody, embedding });
const externalId = { type: 'string', key: 'external_id', required: true } as const;
const nodeId = { type: 'id', key: 'node_id', required: true } as const;
const segmentCount = { type: 'integer', key: 'segment_count', required: true } as const;
const capturePart = object('TranscriptPart', {
  nodeId, externalId, segmentCount,
  segmentOffset: { type: 'integer', key: 'segment_offset', required: true },
  properties: required(properties)
});
const capture = object('MeetingTranscript', {
  id: required('string'), nodeId, externalId, source: required('string'), segmentCount,
  properties: required(properties), parts: list(capturePart), segments: list(cue)
});
const captureInput = object('TranscriptSourcePart', {
  source: required('string'), externalId, segments: required(list(cueInput)), properties, embedding
});

const ticketKey = { type: 'string', key: 'legacy_id', required: true } as const;
const ticketCue = {
  legacyId: ticketKey, relation: required('string'),
  segmentIndex: { type: 'integer', key: 'segment_index', required: true }
} satisfies Record<string, DomainField>;
const captureId = { type: 'string', key: 'capture_id', required: true } as const;
const sharedTicketCue = { ...ticketCue, captureId };
const sharedTicketLinkInput = object('SharedMeetingTicketEvidence', sharedTicketCue);
const privateTicketLinkInput = object('PrivateMeetingTicketEvidence', ticketCue);
const ticketLink = object('MeetingTicketLink', { ...sharedTicketCue, code: required('string') });
const ticketAnnotation = object('MeetingTicketAnnotation', {
  code: required('string'), legacyId: ticketKey, properties: required(properties)
});
const ticketAnnotationInput = object('MeetingTicketAnnotation', { legacyId: ticketKey, properties, embedding });
const unmatchedTicket = object('UnmatchedMeetingTicket', { ...sharedTicketCue, startMs: cueBody.startMs });
const unmatchedTickets = { type: list(unmatchedTicket), key: 'unmatched_tickets', required: true };

const summary = {
  series: required('string'), occurrence: required('string'), title: required('string'),
  seriesTitle: { type: 'string', key: 'series_title', required: true },
  startsAt: { type: 'datetime', key: 'starts_at', required: true },
  endsAt: { type: 'datetime', key: 'ends_at' },
  sourceUrl: { type: 'string', key: 'source_url' }
} satisfies Record<string, DomainField>;
const meeting = object('MeetingOccurrence', {
  ...summary, properties: required(properties),
  seriesProperties: { type: properties, key: 'series_properties', required: true },
  captures: required(list(capture)),
  ticketLinks: { type: list(ticketLink), key: 'ticket_links', required: true },
  ticketAnnotations: { type: list(ticketAnnotation), key: 'ticket_annotations', required: true },
  unmatchedTickets
});
const revision = { type: 'integer', key: 'series_revision', required: true } as const;
const seriesItem = object('MeetingSeriesDetails', {
  key: required('string'), title: required('string'), properties: required(properties), seriesRevision: revision
});
const page = { series: 'string', limit: 'integer', offset: 'integer' } as const;
const identity = { series: required('string'), occurrence: required('string') };

function withQuery(path: string, args: Record<string, unknown>): string {
  const search = new URLSearchParams();
  for (const [key, value] of Object.entries(args)) {
    if (value != null) search.set(key, String(value));
  }
  return search.size ? `${path}?${search}` : path;
}

export const meetingViews = {
  meetings: {
    input: object('MeetingListFilter', { ...page, ticket: 'string' }),
    output: object('MeetingSummaryPage', {
      items: required(list(object('MeetingSummary', summary))), total: required('integer')
    }),
    run: (args, { request }) => request('GET', withQuery('/api/meetings', args))
  },
  meetingSeries: {
    input: object('MeetingSeriesFilter', page),
    output: object('MeetingSeriesPage', { items: required(list(seriesItem)), total: required('integer') }),
    run: (args, { request }) => request('GET', withQuery('/api/meetings/series', args))
  },
  meeting: {
    input: object('MeetingOccurrenceFilter', {
      ...identity, includeTranscript: 'boolean', segmentOffset: 'integer', segmentLimit: 'integer'
    }),
    output: meeting,
    async run({ series, occurrence, includeTranscript, segmentOffset, segmentLimit }, { request }) {
      const path = meetingPath(String(series), String(occurrence), includeTranscript === true
        ? { segment_offset: (segmentOffset ?? undefined) as number | undefined,
            segment_limit: (segmentLimit ?? undefined) as number | undefined }
        : undefined);
      return encodeMeetingNodes(await request('GET', path) as Meeting);
    }
  }
} satisfies Record<string, DomainOperation>;

const snapshot = object('MeetingSnapshot', {
  seriesRevision: revision, title: required('string'), startsAt: required('datetime'), endsAt: 'datetime',
  sourceUrl: 'string', captures: required(list(captureInput)), ticketLinks: required(list(sharedTicketLinkInput)),
  ticketAnnotations: list(ticketAnnotationInput), properties,
  embeddings: object('MeetingOccurrenceEmbeddings', { occurrence: embedding })
});
const privateCapture = object('PrivateTranscript', {
  externalId, segments: required(list(cueInput)), properties, embedding, ticketLinks: list(privateTicketLinkInput)
});
const privateEmbedding = object('PrivateTranscriptEmbedding', {
  sourceSha256: {
    type: 'string', required: true, description: 'SHA-256 of the compact JSON array of cue texts in order.'
  },
  embedding: required(embedding)
});

function snapshotBody(input: unknown): unknown {
  if (Array.isArray(input)) return input.map(snapshotBody);
  if (input === null || typeof input !== 'object') return input;
  return Object.fromEntries(Object.entries(input).map(([key, value]) => [
    key.replace(/[A-Z]/g, c => `_${c.toLowerCase()}`), key === 'value' ? value : snapshotBody(value)
  ]));
}

function receipt(value: unknown) {
  const result = value as Record<string, unknown>;
  return { ...result, node_id: encodeNodeId(result.node_id) };
}

export const meetingCommands = {
  importMeeting: {
    input: object('ImportMeeting', {
      series: required('string'),
      iCalUid: { type: 'string', required: true, description: 'The exact calendar iCalUId of this occurrence.' },
      snapshot: required(snapshot)
    }),
    output: object('MeetingImportReceipt', { ...identity, nodeId, unmatchedTickets }),
    description: 'Import a meeting snapshot for a series for which the signed-in user has import permission.',
    async run({ series, iCalUid, snapshot }, { request }) {
      const uid = String(iCalUid);
      if (!uid.trim() || Buffer.byteLength(uid) > 1024) throw new GraphQLError('Invalid iCalUid');
      const path = meetingPath(String(series), createHash('sha256').update(uid).digest('hex'));
      return receipt(await request('PUT', path, snapshotBody(snapshot)));
    }
  },
  importPrivateTranscript: {
    input: object('ImportPrivateTranscript', { ...identity, transcript: required(privateCapture) }),
    output: object('PrivateTranscriptImportReceipt', { ...identity, captureId, nodeId, unmatchedTickets }),
    description: 'Import a private transcript into an existing meeting for the signed-in reader only.',
    async run({ series, occurrence, transcript }, { request }) {
      const path = `${meetingPath(String(series), String(occurrence))}/private-transcripts`;
      return receipt(await request('POST', path, snapshotBody(transcript)));
    }
  },
  setPrivateTranscriptEmbedding: {
    input: object('SetPrivateTranscriptEmbedding', { ...identity, capture: required('id'), vector: required(privateEmbedding) }),
    output: object('PrivateTranscriptEmbeddingReceipt', { nodeId, dimensions: required('integer') }),
    description: 'Attach a capture embedding to your private transcript if its source text still matches.',
    async run({ series, occurrence, capture, vector }, { request }) {
      const path = `${meetingPath(String(series), String(occurrence))}/private-transcripts/${decodeNodeId(capture, false)}/embedding`;
      return receipt(await request('PATCH', path, snapshotBody(vector)));
    }
  }
} satisfies Record<string, DomainOperation>;
