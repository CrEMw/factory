import { error } from '@sveltejs/kit';
import { GraphQLError, type ExecutionResult } from 'graphql';
import { t } from '#lib/i18n/index';
import { createGraphqlContext } from '#lib/server/graphql-hub';
import { executeGraphql, isEventStream, type GraphqlInput } from '#lib/server/graphql-transport';
import { isFresh } from '#lib/server/hub';
import type { Meeting, MeetingPage, MeetingSeriesPage } from '#lib/server/meetings';
import { decodeNodeId, encodeNodeId } from '#lib/server/node-id';

const meetingSummary = `
  series series_title: seriesTitle occurrence title starts_at: startsAt ends_at: endsAt source_url: sourceUrl
`;
const meetingList = `query BrowserMeetings($series: String, $ticket: String, $offset: Int!, $limit: Int!, $showSeries: Boolean!) {
  meetings: graphView(input: { meetings: { series: $series, ticket: $ticket, offset: $offset, limit: $limit } }) {
    meetings { total items { ${meetingSummary} } }
  }
  series: graphView(input: { meetingSeries: { series: $series, limit: 100 } }) @include(if: $showSeries) {
    meetingSeries { items { key title properties { key value } } }
  }
}`;

const meetingDetail = `query BrowserMeeting($series: String!, $occurrence: String!, $includeTranscript: Boolean!,
  $segmentOffset: Int, $segmentLimit: Int) {
  meeting: graphView(input: { meeting: {
    series: $series, occurrence: $occurrence, includeTranscript: $includeTranscript,
    segmentOffset: $segmentOffset, segmentLimit: $segmentLimit
  } }) {
    meeting {
      ${meetingSummary}
      properties { key value }
      series_properties: seriesProperties { key value }
      ticket_links: ticketLinks { code legacy_id: legacyId relation capture_id: captureId segment_index: segmentIndex }
      ticket_annotations: ticketAnnotations { code legacy_id: legacyId properties { key value } }
      captures {
        id node_id: nodeId external_id: externalId source segment_count: segmentCount properties { key value }
        parts {
          node_id: nodeId external_id: externalId segment_count: segmentCount segment_offset: segmentOffset
          properties { key value }
        }
        segments @include(if: $includeTranscript) {
          start_ms: startMs end_ms: endMs timeline_start_ms: timelineStartMs timeline_end_ms: timelineEndMs
          capture_id: captureId segment_index: segmentIndex speaker text properties { key value }
        }
      }
    }
  }
}`;

async function browserQuery(fetchImpl: typeof fetch, locals: App.Locals, input: GraphqlInput): Promise<ExecutionResult> {
  if (!locals.user) error(401, t('meetings.signIn'));
  const context = createGraphqlContext({
    userId: locals.user.id, actorKind: 'human', fresh: isFresh(locals.sessionCreatedAt), fetchImpl
  });
  const result = await executeGraphql(input, {
    ...context,
    async request(method, path, body) {
      const value = await context.request(method, path, body);
      if (path === '/api/ontology' && (value as { scoped?: boolean } | null)?.scoped === true) {
        throw new GraphQLError('Use the scoped graph API', { extensions: { httpStatus: 403 } });
      }
      return value;
    }
  }, 'query');
  if (isEventStream(result)) error(502, t('meetings.unavailable'));
  return result;
}

function readField<T>(result: ExecutionResult, alias: string, name: string, fallbackForOldHub?: T): T {
  const failure = result.errors?.find(({ path }) => !path || path[0] === alias);
  if (failure) {
    const { httpStatus, hub } = failure.extensions;
    if (httpStatus === 404 && (hub == null || typeof hub === 'string' && !hub.trim())) {
      if (fallbackForOldHub !== undefined) return fallbackForOldHub;
      error(503, t('tickets.error.rollingOut'));
    }
    if (httpStatus === 401 || httpStatus === 403) error(httpStatus, t('meetings.accessDenied'));
    if (httpStatus === 404) error(404, t('meetings.notFound'));
    if (httpStatus === 400) error(400, t('meetings.invalidRequest'));
    error(502, t('meetings.unavailable'));
  }
  const value = (result.data?.[alias] as Record<string, unknown> | null)?.[name];
  if (value == null) error(502, t('meetings.unavailable'));
  return value as T;
}

export async function loadBrowserMeetings(
  fetchImpl: typeof fetch, locals: App.Locals,
  { series, ticket, offset, limit }: { series?: string; ticket?: string; offset: number; limit: number }
) {
  const showSeries = !ticket && offset === 0;
  const response = await browserQuery(fetchImpl, locals, {
    query: meetingList, variables: { series, ticket, offset, limit, showSeries }
  });
  const result = readField<MeetingPage>(response, 'meetings', 'meetings');
  const seriesNodes = showSeries
    ? readField<MeetingSeriesPage>(response, 'series', 'meetingSeries', { items: [], total: 0 }).items
    : [];
  return { result, seriesNodes };
}

export async function loadBrowserMeeting(
  fetchImpl: typeof fetch, locals: App.Locals, series: string, occurrence: string,
  transcript?: { offset: number; limit: number }
): Promise<Meeting> {
  if ([series, occurrence].some(id => !id || id === '.' || id === '..')) error(400, t('meetings.invalidRequest'));
  const response = await browserQuery(fetchImpl, locals, {
    query: meetingDetail,
    variables: {
      series, occurrence, includeTranscript: !!transcript, segmentOffset: transcript?.offset, segmentLimit: transcript?.limit
    }
  });
  return readField<Meeting>(response, 'meeting', 'meeting');
}

export function canonicalCaptureId(meeting: Meeting, capture: string | null): string | null {
  if (!capture || meeting.captures.some(({ id }) => id === capture)) return capture;
  try {
    return encodeNodeId(decodeNodeId(capture, false));
  } catch {
    return capture;
  }
}
