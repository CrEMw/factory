import { formActor } from '#lib/server/hub';
import { getMeetingJson, meetingListPath, meetingPageOffset, MEETING_PAGE_SIZE, type MeetingPage } from '#lib/server/meetings';
import type { PageServerLoad } from './$types';

export const load: PageServerLoad = async ({ fetch, locals, url, setHeaders }) => {
  setHeaders({ 'cache-control': 'private, no-store' });
  const series = url.searchParams.get('series') || undefined;
  const ticket = url.searchParams.get('ticket') || undefined;
  const offset = meetingPageOffset(url.searchParams.get('offset'));
  const limit = MEETING_PAGE_SIZE;
  const result = await getMeetingJson<MeetingPage>(fetch, meetingListPath({ series, ticket, offset, limit }), formActor(locals));
  return { result, series, ticket, offset, limit };
};
