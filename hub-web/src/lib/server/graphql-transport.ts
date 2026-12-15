import {
  execute, getOperationAST, GraphQLError, Kind, parse, subscribe, validate,
  type DocumentNode, type ExecutionResult, type SelectionSetNode
} from 'graphql';
import { createYoga, type Plugin } from 'graphql-yoga';
import { createGraphqlContext, DATALOG_ENDPOINT, loadOntology, type GraphqlContext } from '#lib/server/graphql-hub';
import { createGraphqlSchema, graphqlReadOnly } from '#lib/server/graphql-schema';

export const MAX_GRAPHQL_QUERY_LENGTH = 32_000;
export const MAX_GRAPHQL_BODY_BYTES = 2 * 1024 * 1024;
const MAX_DEPTH = 16;
const MAX_FIELDS = 512;
const NO_CACHE = 'private, no-store';
const MAX_STREAM_MS = 60_000;

export type GraphqlOperation = 'query' | 'mutation' | 'subscription';
export type GraphqlInput = { query?: string; operationName?: string; variables?: Record<string, unknown> };
export type GraphqlResult = ExecutionResult | AsyncIterable<ExecutionResult>;

export function isEventStream(result: GraphqlResult): result is AsyncIterable<ExecutionResult> {
  return Symbol.asyncIterator in result;
}

// Compute each fragment once so repeated spreads cannot expand the document into an unbounded walk.
function checkSelectionBudget(document: DocumentNode, root: SelectionSetNode) {
  const fragments = new Map(document.definitions.flatMap((definition) =>
    definition.kind === Kind.FRAGMENT_DEFINITION ? [[definition.name.value, definition.selectionSet] as const] : []));
  const active = new Set<string>();
  const measured = new Map<string, { depth: number; count: number }>();
  function measure(set?: SelectionSetNode) {
    let depth = 0;
    let count = 0;
    for (const selection of set?.selections ?? []) {
      if (selection.kind === Kind.FIELD) {
        const inner = measure(selection.selectionSet);
        depth = Math.max(depth, 1 + inner.depth);
        count += 1 + inner.count;
      } else {
        const inner = selection.kind === Kind.INLINE_FRAGMENT ? measure(selection.selectionSet) : fragment(selection.name.value);
        depth = Math.max(depth, inner.depth);
        count += inner.count;
      }
      if (depth > MAX_DEPTH) throw new GraphQLError(`GraphQL operation exceeds depth ${MAX_DEPTH}`);
      if (count > MAX_FIELDS) throw new GraphQLError(`GraphQL operation exceeds ${MAX_FIELDS} field selections`);
    }
    return { depth, count };
  }
  function fragment(name: string) {
    const known = measured.get(name);
    if (known) return known;
    if (active.has(name)) throw new GraphQLError('GraphQL fragment cycle');
    active.add(name);
    const cost = measure(fragments.get(name));
    active.delete(name);
    measured.set(name, cost);
    return cost;
  }
  measure(root);
}

function publicError(error: unknown): GraphQLError {
  return error instanceof GraphQLError && (!error.originalError || error.originalError instanceof GraphQLError)
    ? error : new GraphQLError('GraphQL operation failed');
}

function maskResult(result: ExecutionResult): ExecutionResult {
  return result.errors?.length ? { ...result, errors: result.errors.map(publicError) } : result;
}

async function* maskEvents(stream: AsyncIterable<ExecutionResult>) {
  try {
    for await (const event of stream) yield maskResult(event);
  } catch (error) {
    yield { errors: [publicError(error)] };
  }
}

// Hub already formats public GraphQL errors, including the field path and query locations.
function datalogResult(value: unknown): ExecutionResult {
  if (!value || typeof value !== 'object' ||
      (!('data' in value) && !('errors' in value)) ||
      ('errors' in value && (!Array.isArray(value.errors) || !value.errors.length ||
        value.errors.some((issue) => typeof issue?.message !== 'string')))) {
    throw new Error('Invalid Hub GraphQL response');
  }
  return value as ExecutionResult;
}

async function* datalogEvents(body: ReadableStream<Uint8Array>): AsyncIterable<ExecutionResult> {
  const decoder = new TextDecoder('utf-8', { fatal: true });
  let pending = '';
  try {
    for await (const chunk of body) {
      const lines = (pending + decoder.decode(chunk, { stream: true })).split('\n');
      pending = lines.pop()!;
      for (const line of lines) {
        if (line.trim()) yield datalogResult(JSON.parse(line));
      }
      if (pending.length > MAX_GRAPHQL_BODY_BYTES) throw new Error('Unterminated Hub event');
    }
    pending += decoder.decode();
    if (pending.trim()) yield datalogResult(JSON.parse(pending));
  } catch (error) {
    yield { errors: [publicError(error)] };
  }
}

