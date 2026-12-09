import { setTimeout as delay } from 'node:timers/promises';
import { GraphQLError } from 'graphql';
import { actorHeaders, hubFetch, parseHubJson, type Actor, type Claim } from '#lib/server/hub';
import { readGraphNode, type GraphChange, type GraphqlContext, type Ontology } from '#lib/server/graphql-schema';

export type { GraphqlContext } from '#lib/server/graphql-schema';

type ContextOptions = {
  userId: string;
  clientId?: string;
  signal?: AbortSignal;
  claim?: Claim;
  actorKind?: 'human' | 'agent';
  fetchImpl?: typeof fetch;
  fresh?: boolean;
};

type ChangePage = { cursor: string; items: Omit<GraphChange, 'readNode'>[] };

export function createGraphqlContext({
  userId, clientId, signal, claim, actorKind = 'agent', fetchImpl = fetch, fresh
}: ContextOptions): GraphqlContext {
  if (!userId) throw new GraphQLError('Hub sign-in is required', { extensions: { code: 'UNAUTHENTICATED' } });
  const actor: Actor = actorKind === 'agent'
    ? { kind: 'agent', id: `user:${userId}`, meta: { client: clientId || undefined, claim } }
    : { kind: 'human', id: `user:${userId}`, fresh };
  let requests = 0;

  const send: GraphqlContext['request'] = async (method, path, body) => {
    const response = await hubFetch(fetchImpl, path, {
      method,
      signal,
      headers: { ...actorHeaders(actor), ...(body === undefined ? {} : { 'content-type': 'application/json' }) },
      body: body === undefined ? undefined : JSON.stringify(body)
    });
    const text = await response.text();
    let data: unknown = text || null;
    if (text && response.headers.get('content-type')?.includes('application/json')) {
      data = parseHubJson(text, path, response.ok);
    }
    if (!response.ok) {
      throw new GraphQLError(`Hub request failed (${response.status})`, {
        extensions: { httpStatus: response.status, ...(response.status < 500 && { hub: data }) }
      });
    }
    return data;
  };
  const request: GraphqlContext['request'] = (method, path, body) => {
    if (++requests > 256) throw new GraphQLError('GraphQL operation exceeds the Hub request budget');
    return send(method, path, body);
  };

  async function* changes(after?: string): AsyncIterable<GraphChange> {
    let cursor = after;
    while (!signal?.aborted) {
      // Recheck the reader's access before admitting each event.
      const params = new URLSearchParams({ limit: '1' });
      if (cursor) params.set('after', cursor);
      let page: ChangePage;
      try {
        page = await send('GET', `/api/graph-events?${params}`) as ChangePage;
      } catch (error) {
        if (signal?.aborted) return;
        throw error;
      }
      cursor = page.cursor;
      for (const event of page.items) {
        if (signal?.aborted) return;
        // Resolve aliases within one event with a single fresh, actor-scoped read.
        let current: ReturnType<typeof readGraphNode> | undefined;
        yield { ...event, readNode: () => current ??= readGraphNode(send, event.nodeId) };
      }
      if (page.items.length === 0) {
        try {
          await delay(1000, undefined, { signal });
        } catch (error) {
          if (signal?.aborted) return;
          throw error;
        }
      }
    }
  }

  return { request, changes, userId };
}

export async function loadOntology(context: GraphqlContext): Promise<Ontology> {
  return await context.request('GET', '/api/ontology') as Ontology;
}
