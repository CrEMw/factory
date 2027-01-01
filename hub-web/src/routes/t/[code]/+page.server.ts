import { fail } from '@sveltejs/kit';
import type { Actions, PageServerLoad } from './$types';
import {
  formActor,
  formText,
  getJson,
  getOptionalJson,
  missingRoute,
  refused,
  sendJson,
  type Component,
  type Discussion,
  type HistoryRow,
  type Person,
  type ProjectCount,
  type Ticket,
  type TicketLinks
} from '#lib/server/hub';
import { renderMarkdown } from '#lib/server/markdown';
import { textVersion } from '#lib/server/text-diff';
import { encodeNodeId, parseEdgeId } from '#lib/server/node-id';
import { changeProgram, parseValues, readOwnFields, shownValues } from '#lib/server/own-fields';
import { parseEstimate, parseWsjf } from '#lib/plan/forms';
import type { TicketPlanFields } from '#lib/plan/types';
import { parseTags } from '#lib/tags';
import { t } from '#lib/i18n/index';

export const load: PageServerLoad = async ({ fetch, params, locals }) => {
  const actor = formActor(locals);
  const code = encodeURIComponent(params.code);
  const [ticket, projects, got, people, components, planGot, historyGot, discussionGot] = await Promise.all([
    getJson<Ticket>(fetch, `/api/tickets/${code}`, actor),
    getJson<ProjectCount[]>(fetch, '/api/projects', actor),
    // Links are optional: hub without the graph yet (rollout) or a graph failure does not break the ticket page.
    getOptionalJson<TicketLinks>(fetch, `/api/tickets/${code}/links`, actor),
    // People and components likewise: without them only the assignee and components form is missing.
    getOptionalJson<Person[]>(fetch, '/api/people', actor),
    getOptionalJson<Component[]>(fetch, '/api/components', actor),
    // Current estimate and WSJF for the forms; without them the forms are empty.
    getOptionalJson<TicketPlanFields>(fetch, `/api/tickets/${code}/plan`, actor),
    // Write history: optional too (a hub before it, or a database without its column).
    getOptionalJson<HistoryRow[]>(fetch, `/api/tickets/${code}/history`, actor),
    getOptionalJson<Discussion>(fetch, `/api/tickets/${code}/comments`, actor)
  ]);
  const links = typeof got === 'string' ? null : got;
  const own = await readOwnFields(fetch, encodeNodeId(String(ticket.seq)), actor);
  const fields =
    typeof people === 'string' || typeof components === 'string' || ticket.components === undefined
      ? null
      : { people: people.filter((p) => !p.retired || p.handle === ticket.assignee || p.handle === ticket.waiting_for), components: components.filter((c) => !c.retired || ticket.components?.includes(c.slug)) };
  return {
    ticket,
    projects,
    links,
    linksFailed: got === 'failed',
    fields,
    own: own.fields,
    fieldsFailed: people === 'failed' || components === 'failed',
    planFields: typeof planGot === 'string' ? null : planGot,
    history: typeof historyGot === 'string' ? null : historyGot,
    historyFailed: historyGot === 'failed',
    discussion:
      typeof discussionGot === 'string'
        ? null
        : { ...discussionGot, comments: discussionGot.comments.map(({ text, ...c }) => ({ ...c, html: renderMarkdown(text) })) },
    discussionFailed: discussionGot === 'failed',
    html: renderMarkdown(ticket.body),
    textVersion: textVersion(ticket),
    signedIn: !!locals.user
  };
};

// Link from the form: select value "rel:dir". out: this ticket is src (blocks, part of, duplicate), in: the other one is src.
const LINK_KINDS: Record<string, { rel: string; out: boolean }> = {
  'blocks:in': { rel: 'blocks', out: false },
  'blocks:out': { rel: 'blocks', out: true },
  'part_of:out': { rel: 'part_of', out: true },
  'part_of:in': { rel: 'part_of', out: false },
  'relates_to:out': { rel: 'relates_to', out: true },
  'duplicates:out': { rel: 'duplicates', out: true }
};

