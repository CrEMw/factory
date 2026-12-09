import { canonicalCaptureId, loadBrowserMeeting } from '#lib/server/browser-meetings';
import { meetingPageOffset, MEETING_PAGE_SIZE } from '#lib/server/meetings';
import type { PageServerLoad } from './$types';

export const load: PageServerLoad = async ({ fetch, locals, params, url, setHeaders }) => {
  setHeaders({ 'cache-control': 'private, no-store' });
  const showTranscript = url.searchParams.get('transcript') === '1';
  const offset = showTranscript ? meetingPageOffset(url.searchParams.get('segment_offset')) : 0;
  const limit = MEETING_PAGE_SIZE;
  const meeting = await loadBrowserMeeting(fetch, locals, params.series, params.occurrence, showTranscript ? { offset, limit } : undefined);
  const captureId = canonicalCaptureId(meeting, url.searchParams.get('capture'));
  return { meeting, showTranscript, offset, limit, captureId };
};
