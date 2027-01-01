import { hubName } from '#lib/server/auth';
import { formActor, getOptionalJson, type Inbox } from '#lib/server/hub';
import { locale } from '#lib/server/locale';
import type { LayoutServerLoad } from './$types';

// Hub name for the header and titles (step 2.8) and UI locale (step 2.9): from server env, so one image serves any
// installation. The root layout sets the client locale from `locale`.
// The number of unread notifications is counted again on each page: reading the path makes this load depend on it.
export const load: LayoutServerLoad = async ({ fetch, locals, url }) => {
  const inbox = locals.user && url.pathname ? await getOptionalJson<Inbox>(fetch, '/api/notifications?limit=0', formActor(locals)) : null;
  return { hubName, locale, unread: inbox === null || typeof inbox === 'string' ? null : inbox.unread };
};
