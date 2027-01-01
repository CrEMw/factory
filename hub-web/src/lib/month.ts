// A month as weeks that start on Monday. Days are YYYY-MM-DD and have no time zone.
const DAY = 86_400_000;
const iso = (ms: number) => new Date(ms).toISOString().slice(0, 10);

export const isMonth = (month: string): boolean => /^(?!0000)\d{4}-(0[1-9]|1[0-2])$/.test(month);

export function monthDays(month: string): { first: string; last: string; before: string; after: string; weeks: string[][] } {
  const [year, index] = [Number(month.slice(0, 4)), Number(month.slice(5)) - 1];
  const start = Date.UTC(year, index, 1);
  const end = Date.UTC(year, index + 1, 0);
  const weeks: string[][] = [];
  for (let day = start - ((new Date(start).getUTCDay() + 6) % 7) * DAY; day <= end; day += 7 * DAY) {
    weeks.push(Array.from({ length: 7 }, (_, n) => iso(day + n * DAY)));
  }
  return { first: iso(start), last: iso(end), before: iso(start - DAY).slice(0, 7), after: iso(end + DAY).slice(0, 7), weeks };
}
