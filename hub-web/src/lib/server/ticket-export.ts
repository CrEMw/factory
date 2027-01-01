// Tickets as a file. The rows come from /api/ticket-page for the signed-in person, so the file has what the page shows.
import type { TicketItem } from '#lib/server/hub';

const COLUMNS = ['code', 'project', 'summary', 'status', 'priority', 'tags', 'assignee', 'holder', 'waiting_for', 'due_on', 'blockers', 'updated_at'] as const;

const text = (value: unknown): string => (Array.isArray(value) ? value.join(', ') : String(value ?? ''));

/** RFC 4180. A cell that a spreadsheet would run as a formula starts with an apostrophe (OWASP, CSV Injection). */
const csvCell = (value: unknown): string => `"${text(value).replace(/^(?=[=+\-@\t\r\n\uff1d\uff0b\uff0d\uff20])/, "'").replaceAll('"', '""')}"`;

const mdCell = (value: unknown): string => text(value).replace(/[\\|<>[\]`*_]/g, '\\$&').replace(/\s+/g, ' ');

export function exportTickets(items: TicketItem[], format: 'csv' | 'md'): string {
  const rows = items.map((item) => COLUMNS.map((column) => item[column]));
  // The byte order mark tells Excel that the file is UTF-8.
  if (format === 'csv') return `\ufeff${[[...COLUMNS], ...rows].map((row) => row.map(csvCell).join(',')).join('\r\n')}\r\n`;
  return [COLUMNS.join(' | '), COLUMNS.map(() => '---').join(' | '), ...rows.map((row) => row.map(mdCell).join(' | '))].map((row) => `| ${row} |\n`).join('');
}