/** hub answer to an estimate or WSJF: 400 with the validation text, 404 without the ticket, empty 404 before rollout. */
async function planError(res: Response): Promise<string> {
  if (await missingRoute(res)) return t('tickets.error.rollingOut');
  const text = await refused('plan field', res);
  if (res.status === 404) return t('tickets.error.noTicket');
  return `hub: ${res.status} ${text.slice(0, 200)}`;
}

/** hub answer about an edge (link, assignee, component) in human words. */
async function edgeError(res: Response): Promise<string> {
  if (await missingRoute(res)) return t('tickets.error.rollingOut');
  const text = await refused('edge', res);
  try {
    const e = JSON.parse(text) as { error?: string; path?: string[]; kind?: string; key?: string };
    switch (e.error) {
      case 'cycle':
        return t('tickets.error.cycle', { path: (e.path ?? []).join(' → ') });
      case 'single_violation':
        return t('tickets.error.singleViolation');
      case 'exists':
        return t('tickets.error.exists');
      case 'self_link':
        return t('tickets.error.selfLink');
      case 'unknown_node':
        return t('tickets.error.unknownNode', { key: e.key ?? '' });
      case 'confirm_requires_human':
        return t('tickets.error.confirmRequiresHuman');
      case 'close_requires_human':
        return t('tickets.error.closeRequiresHuman');
      case 'closed':
        return t('tickets.error.closed');
      case 'unknown_person':
        return t('tickets.error.unknownPerson', { key: e.key ?? '' });
      case 'unknown_component':
        return t('tickets.error.unknownComponent', { key: e.key ?? '' });
      case 'retired':
        return t('tickets.error.retired', { key: e.key ?? t('tickets.error.node') });
      default:
        return `hub: ${res.status} ${e.error ?? text.slice(0, 200)}`;
    }
  } catch {
    return `hub: ${res.status} ${text.slice(0, 200)}`;
  }
}

