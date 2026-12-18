import { error } from '@sveltejs/kit';
import { GraphQLError } from 'graphql';
import { t } from '#lib/i18n/index';
import { createGraphqlContext } from '#lib/server/graphql-hub';
import { meetingPath, encodeMeetingNodes } from '#lib/server/meetings';
import { isFresh } from '#lib/server/hub';
import type { Meeting, MeetingPage, MeetingSeriesPage } from '#lib/server/meetings';
import { decodeNodeId, encodeNodeId } from '#lib/server/node-id';

// The unscoped browser client predates the Datalog API. Keep its explicit
// access check out of the public GraphQL executor.
async function browserReader(fetchImpl: typeof fetch, locals: App.Locals) {
  if (!locals.user) error(401, t('meetings.signIn'));
  const { request } = createGraphqlContext({
    userId: locals.user.id, actorKind: 'human', fresh: isFresh(locals.sessionCreatedAt), fetchImpl
  });
  async function get<T>(path: string, fallbackForOldHub?: T): Promise<T> {
    try {
      const value = await request('GET', path);
      if (value == null) throw new Error('Empty response');
      return value as T;
    } catch (failure) {
      if (!(failure instanceof GraphQLError)) error(502, t('meetings.unavailable'));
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
  }
  if ((await get<{ scoped?: boolean }>('/api/ontology')).scoped) error(403, t('meetings.accessDenied'));
  return get;
}

export async function loadBrowserMeetings(
  fetchImpl: typeof fetch, locals: App.Locals,
  { series, ticket, offset, limit }: { series?: string; ticket?: string; offset: number; limit: number }
) {
  const showSeries = !ticket && offset === 0;
  const get = await browserReader(fetchImpl, locals);
  const params = new URLSearchParams({ offset: String(offset), limit: String(limit) });
  if (series) params.set('series', series);
  if (ticket) params.set('ticket', ticket);
  const result = await get<MeetingPage>(`/api/meetings?${params}`);
  const filters = new URLSearchParams({ limit: '100' });
  if (series) filters.set('series', series);
  const seriesNodes = showSeries
    ? (await get<MeetingSeriesPage>(`/api/meetings/series?${filters}`, { items: [], total: 0 })).items
    : [];
  return { result, seriesNodes };
}

export async function loadBrowserMeeting(
  fetchImpl: typeof fetch, locals: App.Locals, series: string, occurrence: string,
  transcript?: { offset: number; limit: number }
): Promise<Meeting> {
  if ([series, occurrence].some(id => !id || id === '.' || id === '..')) error(400, t('meetings.invalidRequest'));
  const get = await browserReader(fetchImpl, locals);
  const path = meetingPath(series, occurrence, transcript && {
    segment_offset: transcript.offset, segment_limit: transcript.limit
  });
  const meeting = await get<Meeting>(path);
  if (!transcript) for (const capture of meeting.captures) delete capture.segments;
  return encodeMeetingNodes(meeting);
}

export function canonicalCaptureId(meeting: Meeting, capture: string | null): string | null {
  if (!capture || meeting.captures.some(({ id }) => id === capture)) return capture;
  try {
    return encodeNodeId(decodeNodeId(capture, false));
  } catch {
    return capture;
  }
}
