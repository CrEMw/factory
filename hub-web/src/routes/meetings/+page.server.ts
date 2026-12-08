import { formActor } from '#lib/server/hub';
import {
  getMeetingJson, meetingListPath, meetingPageOffset, meetingSeriesPath, MEETING_PAGE_SIZE,
  type MeetingPage, type MeetingSeriesPage
} from '#lib/server/meetings';
import type { PageServerLoad } from './$types';

export const load: PageServerLoad = async ({ fetch, locals, url, setHeaders }) => {
  setHeaders({ 'cache-control': 'private, no-store' });
  const series = url.searchParams.get('series') || undefined;
  const ticket = url.searchParams.get('ticket') || undefined;
  const offset = meetingPageOffset(url.searchParams.get('offset'));
  const limit = MEETING_PAGE_SIZE;
  const actor = formActor(locals);
  const emptySeries = { items: [], total: 0 };
  const [result, seriesPage] = await Promise.all([
    getMeetingJson<MeetingPage>(fetch, meetingListPath({ series, ticket, offset, limit }), actor),
    !ticket && offset === 0
      ? getMeetingJson<MeetingSeriesPage>(fetch, meetingSeriesPath({ series, limit: 100 }), actor, emptySeries)
      : emptySeries
  ]);
  return { result, seriesNodes: seriesPage.items, series, ticket, offset, limit };
};
