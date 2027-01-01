import { fail, redirect } from '@sveltejs/kit';
import type { Actions, PageServerLoad } from './$types';
import {
  getJson,
  getOptionalJson,
  PRIORITIES,
  refused,
  formActor,
  formText,
  sendJson,
  STATUSES,
  type Component,
  type Person,
  type ProjectCount,
  type TicketItem,
  type TicketPage,
  type TicketRow,
  type Ticket,
  type TicketStats,
  type TicketWeek
} from '#lib/server/hub';
import { isMonth, monthDays } from '#lib/month';
import { removeProgram, savedViews, saveProgram } from '#lib/server/saved-views';
import { ticketFilters, ticketQuery } from '#lib/server/ticket-filters';
import { parseTags } from '#lib/tags';
import { t } from '#lib/i18n/index';

const VIEWS = ['board', 'prio', 'list', 'month'] as const;
type View = (typeof VIEWS)[number];
const PAGE = 100;
/** The board shows only the latest closed tickets: otherwise the done column is almost the whole archive. */
const DONE_ON_BOARD = 20;
const ACTIVE_CAP = 500;
/** A ticket with this tag is a template: the form for a new ticket offers it. */
const TEMPLATE = 'template';

// View and filters live in the URL: ?view=board|prio|list|month, ?project, ?status (list), ?priority,
// ?tag, ?q, ?assignee (handle or none), ?component (slug), ?ready, ?waiting, ?holder, ?overdue, ?quiet (days), ?sort, ?offset. hub filters and counts, the page gets only what is shown.
// The month view has ?month (YYYY-MM). ?new=<code> fills the form for a new ticket from this one.
// ?t=<code> is the old Roadmap link to a ticket.
export const load: PageServerLoad = async ({ fetch, url, locals }) => {
  const actor = formActor(locals);
  const sp = url.searchParams;
  const legacy = sp.get('t')?.trim();
  if (legacy) redirect(308, `/t/${encodeURIComponent(legacy)}`);
  const view: View = VIEWS.find((v) => v === sp.get('view')) ?? 'board';
  const f = ticketFilters(sp);
  const page = (extra: Record<string, string | number>) => getJson<TicketPage>(fetch, `/api/ticket-page?${ticketQuery(f, extra)}`, actor);
  // Ready means open: the other columns keep their tickets, the lists show only what can be started.
  const ready: Record<string, string> = f.ready ? { ready: 'true', status: 'open' } : {};
  const statsQuery = ticketQuery(f);
  statsQuery.delete('priority');

  const columns =
    view === 'board'
      ? await Promise.all([
          page({ status: 'open', sort: 'prio', limit: ACTIVE_CAP, ...ready }),
          page({ status: 'doing', sort: 'prio', limit: ACTIVE_CAP }),
          page({ status: 'done', sort: 'updated', limit: DONE_ON_BOARD })
        ])
      : null;
  const asked = sp.get('month') ?? '';
  const month = isMonth(asked) ? asked : new Date().toLocaleDateString('sv').slice(0, 7);
  const days = monthDays(month);
  const from = sp.get('new')?.trim();
  const [list, stats, projects, people, components, saved, templates, draft, weeks] = await Promise.all([
    view === 'board'
      ? null
      : view === 'prio'
        ? page({ status: f.status, sort: 'prio', limit: ACTIVE_CAP, ...ready })
        : view === 'month'
          ? page({ status: f.status, sort: 'prio', limit: ACTIVE_CAP, due_from: days.first, due_to: days.last, ...ready })
        : page({ status: f.status, sort: f.sort, limit: PAGE, offset: f.offset, ...ready }),
    getJson<TicketStats>(fetch, `/api/ticket-stats?${statsQuery}`, actor),
    getJson<ProjectCount[]>(fetch, '/api/projects', actor),
    // Assignee and component filters: the page works without them (hub rollout, failure).
    getOptionalJson<Person[]>(fetch, '/api/people', actor),
    getOptionalJson<Component[]>(fetch, '/api/components', actor),
    savedViews(fetch, actor),
    getOptionalJson<TicketPage>(fetch, `/api/ticket-page?tag=${TEMPLATE}&status=all&limit=${PAGE}`, actor),
    from ? getOptionalJson<Ticket>(fetch, `/api/tickets/${encodeURIComponent(from)}`, actor) : null,
    view === 'month' ? getOptionalJson<TicketWeek[]>(fetch, `/api/ticket-weeks?${new URLSearchParams(f.project ? { project: f.project } : {})}`, actor) : null
  ]);
  return {
    view,
    filters: f,
    pageSize: PAGE,
    cap: ACTIVE_CAP,
    board: columns && { open: columns[0], doing: columns[1], done: columns[2] },
    list,
    stats,
    projects,
    saved,
    templates: typeof templates === 'string' ? [] : templates.items.map(({ code, summary }) => ({ code, summary })),
    draft:
      draft && typeof draft !== 'string'
        ? { code: draft.code, project: draft.project, priority: draft.priority, summary: draft.summary, body: draft.body, tags: draft.tags.filter((tag) => tag !== TEMPLATE) }
        : null,
    month: view === 'month' ? { month, ...days, stats: typeof weeks === 'string' ? null : weeks } : null,
    people: typeof people === 'string' ? [] : people.filter((p) => !p.retired),
    components: typeof components === 'string' ? [] : components.filter((c) => !c.retired)
  };
};