export async function executeGraphql(
  input: GraphqlInput, context: GraphqlContext, expected?: GraphqlOperation
): Promise<GraphqlResult> {
  try {
    if (typeof input.query !== 'string' || !input.query.length || input.query.length > MAX_GRAPHQL_QUERY_LENGTH) {
      throw new GraphQLError(`GraphQL query must contain 1 to ${MAX_GRAPHQL_QUERY_LENGTH} characters`);
    }
    const document = parse(input.query, { maxTokens: 4000 });
    const operation = getOperationAST(document, input.operationName);
    if (!operation) throw new GraphQLError('Select a GraphQL operation with operationName');
    if (expected && operation.operation !== expected) throw new GraphQLError(`This tool requires a ${expected} operation`);
    checkSelectionBudget(document, operation.selectionSet);

    const routes = operation.directives?.filter((directive) => directive.name.value === 'datalog');
    if (operation.operation === 'mutation' && (routes?.length || graphqlReadOnly())) {
      throw new GraphQLError('GraphQL is read-only here. Use write_datalog for native writes.');
    }
    if (routes?.length) {
      const [route] = routes;
      if (routes.length !== 1 || route.arguments?.length || !route.loc) {
        throw new GraphQLError('Use @datalog once on the operation, without arguments');
      }
      // Blank only the selected AST directive. Preserve source positions for Hub diagnostics.
      const { start, end } = route.loc;
      const query = input.query.slice(0, start) + input.query.slice(start, end).replace(/[^\r\n]/g, ' ') +
        input.query.slice(end);
      const reply = await context.request('POST', DATALOG_ENDPOINT, {
        operation: operation.operation, request: { query, operationName: input.operationName, variables: input.variables }
      });
      if (!(reply instanceof Response)) return datalogResult(reply);
      if (operation.operation !== 'subscription' || !reply.body) {
        await reply.body?.cancel();
        throw new Error('Unexpected Hub GraphQL stream');
      }
      return datalogEvents(reply.body);
    }

    const schema = createGraphqlSchema(await loadOntology(context));
    const errors = validate(schema, document);
    if (errors.length) return { errors };
    const args = { schema, document, contextValue: context, variableValues: input.variables, operationName: input.operationName };
    const result = await (operation.operation === 'subscription' ? subscribe(args) : execute(args));
    return isEventStream(result) ? maskEvents(result) : maskResult(result);
  } catch (error) {
    return { errors: [publicError(error)] };
  }
}

// Yoga negotiates HTTP and SSE; both transports use the same schema and execution path above.
const hubExecution: Plugin<{}, { hub: GraphqlContext }> = {
  onParams({ setParamsHandler }) {
    setParamsHandler(({ params, context }) => executeGraphql(params, context.hub));
  }
};
const yoga = createYoga<{ hub: GraphqlContext }>({
  graphqlEndpoint: '/api/graphql',
  cors: false,
  graphiql: false,
  landingPage: false,
  multipart: false,
  plugins: [hubExecution]
});

async function boundedBody(request: Request) {
  if (Number(request.headers.get('content-length')) > MAX_GRAPHQL_BODY_BYTES) return null;
  if (!request.body) return new Uint8Array();
  const reader = request.body.getReader();
  const chunks: Uint8Array[] = [];
  let length = 0;
  try {
    for (;;) {
      const { value, done } = await reader.read();
      if (done) break;
      length += value.length;
      if (length > MAX_GRAPHQL_BODY_BYTES) {
        void reader.cancel().catch(() => {});
        return null;
      }
      chunks.push(value);
    }
  } finally {
    reader.releaseLock();
  }
  const body = new Uint8Array(length);
  let offset = 0;
  for (const chunk of chunks) {
    body.set(chunk, offset);
    offset += chunk.length;
  }
  return body;
}

function httpError(status: number, message: string, extra?: Record<string, string>) {
  return Response.json({ errors: [{ message }] }, { status, headers: { 'cache-control': NO_CACHE, ...extra } });
}

export async function handleGraphqlHttp(request: Request, { userId, origin }: { userId?: string; origin: string }): Promise<Response> {
  if (request.method !== 'POST') return httpError(405, 'GraphQL requires POST', { allow: 'POST' });
  if (!userId) return httpError(401, 'Hub sign-in is required');
  if (request.headers.get('origin') !== origin) return httpError(403, 'GraphQL requires a same-origin request');
  if (request.headers.get('content-type')?.split(';')[0].trim().toLowerCase() !== 'application/json') {
    return httpError(415, 'GraphQL requires application/json');
  }
  const body = await boundedBody(request);
  if (!body) return httpError(413, 'GraphQL request body is too large');

  const controller = new AbortController();
  // Reconnect through the normal authentication path when the short stream lease ends.
  const signal = AbortSignal.any([request.signal, controller.signal, AbortSignal.timeout(MAX_STREAM_MS)]);
  const forwarded = new Request(request.url, { method: 'POST', headers: request.headers, body, signal });
  const response = await yoga.fetch(forwarded, { hub: createGraphqlContext({ userId, signal, actorKind: 'human' }) });
  const headers = new Headers(response.headers);
  headers.set('cache-control', NO_CACHE);
  if (!response.body || !headers.get('content-type')?.startsWith('text/event-stream')) {
    return new Response(response.body, { status: response.status, headers });
  }

  const reader = response.body.getReader();
  const stream = new ReadableStream<Uint8Array>({
    async pull(out) {
      const { value, done } = await reader.read();
      if (done) out.close();
      else out.enqueue(value);
    },
    async cancel(reason) {
      controller.abort(reason);
      await reader.cancel(reason);
    }
  });
  return new Response(stream, { status: response.status, headers });
}
