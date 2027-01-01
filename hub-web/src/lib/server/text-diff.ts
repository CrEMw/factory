import { createHash } from 'node:crypto';
import { diff } from 'node:util';
import type { Ticket } from '#lib/server/hub';

/** What the edit form changes, as a version: a parallel change of the status or the assignee is no conflict. */
export const textVersion = ({ summary, body, tags }: Pick<Ticket, 'summary' | 'body' | 'tags'>) =>
  createHash('sha256').update(JSON.stringify([summary, body, tags])).digest('hex');

/** Unchanged lines shown around a change. */
const CONTEXT = 3;
/** The comparison is quadratic in the lines that differ. A longer pair is shown as one text replaced by the other. */
const MAX_LINES = 4000;

export type DiffLine = { kind: 'same' | 'del' | 'ins' | 'gap'; text: string };

/** Line changes from one text to another; a run of unchanged lines away from every change is one gap. */
export function textDiff(before: string, after: string): DiffLine[] {
  const [a, b] = [before.split('\n'), after.split('\n')];
  const all: DiffLine[] =
    a.length + b.length > MAX_LINES
      ? [...a.map((text): DiffLine => ({ kind: 'del', text })), ...b.map((text): DiffLine => ({ kind: 'ins', text }))]
      : diff(a, b).map(([side, text]) => ({ kind: side === 0 ? 'same' : side > 0 ? 'del' : 'ins', text }));
  const near = new Set<number>();
  all.forEach((line, i) => {
    if (line.kind !== 'same') for (let j = i - CONTEXT; j <= i + CONTEXT; j++) near.add(j);
  });
  return all.flatMap((line, i) => (near.has(i) ? [line] : i === 0 || near.has(i - 1) ? [{ kind: 'gap', text: '' }] : []));
}
