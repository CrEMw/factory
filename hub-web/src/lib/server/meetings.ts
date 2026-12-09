import { error } from '@sveltejs/kit';
import { t } from '#lib/i18n/index';
import { actorHeaders, hubFetch, missingRoute, type Actor } from '#lib/server/hub';
import { encodeNodeId } from '#lib/server/node-id';

export type MeetingSummary = {
  series: string;
  series_title: string;
  occurrence: string;
  title: string;
  starts_at: string;
  ends_at: string | null;
  source_url: string | null;
};

export type MeetingPage = { items: MeetingSummary[]; total: number };
export type MeetingProperty = { key: string; value: unknown };
export type MeetingSeries = { key: string; title: string; properties: MeetingProperty[] };
export type MeetingSeriesPage = { items: MeetingSeries[]; total: number };
export type MeetingSegment = {
  start_ms: number;
  end_ms: number;
  timeline_start_ms?: number;
  timeline_end_ms?: number;
  capture_id?: string;
  segment_index?: number;
  speaker: string | null;
  text: string;
  properties?: MeetingProperty[];
};
export type MeetingCapture = {
  id: string;
  node_id?: string;
  source: string;
  external_id: string;
  segment_count: number;
  properties?: MeetingProperty[];
  parts?: {
    external_id: string;
    node_id: string;
    segment_offset: number;
    segment_count: number;
    properties: MeetingProperty[];
  }[];
  segments?: MeetingSegment[];
};
export type MeetingLink = {
  code: string;
  legacy_id: string;
  relation: 'discussed_in' | 'raised_in' | 'decided_in' | 'mentioned_in';
  capture_id: string;
  segment_index: number;
};
export type Meeting = MeetingSummary & {
  properties: MeetingProperty[];
  series_properties: MeetingProperty[];
  ticket_links: MeetingLink[];
  ticket_annotations: { code: string; legacy_id: string; properties: MeetingProperty[] }[];
  captures: MeetingCapture[];
};

export const MEETING_PAGE_SIZE = 50;
export const MAX_MEETING_OFFSET = 1_000_000;

export function encodeMeetingNodes(meeting: Meeting): Meeting {
  return {
    ...meeting,
    captures: meeting.captures.map(capture => ({
      ...capture,
      ...(capture.node_id && { node_id: encodeNodeId(capture.node_id) }),
      ...(capture.parts && { parts: capture.parts.map(part => ({ ...part, node_id: encodeNodeId(part.node_id) })) })
    }))
  };
}

function query(params: Record<string, string | number | undefined>): string {
  const search = new URLSearchParams();
  for (const [key, value] of Object.entries(params)) {
    if (value !== undefined && value !== '') search.set(key, String(value));
  }
  return search.size ? `?${search}` : '';
}

export function meetingListPath(params: { series?: string; ticket?: string; offset?: number; limit?: number }): string {
  return `/api/meetings${query(params)}`;
}

export function meetingSeriesPath(params: { series?: string; offset?: number; limit?: number }): string {
  return `/api/meetings/series${query(params)}`;
}

export function meetingPath(
  series: string,
  occurrence: string,
  transcript?: { segment_offset?: number; segment_limit?: number }
): string {
  if ([series, occurrence].some((id) => !id || id === '.' || id === '..')) throw new TypeError('Invalid meeting identifier');
  const path = `/api/meetings/${encodeURIComponent(series)}/${encodeURIComponent(occurrence)}`;
  return transcript ? `${path}${query({ include_transcript: 'true', ...transcript })}` : path;
}

export async function getMeetingJson<T>(
  fetch: typeof globalThis.fetch, path: string, actor: Actor | undefined, fallbackForOldHub?: T
): Promise<T> {
  if (!actor) error(401, t('meetings.signIn'));
  const response = await hubFetch(fetch, path, { headers: actorHeaders(actor) });
  if (!response.ok) {
    if (await missingRoute(response)) {
      if (fallbackForOldHub !== undefined) return fallbackForOldHub;
      error(503, t('tickets.error.rollingOut'));
    }
    if (response.status === 401 || response.status === 403) error(response.status, t('meetings.accessDenied'));
    if (response.status === 404) error(404, t('meetings.notFound'));
    if (response.status === 400) error(400, t('meetings.invalidRequest'));
    error(502, t('meetings.unavailable'));
  }
  return (await response.json()) as T;
}

export function meetingPageOffset(value: string | null): number {
  const offset = Number(value);
  if (!Number.isSafeInteger(offset) || offset < 0 || offset > MAX_MEETING_OFFSET) error(400, t('meetings.invalidRequest'));
  return offset;
}
