// Ticket history (GET /api/tickets/{code}/history) for the ticket page: rows of one write grouped into an event, and a
// change in words.
import { t } from '#lib/i18n/index';
import type { HistoryRow } from '#lib/server/hub';

export type HistoryEvent = { at: string; actor: string; actor_kind: string; meta: HistoryRow['meta']; rows: HistoryRow[] };

/** Rows newest first into events: neighbours with the same time and actor are one write (one transaction). */
export function groupHistory(rows: HistoryRow[]): HistoryEvent[] {
  const events: HistoryEvent[] = [];
  for (const r of rows) {
    const last = events.at(-1);
    if (last && last.at === r.at && last.actor === r.actor) last.rows.push(r);
    else events.push({ at: r.at, actor: r.actor, actor_kind: r.actor_kind, meta: r.meta, rows: [r] });
  }
  return events;
}

const value = (v: unknown): string =>
  v === null || v === undefined ? '—' : typeof v === 'string' ? v : Array.isArray(v) ? v.join(', ') || '—' : JSON.stringify(v);

/** A person by handle, any other actor by its ID. */
export const authorText = (author: string): string => (author.includes(':') ? author : `@${author}`);

/** One change: `field: old → new`; the text only as changed (the journal keeps its md5); a link by its rel. */
export function changeText(r: HistoryRow): string {
  if (r.field === 'created') return t('tickets.history.created');
  if (r.field === 'body') return t('tickets.history.bodyChanged');
  if (r.field === 'comment') return t(r.new === null ? 'tickets.history.commentWithdrawn' : 'tickets.history.commented');
  if (r.field.startsWith('edge:')) {
    const e = (r.new ?? {}) as { src?: string; dst?: string; state?: string; close_reason?: string | null };
    return `${t('tickets.history.link', { rel: r.field.slice(5) })}: ${e.src} → ${e.dst}, ${e.close_reason ?? e.state}`;
  }
  if (r.field === 'estimate' || r.field === 'wsjf') return `${r.field}: ${value(r.new)}`;
  return `${r.field}: ${value(r.old)} → ${value(r.new)}`;
}
