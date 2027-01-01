// Filters of the ticket list in the URL and their query for /api/ticket-page: shared by the board and the export.
const NAMES = ['project', 'priority', 'tag', 'q', 'assignee', 'component', 'waiting', 'holder', 'overdue', 'quiet'] as const;

export type TicketFilters = Record<(typeof NAMES)[number] | 'status' | 'sort', string> & { ready: boolean; offset: number };

export function ticketFilters(sp: URLSearchParams): TicketFilters {
  const text = (name: string) => sp.get(name)?.trim() ?? '';
  const names = Object.fromEntries(NAMES.map((name) => [name, text(name)])) as Record<(typeof NAMES)[number], string>;
  return { ...names, status: text('status') || 'open,doing', sort: text('sort'), ready: text('ready') === 'true', offset: Math.max(0, Number(sp.get('offset')) || 0) };
}

/** Query of one page. `ready` is not here: it means open tickets only, so the caller decides where it applies. */
export function ticketQuery(f: TicketFilters, extra: Record<string, string | number> = {}): URLSearchParams {
  const query = new URLSearchParams();
  for (const [name, value] of Object.entries({ ...Object.fromEntries(NAMES.map((name) => [name, f[name]])), ...extra })) {
    if (value !== '') query.set(name, String(value));
  }
  return query;
}
