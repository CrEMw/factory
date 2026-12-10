import type { FormattedExecutionResult } from 'graphql';
import { actorHeaders, hubFetch, type Actor, type Claim } from '#lib/server/hub';
import type { GraphqlInput, GraphqlOperation } from '#lib/server/graphql-transport';

type Options = {
  userId: string;
  actorKind: 'human' | 'agent';
  clientId?: string;
  fresh?: boolean;
  claim?: Claim;
  expected?: GraphqlOperation;
  accept?: string;
  signal?: AbortSignal;
  fetchImpl?: typeof fetch;
};

const SSE = 'text/event-stream';
const browserHeaders = { 'cache-control': 'private, no-store' };

function failure(message = 'GraphQL operation failed', status?: number): FormattedExecutionResult {
  return { errors: [{ message, ...(status !== undefined && { extensions: { httpStatus: status } }) }] };
}

export async function forwardRustGraphql(input: GraphqlInput | string, {
  userId, actorKind, clientId, fresh, claim, expected, accept = 'application/json', signal, fetchImpl = fetch
}: Options): Promise<Response> {
  if (!userId) return Response.json(failure('Hub sign-in is required', 401), { status: 401, headers: browserHeaders });
  const actor: Actor = actorKind === 'agent'
    ? { kind: 'agent', id: `user:${userId}`, meta: { client: clientId || undefined, claim } }
    : { kind: 'human', id: `user:${userId}`, fresh };
  let upstream: Response;
  try {
    upstream = await hubFetch((url, init) => fetchImpl(url, { ...init, redirect: 'error' }), '/api/graphql', {
      method: 'POST', signal,
      headers: {
        ...actorHeaders(actor), accept, 'content-type': 'application/json',
        ...(expected && { 'x-hub-graphql-operation': expected })
      },
      body: typeof input === 'string' ? input : JSON.stringify(input)
    });
  } catch {
    return Response.json(failure(undefined, 502), { status: 502, headers: browserHeaders });
  }
  const media = upstream.headers.get('content-type')?.split(';', 1)[0].trim().toLowerCase();
  if (upstream.ok && upstream.body && (media === SSE || media === 'application/json' || media === 'application/graphql-response+json')) {
    return new Response(upstream.body, { status: upstream.status, headers: { ...browserHeaders, 'content-type': media } });
  }
  await upstream.body?.cancel().catch(() => undefined);
  // Do not forward ingress or internal server error bodies and headers to a client.
  const status = upstream.status >= 400 && upstream.status <= 599 ? upstream.status : 502;
  return Response.json(failure(`Hub request failed (${status})`, status), { status, headers: browserHeaders });
}

function isGraphqlResult(value: unknown): value is FormattedExecutionResult {
  return !!value && typeof value === 'object' && ('data' in value || 'errors' in value);
}

async function* graphEvents(body: ReadableStream<Uint8Array>, signal?: AbortSignal): AsyncIterable<FormattedExecutionResult> {
  const reader = body.getReader();
  const decoder = new TextDecoder();
  const cancel = () => reader.cancel().catch(() => undefined);
  const abort = () => { void cancel(); };
  signal?.addEventListener('abort', abort, { once: true });
  let pending = '';
  try {
    while (!signal?.aborted) {
      const { value, done } = await reader.read();
      if (done || signal?.aborted) return;
      pending += decoder.decode(value, { stream: true });
      let end: RegExpExecArray | null;
      while ((end = /\r?\n\r?\n/.exec(pending))) {
        const frame = pending.slice(0, end.index);
        pending = pending.slice(end.index + end[0].length);
        let event: string | undefined;
        const data = [];
        for (const line of frame.split(/\r?\n/)) {
          if (line.startsWith('event:')) event = line.slice(6).replace(/^ /, '');
          if (line.startsWith('data:')) data.push(line.slice(5).replace(/^ /, ''));
        }
        if (event === 'complete' || signal?.aborted) return;
        if (event !== 'next') continue;
        const result: unknown = JSON.parse(data.join('\n'));
        if (!isGraphqlResult(result)) {
          yield failure();
          return;
        }
        yield result;
      }
    }
  } catch {
    if (!signal?.aborted) yield failure();
  } finally {
    signal?.removeEventListener('abort', abort);
    await cancel();
    reader.releaseLock();
  }
}

export async function executeRustGraphql(input: GraphqlInput, options: Options):
  Promise<FormattedExecutionResult | AsyncIterable<FormattedExecutionResult>> {
  const result = await forwardRustGraphql(input, { accept: `${SSE}, application/json`, ...options });
  if (result.body && result.headers.get('content-type') === SSE) return graphEvents(result.body, options.signal);
  try {
    const data: unknown = await result.json();
    if (isGraphqlResult(data)) return data;
  } catch {
    // Transport failures are reported without upstream details.
  }
  return failure();
}
