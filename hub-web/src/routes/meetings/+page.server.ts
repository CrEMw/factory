import { loadBrowserMeetings } from '#lib/server/browser-meetings';
import { meetingPageOffset, MEETING_PAGE_SIZE } from '#lib/server/meetings';
import type { PageServerLoad } from './$types';

export const load: PageServerLoad = async ({ fetch, locals, url, setHeaders }) => {
  setHeaders({ 'cache-control': 'private, no-store' });
  const series = url.searchParams.get('series') || undefined;
  const ticket = url.searchParams.get('ticket') || undefined;
  const offset = meetingPageOffset(url.searchParams.get('offset'));
  const limit = MEETING_PAGE_SIZE;
  const { result, seriesNodes } = await loadBrowserMeetings(fetch, locals, { series, ticket, offset, limit });
  return { result, seriesNodes, series, ticket, offset, limit };
};
