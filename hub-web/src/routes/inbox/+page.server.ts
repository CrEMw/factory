// What the signed-in person should know: /api/notifications. Opening an entry marks it as read.
import { error, fail, redirect } from '@sveltejs/kit';
import type { Actions, PageServerLoad } from './$types';
import { formActor, formText, getOptionalJson, refused, sendJson, type Inbox } from '#lib/server/hub';
import { t } from '#lib/i18n/index';

export const load: PageServerLoad = async ({ fetch, locals }) => {
  const actor = formActor(locals);
  const inbox = actor ? await getOptionalJson<Inbox>(fetch, '/api/notifications', actor) : null;
  // An error status, so that the reload in the background skips a turn instead of emptying the list.
  if (inbox === 'failed') error(502, t('tickets.inbox.failed'));
  return { signedIn: !!actor, inbox: typeof inbox === 'string' ? null : inbox };
};

export const actions: Actions = {
  // ids: one entry, or all that were on the page. What came later stays new.
  read: async ({ request, fetch, locals }) => {
    const form = await request.formData();
    const ids = formText(form.get('ids')).split(',').map(Number);
    if (!ids.every((id) => Number.isSafeInteger(id) && id > 0)) return fail(400, { message: t('tickets.inbox.notRead') });
    const res = await sendJson(fetch, 'POST', '/api/notifications/read', { ids }, formActor(locals)).catch(() => null);
    if (res && !res.ok) await refused('POST notifications', res);
    // The ticket opens even when the mark failed: the entry only stays new.
    const code = formText(form.get('code'));
    if (code) redirect(303, `/t/${encodeURIComponent(code)}`);
    if (!res?.ok) return fail(res?.status ?? 502, { message: t('tickets.inbox.notRead') });
  }
};
