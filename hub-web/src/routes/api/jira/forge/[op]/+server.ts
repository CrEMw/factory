// Forge Remote calls of the tracker sync (services/hub/src/tracker.rs): POST /api/jira/forge/events (product events) and
// /api/jira/forge/tick (scheduled trigger). Public path like the mailbox: no session; hub checks the Forge Invocation
// Token and answers 401 without a valid one. The raw body and the two Forge headers go through; the FIT moves from
// authorization (which carries the hub caller secret) to x-forge-invocation-token. Neither token is logged.
import { hubFetch } from '#lib/server/hub';
import type { RequestHandler } from './$types';

const OPS = new Set(['events', 'tick']);

export const POST: RequestHandler = async ({ params, request, fetch }) => {
  if (!OPS.has(params.op)) return new Response(null, { status: 404 });
  const fit = (request.headers.get('authorization') ?? '').replace(/^Bearer\s+/i, '');
  const headers: Record<string, string> = { 'content-type': 'application/json', 'x-forge-invocation-token': fit };
  const token = request.headers.get('x-forge-oauth-system');
  if (token) headers['x-forge-oauth-system'] = token;
  const res = await hubFetch(fetch, `/api/jira/${params.op}`, { method: 'POST', headers, body: await request.text() });
  if (res.status >= 500) console.error(`hub jira ${params.op}: ${res.status}`);
  return new Response(null, { status: res.status });
};
