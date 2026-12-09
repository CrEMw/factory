import { formActor } from '#lib/server/hub';
import { encodeMeetingNodes, getMeetingJson, meetingPath, meetingPageOffset, MEETING_PAGE_SIZE, type Meeting } from '#lib/server/meetings';
import type { PageServerLoad } from './$types';

export const load: PageServerLoad = async ({ fetch, locals, params, url, setHeaders }) => {
  setHeaders({ 'cache-control': 'private, no-store' });
  const showTranscript = url.searchParams.get('transcript') === '1';
  const offset = showTranscript ? meetingPageOffset(url.searchParams.get('segment_offset')) : 0;
  const limit = MEETING_PAGE_SIZE;
  const path = meetingPath(params.series, params.occurrence, showTranscript ? { segment_offset: offset, segment_limit: limit } : undefined);
  const meeting = encodeMeetingNodes(await getMeetingJson<Meeting>(fetch, path, formActor(locals)));
  return { meeting, showTranscript, offset, limit, captureId: url.searchParams.get('capture') };
};
