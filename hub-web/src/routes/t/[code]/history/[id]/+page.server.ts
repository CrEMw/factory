// One change of the text of a ticket: what was removed and added, and the way back to the text before it.
import { error, fail, redirect } from '@sveltejs/kit';
import type { Actions, PageServerLoad } from './$types';
import { formActor, formText, getJson, getOptionalJson, refused, sendJson, type TextChange, type Ticket } from '#lib/server/hub';
import { textDiff, textVersion } from '#lib/server/text-diff';
import { t } from '#lib/i18n/index';

const paths = ({ code, id }: { code: string; id: string }) => {
  if (!/^\d{1,18}$/.test(id)) error(404);
  const ticket = `/api/tickets/${encodeURIComponent(code)}`;
  return { ticket, change: `${ticket}/history/${id}` };
};

export const load: PageServerLoad = async ({ fetch, params, locals }) => {
  const actor = formActor(locals);
  const path = paths(params);
  const [ticket, change] = await Promise.all([getJson<Ticket>(fetch, path.ticket, actor), getJson<TextChange>(fetch, path.change, actor)]);
  const { at, author, before, after } = change;
  return {
    code: ticket.code,
    summary: ticket.summary,
    version: textVersion(ticket),
    at,
    author,
    before: after === null ? before : null,
    diff: after === null ? [] : textDiff(before, after),
    restorable: ticket.body !== before
  };
};

export const actions: Actions = {
  // The text comes from the hub again, not from the form. Refused when the texts of the ticket are no longer the ones that
  // were on the page; if_updated_at closes the gap between this check and the write.
  default: async ({ request, fetch, params, locals }) => {
    const actor = formActor(locals);
    const path = paths(params);
    const [form, now, change] = await Promise.all([
      request.formData(),
      getOptionalJson<Ticket>(fetch, path.ticket, actor),
      getOptionalJson<TextChange>(fetch, path.change, actor)
    ]);
    const failed = () => fail(502, { message: t('tickets.version.failed') });
    if (typeof now === 'string' || typeof change === 'string') return failed();
    if (textVersion(now) !== formText(form.get('version'))) return fail(409, { message: t('tickets.version.changed') });
    const res = await sendJson(fetch, 'PATCH', path.ticket, { body: change.before, if_updated_at: now.updated_at }, actor).catch(() => null);
    if (!res) return failed();
    if (!res.ok) {
      const text = await refused('PATCH ticket text', res);
      return fail(res.status, { message: text.includes('"ticket_changed"') ? t('tickets.version.changed') : text });
    }
    redirect(303, `/t/${encodeURIComponent(params.code)}`);
  }
};