export const actions: Actions = {
  // Status, priority and project change in one form; an empty priority clears it.
  update: async ({ request, fetch, params, locals }) => {
    const form = await request.formData();
    const priority = String(form.get('priority') ?? '');
    const status = form.get('status');
    const remaining = status === 'doing' ? String(form.get('remaining_hd') ?? '').trim() : '';
    if (remaining && !/^(?:[1-9][0-9]{0,2}|1000)$/.test(remaining)) {
      return fail(400, { message: t('plan.form.startRemaining') });
    }
    const res = await sendJson(
      fetch,
      'PATCH',
      `/api/tickets/${encodeURIComponent(params.code)}`,
      { status, project: form.get('project'), priority: priority || null,
        // Only what the person changed: the answer may have ended the wait while the page was open.
        ...Object.fromEntries(
          ['due_on', 'waiting_for', 'repeat_every']
            .filter((name) => form.has(name) && form.get(name) !== form.get(`${name}_was`))
            .map((name) => [name, formText(form.get(name)) || null])
        ),
        ...(remaining && { remaining_hd: Number(remaining) }) },
      formActor(locals)
    );
    if (!res.ok) return fail(res.status, { message: await refused('PATCH ticket', res) });
    return { saved: true };
  },

  // Title, text and tags. Refused when they changed since the form was opened: an agent may have added to the text.
  // if_updated_at closes the gap between this check and the write.
  edit: async ({ request, fetch, params, locals }) => {
    const form = await request.formData();
    const edit = {
      summary: formText(form.get('summary')),
      body: formText(form.get('body')),
      tags: formText(form.get('tags')),
      version: formText(form.get('version'))
    };
    const actor = formActor(locals);
    const path = `/api/tickets/${encodeURIComponent(params.code)}`;
    const failed = () => fail(502, { editMessage: t('tickets.edit.failed'), edit });
    const now = await getOptionalJson<Ticket>(fetch, path, actor);
    if (typeof now === 'string') return failed();
    if (textVersion(now) !== edit.version) return fail(409, { editMessage: t('tickets.edit.changed'), edit });
    // Untouched tags stay as they are: one written elsewhere may have a comma.
    const tags = edit.tags === now.tags.join(', ') ? undefined : parseTags(edit.tags);
    const res = await sendJson(
      fetch,
      'PATCH',
      path,
      { summary: edit.summary, body: edit.body, tags, if_updated_at: now.updated_at },
      actor
    ).catch(() => null);
    if (!res) return failed();
    if (res.ok) return { editSaved: true };
    const text = await refused('PATCH ticket text', res);
    return fail(res.status, { editMessage: text.includes('"ticket_changed"') ? t('tickets.edit.changed') : text, edit });
  },

  comment: async ({ request, fetch, params, locals }) => {
    const actor = formActor(locals);
    const text = formText((await request.formData()).get('text'));
    if (!actor) return fail(401, { commentMessage: t('tickets.comments.needSession'), comment: text });
    if (!text.trim()) return fail(400, { commentMessage: t('tickets.comments.empty'), comment: text });
    const res = await sendJson(fetch, 'POST', `/api/tickets/${encodeURIComponent(params.code)}/comments`, { text }, actor).catch(() => null);
    if (!res) return fail(502, { commentMessage: t('tickets.comments.notSent'), comment: text });
    if (!res.ok) return fail(res.status, { commentMessage: await refused('POST comment', res), comment: text });
    return { commented: true };
  },

  withdraw: async ({ request, fetch, params, locals }) => {
    const id = formText((await request.formData()).get('id'));
    if (!/^\d{1,18}$/.test(id)) return fail(400, { commentMessage: 'id' });
    const path = `/api/tickets/${encodeURIComponent(params.code)}/comments/${id}`;
    const res = await sendJson(fetch, 'DELETE', path, {}, formActor(locals)).catch(() => null);
    if (!res) return fail(502, { commentMessage: t('tickets.comments.notWithdrawn') });
    if (!res.ok) return fail(res.status, { commentMessage: await refused('DELETE comment', res) });
    return { withdrawn: true };
  },

  // Assignee and components: the whole component set from the checkboxes, an empty assignee clears it.
  // Like a status edit, without a session it goes as service:hub-web; an assignee set by a person is cleared only by a person.
  fields: async ({ request, fetch, params, locals }) => {
    const form = await request.formData();
    const assignee = String(form.get('assignee') ?? '').trim();
    const components = form
      .getAll('component')
      .map((c) => String(c).trim())
      .filter(Boolean);
    const res = await sendJson(
      fetch,
      'POST',
      `/api/tickets/${encodeURIComponent(params.code)}/fields`,
      { assignee: assignee || null, components },
      formActor(locals)
    );
    if (!res.ok) return fail(res.status, { fieldsMessage: await edgeError(res) });
    return { fieldsSaved: true };
  },

  // Fields that the installation declared. The form sends what it showed, and only the difference is written, as one program.
  own: async ({ request, fetch, params, locals }) => {
    const form = await request.formData();
    const actor = formActor(locals);
    const ticket = await getJson<Ticket>(fetch, `/api/tickets/${encodeURIComponent(params.code)}`, actor);
    const id = encodeNodeId(String(ticket.seq));
    const { circle, fields } = await readOwnFields(fetch, id, actor);
    const changes: string[] = [];
    for (const field of fields.filter((f) => form.has(f.name))) {
      const was = shownValues(formText(form.get(`${field.name}_was`)));
      const text = formText(form.get(field.name)).replaceAll('\r\n', '\n');
      if (text === was?.join('\n')) continue;
      const now = parseValues(field, text);
      // One value a line cannot show a value that has lines itself.
      if (!was || !now || (!field.one && was.some((value) => String(value).includes('\n')))) return fail(400, { ownMessage: t('tickets.own.badValue', { name: field.name }) });
      changes.push(changeProgram(field, id, circle, was, now));
    }
    const program = changes.filter(Boolean).join('\n');
    if (program) {
      const res = await sendJson(fetch, 'POST', '/api/datalog/write', { program }, actor);
      if (!res.ok) return fail(res.status, { ownMessage: res.status === 409 ? t('tickets.own.changed') : await refused('own fields', res) });
      await res.body?.cancel();
    }
    return { ownSaved: true };
  },

  link: async ({ request, fetch, params, locals }) => {
    const actor = formActor(locals);
    if (!actor) return fail(401, { linkMessage: t('tickets.error.needSession') });
    const form = await request.formData();
    const kind = LINK_KINDS[String(form.get('kind') ?? '')];
    const other = String(form.get('other') ?? '').trim().toLowerCase();
    if (!kind || !/^[0-9a-z]{1,20}$/.test(other)) return fail(400, { linkMessage: t('tickets.error.needKindCode') });
    const self = { kind: 'ticket', key: params.code };
    const that = { kind: 'ticket', key: other };
    const res = await sendJson(
      fetch,
      'POST',
      '/api/edges',
      { src: kind.out ? self : that, rel: kind.rel, dst: kind.out ? that : self },
      actor
    );
    if (!res.ok) return fail(res.status, { linkMessage: await edgeError(res) });
    return { linked: true };
  },

  confirm: async ({ request, fetch, locals }) => {
    const actor = formActor(locals);
    if (!actor) return fail(401, { linkMessage: t('tickets.error.needSession') });
    const id = parseEdgeId((await request.formData()).get('id'));
    if (!id) return fail(400, { linkMessage: t('tickets.error.noLinkId') });
    const res = await sendJson(fetch, 'POST', `/api/edges/${id}/confirm`, {}, actor);
    if (!res.ok) return fail(res.status, { linkMessage: await edgeError(res) });
    return { linked: true };
  },

  close: async ({ request, fetch, locals }) => {
    const actor = formActor(locals);
    if (!actor) return fail(401, { linkMessage: t('tickets.error.needSession') });
    const form = await request.formData();
    const id = parseEdgeId(form.get('id'));
    const reason = String(form.get('reason') ?? '');
    if (!id || !['removed', 'rejected'].includes(reason)) {
      return fail(400, { linkMessage: t('tickets.error.needIdReason') });
    }
    const res = await sendJson(fetch, 'POST', `/api/edges/${id}/close`, { reason }, actor);
    if (!res.ok) return fail(res.status, { linkMessage: await edgeError(res) });
    return { linked: true };
  },

  // Estimate and WSJF: a whole new row version, validated as in plan.rs and mcp.ts (lib/plan/forms.ts).
  estimate: async ({ request, fetch, params, locals }) => {
    const actor = formActor(locals);
    if (!actor) return fail(401, { estimateMessage: t('tickets.error.needSessionPlan') });
    const parsed = parseEstimate(await request.formData());
    if (!parsed.ok) return fail(400, { estimateMessage: parsed.error });
    const res = await sendJson(fetch, 'PUT', `/api/tickets/${encodeURIComponent(params.code)}/estimate`, parsed.body, actor);
    if (!res.ok) return fail(res.status, { estimateMessage: await planError(res) });
    return { estimateSaved: true };
  },

  wsjf: async ({ request, fetch, params, locals }) => {
    const actor = formActor(locals);
    if (!actor) return fail(401, { wsjfMessage: t('tickets.error.needSessionPlan') });
    const parsed = parseWsjf(await request.formData());
    if (!parsed.ok) return fail(400, { wsjfMessage: parsed.error });
    const res = await sendJson(fetch, 'PUT', `/api/tickets/${encodeURIComponent(params.code)}/wsjf`, parsed.body, actor);
    if (!res.ok) return fail(res.status, { wsjfMessage: await planError(res) });
    const out = (await res.json()) as { wsjf: number | null };
    return { wsjfSaved: true, wsjfValue: out.wsjf };
  }
};