async function writeView(fetch: typeof globalThis.fetch, locals: App.Locals, program: string, done: { viewSaved?: boolean }) {
  const res = await sendJson(fetch, 'POST', '/api/datalog/write', { program }, formActor(locals));
  if (!res.ok) return fail(res.status, { message: await refused('POST /api/datalog/write', res) });
  await res.body?.cancel();
  return done;
}

export const actions: Actions = {
  create: async ({ request, fetch, locals }) => {
    const form = await request.formData();
    const priority = String(form.get('priority') ?? '');
    const res = await sendJson(fetch, 'POST', '/api/tickets', {
      project: form.get('project'),
      summary: form.get('summary'),
      body: formText(form.get('body')),
      priority: priority || null,
      tags: parseTags(formText(form.get('tags')))
    }, formActor(locals));
    if (!res.ok) return fail(res.status, { message: await refused('POST /api/tickets', res), create: true });
    const ticket = (await res.json()) as TicketRow;
    redirect(303, `/t/${encodeURIComponent(ticket.code)}`);
  },
  // A saved view is a fact of its author, or of a circle when the form names one.
  saveView: async ({ request, fetch, url, locals }) => {
    const form = await request.formData();
    const program = saveProgram(formText(form.get('name')), url.search, formText(form.get('circle')));
    if (!program) return fail(400, { message: t('tickets.views.need') });
    return writeView(fetch, locals, program, { viewSaved: true });
  },
  removeView: async ({ request, fetch, locals }) => {
    const form = await request.formData();
    const [name, query, circle] = ['name', 'query', 'circle'].map((key) => formText(form.get(key)));
    return writeView(fetch, locals, removeProgram({ name, query, circle }), {});
  },
  // Status change from the board (drag and drop) and from the list (dropdown).
  status: async ({ request, fetch, locals }) => {
    const form = await request.formData();
    const code = String(form.get('code') ?? '');
    const status = String(form.get('status') ?? '');
    if (!code || !STATUSES.some((s) => s === status)) return fail(400, { message: t('tickets.index.needCodeStatus') });
    const res = await sendJson(fetch, 'PATCH', `/api/tickets/${encodeURIComponent(code)}`, { status }, formActor(locals));
    if (!res.ok) return fail(res.status, { message: await refused(`PATCH /api/tickets/${code}`, res) });
    return { moved: code };
  },
  // The same change for the ticked tickets of the list. Each is a write of its own: one refusal does not undo the rest.
  bulk: async ({ request, fetch, locals }) => {
    const form = await request.formData();
    const codes = [...new Set(form.getAll('code').map(String))].filter(Boolean);
    const [status, priority, project] = ['status', 'priority', 'project'].map((name) => String(form.get(name) ?? '').trim());
    const change = { ...(status && { status }), ...(priority && { priority: priority === 'none' ? null : priority }), ...(project && { project }) };
    const known = (!status || STATUSES.some((s) => s === status)) && (!priority || priority === 'none' || PRIORITIES.some((p) => p === priority));
    if (!codes.length || codes.length > PAGE || !Object.keys(change).length || !known) return fail(400, { message: t('tickets.bulk.need') });
    const refusedCodes: string[] = [];
    for (const code of codes) {
      const res = await sendJson(fetch, 'PATCH', `/api/tickets/${encodeURIComponent(code)}`, change, formActor(locals)).catch(() => null);
      if (res?.ok) await res.body?.cancel();
      else {
        if (res) await refused(`PATCH /api/tickets/${code}`, res);
        refusedCodes.push(code);
      }
    }
    if (refusedCodes.length) return fail(409, { message: t('tickets.bulk.refused', { done: codes.length - refusedCodes.length, codes: refusedCodes.join(', ') }), refused: refusedCodes });
    return { changed: codes.length };
  }
};
