// The tickets of the current filter as a file: GET /export?format=csv|md and the parameters of the ticket list.
import { error } from '@sveltejs/kit';
import type { RequestHandler } from './$types';
import { formActor, getJson, type TicketItem, type TicketPage } from '#lib/server/hub';
import { exportTickets } from '#lib/server/ticket-export';
import { ticketFilters, ticketQuery } from '#lib/server/ticket-filters';

const PAGE = 500;
const TYPES = { csv: 'text/csv', md: 'text/markdown' } as const;

export const GET: RequestHandler = async ({ fetch, url, locals }) => {
  const format = url.searchParams.get('format') ?? '';
  if (format !== 'csv' && format !== 'md') error(400, 'format: csv or md');
  const f = ticketFilters(url.searchParams);
  const scope: Record<string, string> = f.ready ? { ready: 'true', status: 'open' } : { status: f.status };
  // By code: a ticket created meanwhile moves the pages, so a row that came twice is kept once.
  const items = new Map<string, TicketItem>();
  for (let offset = 0, total = 1; offset < total; offset += PAGE) {
    const page = await getJson<TicketPage>(fetch, `/api/ticket-page?${ticketQuery(f, { ...scope, sort: 'seq', limit: PAGE, offset })}`, formActor(locals));
    total = page.total;
    for (const item of page.items) items.set(item.code, item);
  }
  return new Response(exportTickets([...items.values()], format), {
    headers: { 'content-type': `${TYPES[format]}; charset=utf-8`, 'content-disposition': `attachment; filename="tickets.${format}"`, 'cache-control': 'no-store' }
  });
};
