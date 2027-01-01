// Fields that an installation declares for its tickets: decl severity(ticket: hub_node, level: string) one.
// A field is any stored predicate of two places whose first place is named ticket. The page shows the shared values.
import { datalogString } from '#lib/server/datalog-text';
import { DATALOG_ENDPOINT } from '#lib/server/graphql-hub';
import { refused, sendJson, type Actor } from '#lib/server/hub';

const TYPES = ['string', 'number', 'boolean', 'date'] as const;
export type OwnType = (typeof TYPES)[number];
export type OwnField = { name: string; type: OwnType; one: boolean };
export type OwnValue = string | number | boolean;
type Declared = { name: string; declaration: string; rules: string[] };

const DECLARATION = new RegExp(`^(\\w+)\\(ticket: \\w+, \\w+: (${TYPES.join('|')})\\)( one)?$`);

/** hub_ is the namespace of the Hub itself: those fields have their own forms. */
export function ownFields(declared: Declared[]): OwnField[] {
  return declared.flatMap(({ declaration, rules }) => {
    const [, name, type, one] = DECLARATION.exec(declaration) ?? [];
    return name && !name.startsWith('hub_') && !rules.length ? [{ name, type: type as OwnType, one: !!one }] : [];
  });
}

/** The text of a form as values, one a line. Undefined when a line does not have the type. */
export function parseValues(field: OwnField, text: string): OwnValue[] | undefined {
  const lines = [...new Set((field.one ? [text] : text.split(/\r?\n/)).map((line) => line.trim()).filter(Boolean))];
  const values = lines.map((line): OwnValue | undefined => {
    if (field.type === 'number') return Number.isFinite(Number(line)) ? Number(line) : undefined;
    if (field.type === 'boolean') return line === 'true' ? true : line === 'false' ? false : undefined;
    if (field.type === 'date') return /^\d{4}-\d{2}-\d{2}$/.test(line) ? line : undefined;
    return line;
  });
  return values.some((value) => value === undefined) ? undefined : (values as OwnValue[]);
}

/** What the form showed, as it is stored: a withdrawn value must match to the last space. */
export function shownValues(json: string): OwnValue[] | undefined {
  try {
    const values: unknown = JSON.parse(json);
    return Array.isArray(values) && values.every((v) => ['string', 'number', 'boolean'].includes(typeof v)) ? values : undefined;
  } catch {
    return undefined;
  }
}

/** A value that is gone is withdrawn as it was shown, so a change that someone else made meanwhile is a conflict. */
export function changeProgram(field: OwnField, ticket: string, circle: string, was: OwnValue[], now: OwnValue[]): string {
  const fact = (value: OwnValue) =>
    `${field.name}(${datalogString(ticket)}, ${typeof value === 'string' ? datalogString(value) : value})@${datalogString(circle)}.`;
  return [...was.filter((v) => !now.includes(v)).map((v) => `retract ${fact(v)}`), ...now.filter((v) => !was.includes(v)).map(fact)].join('\n');
}

async function post<T>(fetch: typeof globalThis.fetch, path: string, body: unknown, actor?: Actor): Promise<T | null> {
  const res = await sendJson(fetch, 'POST', path, body, actor).catch(() => null);
  if (res?.ok) return (await res.json()) as T;
  if (res) await refused(`POST ${path}`, res);
  return null;
}

const rows = async (fetch: typeof globalThis.fetch, program: string, actor?: Actor) =>
  (await post<{ rows: OwnValue[][] }>(fetch, '/api/datalog/read', { program }, actor))?.rows ?? [];

/** The fields with their values in the circle of the ticket, or nothing: the page works without them. */
export async function readOwnFields(
  fetch: typeof globalThis.fetch,
  ticket: string,
  actor?: Actor
): Promise<{ circle: string; fields: (OwnField & { values: OwnValue[] })[] }> {
  const request = { query: '{ predicates { name declaration rules } }' };
  const catalog = await post<{ data?: { predicates: Declared[] } }>(fetch, DATALOG_ENDPOINT, { operation: 'query', request }, actor);
  const fields = ownFields(catalog?.data?.predicates ?? []);
  if (!fields.length) return { circle: '', fields: [] };
  const id = datalogString(ticket);
  const circle = String((await rows(fetch, `?- hub_ticket_circle(${id}, C).`, actor))[0]?.[0] ?? '');
  if (!circle) return { circle, fields: [] };
  const read = (f: OwnField) => rows(fetch, `?- ${f.name}(${id}, V)@${datalogString(circle)}.`, actor);
  return { circle, fields: await Promise.all(fields.map(async (f) => ({ ...f, values: (await read(f)).map(([value]) => value) }))) };
}
