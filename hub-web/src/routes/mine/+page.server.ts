// What needs the signed-in person: tickets that wait for their answer, tickets that they or their agents hold, and
// tickets assigned to them. Person: the login binding on /people, else the email of the session (personFor).
import type { PageServerLoad } from './$types';
import { error } from '@sveltejs/kit';
import { formActor, getJson, getOptionalJson, type Person, type TicketPage } from '#lib/server/hub';
import { t } from '#lib/i18n/index';
import { listLogins } from '#lib/server/logins';
import { personFor } from '#lib/plan/person';

const LIMIT = 100;
const LISTS = [
  ['waiting', {}],
  ['holder', { status: 'doing' }],
  ['assignee', { status: 'open,doing' }]
] as const;

export const load: PageServerLoad = async ({ fetch, locals }) => {
  const actor = formActor(locals);
  const [people, logins] = await Promise.all([getOptionalJson<Person[]>(fetch, '/api/people', actor), locals.user ? listLogins(fetch, actor, locals.user.id) : []]);
  const login = typeof logins === 'string' ? undefined : logins.find((l) => l.user_id === locals.user?.id);
  const person = personFor(locals.user, typeof people === 'string' ? [] : people, login?.handle ?? null);
  // An error status, so that the reload in the background skips a turn instead of emptying the lists.
  if (!person && (people === 'failed' || logins === 'failed')) error(502, t('tickets.mine.failed'));
  const lists = person
    ? await Promise.all(
        LISTS.map(async ([by, extra]) => {
          const query = new URLSearchParams({ [by]: person, sort: 'prio', limit: String(LIMIT), ...extra });
          return { by, query: { [by]: person, ...extra }, page: await getJson<TicketPage>(fetch, `/api/ticket-page?${query}`, actor) };
        })
      )
    : [];
  return { person, lists };
};
