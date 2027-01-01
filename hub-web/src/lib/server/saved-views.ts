// Saved selections of the ticket list: facts hub_view(Name, Query). One without a circle belongs to its author.
import { datalogString } from '#lib/server/datalog-text';
import { refused, sendJson, type Actor } from '#lib/server/hub';

export type SavedView = { name: string; query: string; circle: string };
export type SavedViews = { views: SavedView[]; circles: { id: string; name: string }[] };

/** What a selection keeps: not the page, the month or the draft that were open. */
const KEPT = ['view', 'project', 'status', 'priority', 'tag', 'q', 'assignee', 'component', 'ready', 'waiting', 'holder', 'overdue', 'quiet', 'sort'];
const NAME_MAX = 60;

const VIEWS = `shared(N,Q) :- hub_view(N,Q)@_.
v(N,Q,C) :- hub_view(N,Q)@C.
v(N,Q,"") :- hub_view(N,Q), not shared(N,Q).
?- v(N,Q,C).`;
const CIRCLES = `c(C) :- hub_ticket_circle(_,C).
n(C,N) :- c(C), hub_name(C,N).
n(C,C) :- c(C), not hub_name(C,_).
?- n(C,N).`;

export function keptQuery(search: string): string {
  const from = new URLSearchParams(search);
  const kept = new URLSearchParams();
  for (const name of KEPT) if (from.get(name)) kept.set(name, from.get(name)!);
  return kept.toString();
}

const literal = (name: string, query: string, circle: string) =>
  `hub_view(${datalogString(name)}, ${datalogString(query)})${circle && `@${datalogString(circle)}`}.`;

const validName = (name: string) => name.length > 0 && name.length <= NAME_MAX;

export function saveProgram(name: string, search: string, circle: string): string | null {
  return validName(name.trim()) ? literal(name.trim(), keptQuery(search), circle) : null;
}

export const removeProgram = ({ name, query, circle }: SavedView): string => `retract ${literal(name, query, circle)}`;

/** hub_name has the name and the key of a circle. The name is the one that does not look like a key. */
export function namedCircles(rows: string[][]): SavedViews['circles'] {
  const isName = ([, name]: string[]) => Number(!/^[a-z0-9_-]+$/.test(name));
  return [...new Map([...rows].sort((a, b) => isName(a) - isName(b)) as [string, string][])].map(([id, name]) => ({ id, name }));
}

/** The list works without them: an older hub does not know hub_view. */
export async function savedViews(fetch: typeof globalThis.fetch, actor?: Actor): Promise<SavedViews> {
  const read = async (program: string): Promise<string[][]> => {
    const res = await sendJson(fetch, 'POST', '/api/datalog/read', { program }, actor).catch(() => null);
    if (!res?.ok) {
      if (res) await refused('POST /api/datalog/read', res);
      return [];
    }
    return ((await res.json()) as { rows: string[][] }).rows;
  };
  const [views, circles] = await Promise.all([read(VIEWS), read(CIRCLES)]);
  return { views: views.map(([name, query, circle]) => ({ name, query, circle })), circles: namedCircles(circles) };
}
