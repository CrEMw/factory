import assert from 'node:assert/strict';
import { mock, test } from 'node:test';
import { getIntrospectionQuery } from 'graphql';
import { executeGraphql, handleGraphqlHttp, isEventStream, MAX_GRAPHQL_BODY_BYTES } from '#lib/server/graphql-transport';
import { createGraphqlContext, type GraphqlContext } from '#lib/server/graphql-hub';

const origin = 'https://hub.example.com';
const ontology = { node_kinds: [], edge_types: [] };

function post(query: string, headers = new Headers(), signal?: AbortSignal): Request {
  if (!headers.has('origin')) headers.set('origin', origin);
  if (!headers.has('content-type')) headers.set('content-type', 'application/json');
  return new Request(`${origin}/api/graphql`, { method: 'POST', headers, body: JSON.stringify({ query }), signal });
}

test('HTTP GraphQL rejects anonymous, cross-origin and non-JSON requests before calling the Hub', async () => {
  const fetchMock = mock.method(globalThis, 'fetch', async () => { throw new Error('unexpected Hub request'); });
  try {
    assert.equal((await handleGraphqlHttp(post('{ __typename }'), { origin })).status, 401);
    assert.equal((await handleGraphqlHttp(post('{ __typename }', new Headers({ origin: 'https://other.example.com' })),
      { origin, userId: 'reader' })).status, 403);
    assert.equal((await handleGraphqlHttp(post('{ __typename }', new Headers({ 'content-type': 'text/plain' })),
      { origin, userId: 'reader' })).status, 415);
    assert.equal((await handleGraphqlHttp(post('x'.repeat(MAX_GRAPHQL_BODY_BYTES)),
      { origin, userId: 'reader' })).status, 413);
    assert.equal(fetchMock.mock.callCount(), 0);
  } finally {
    fetchMock.mock.restore();
  }
});

test('the shared executor validates operation kind and fragment depth before loading ontology', async () => {
  const context: GraphqlContext = {
    userId: 'reader',
    async request() { throw new Error('unexpected Hub request'); },
    async *changes() {}
  };
  const wrongKind = await executeGraphql({ query: 'mutation Change { __typename }' }, context, 'query');
  assert.ok('errors' in wrongKind);
  assert.match(wrongKind.errors![0].message, /query operation/i);
  const deep = await executeGraphql({ query: 'query Deep { top { ...Depth } } fragment Depth on Node {' +
    ' nested {'.repeat(30) + ' id ' + '}'.repeat(31) }, context, 'query');
  assert.ok('errors' in deep);
  assert.match(deep.errors![0].message, /depth/i);
});

test('standard GraphQL introspection fits the selected field and depth bounds', async () => {
  const result = await executeGraphql({ query: getIntrospectionQuery() }, {
    userId: 'reader', async request() { return ontology; }, async *changes() {}
  }, 'query');
  assert.ok('data' in result, JSON.stringify(result));
  assert.equal(result.errors, undefined);
  assert.ok(result.data?.__schema);
});

test('only the selected Datalog operation routes after tool and selection checks', async () => {
  const requests: unknown[] = [];
  const context: GraphqlContext = {
    userId: 'reader',
    async request(method, path, body) {
      requests.push({ method, path, body });
      return { data: { predicates: [] } };
    },
    async *changes() {}
  };
  for (const [query, error] of [
    ['mutation @datalog { applyDatalog }', /query operation/],
    ['query @datalog { __typename } mutation @datalog { applyDatalog }', /operationName/],
    ['query @datalog @datalog { __typename }', /once/],
    ['query @datalog(actor: "alice") { __typename }', /without arguments/],
    [`query @datalog { ${'name '.repeat(513)} }`, /512/]
  ] as const) {
    const result = await executeGraphql({ query }, context, 'query');
    assert.ok('errors' in result);
    assert.match(result.errors![0].message, error);
  }
  assert.equal(requests.length, 0);

  const query = `query Other { __typename }
    query Selected($yes: Boolean!) @datalog {
      predicates @include(if: $yes) { ...Info }
    }
    fragment Info on Predicate { name declaration rules } # keep @datalog`;
  const input = { query, operationName: 'Selected', variables: { yes: true } };
  assert.deepEqual(await executeGraphql(input, context, 'query'), { data: { predicates: [] } });
  assert.deepEqual(requests, [{ method: 'POST', path: '/api/datalog/graphql', body: {
    operation: 'query', request: { ...input, query: query.replace('@datalog', '        ') }
  } }]);
});

test('HTTP introspection and errors use the signed-in actor and Datalog schema', async () => {
  process.env.HUB_HTTP = 'http://hub.test';
  delete process.env.HUB_CALLER_SECRET_FILE;
  const warn = mock.method(console, 'warn', () => {});
  const query = getIntrospectionQuery().replace('query IntrospectionQuery', 'query IntrospectionQuery @datalog');
  const schema = { data: { __schema: { queryType: { name: 'Query' } } } };
  const denied = { data: null, errors: [{ message: 'Access denied', path: ['predicates'],
    locations: [{ line: 1, column: 18 }], extensions: { code: 'FORBIDDEN' } }] };
  const fetchMock = mock.method(globalThis, 'fetch', async (url: string, init: RequestInit) => {
    assert.equal(new URL(url).pathname, '/api/datalog/graphql');
    assert.equal(new Headers(init.headers).get('x-hub-actor-kind'), 'human');
    assert.equal(new Headers(init.headers).get('x-hub-actor'), 'user:reader');
    const { request } = JSON.parse(String(init.body));
    if (request.query === query.replace('@datalog', '        ')) return Response.json(schema);
    if (request.query.includes('predicates')) return Response.json(denied);
    return new Response('private backend diagnostics', { status: 500 });
  });
  try {
    const read = async (document: string) => (await handleGraphqlHttp(post(document), { origin, userId: 'reader' })).json();
    assert.deepEqual(await read(query), schema);
    assert.deepEqual(await read('query @datalog { predicates { name } }'), denied);
    const failure = await read('query @datalog { __typename }');
    assert.equal(failure.errors[0].extensions.httpStatus, 500);
    assert.doesNotMatch(JSON.stringify(failure), /private backend diagnostics/);
    assert.equal(fetchMock.mock.callCount(), 3);
  } finally {
    fetchMock.mock.restore();
    warn.mock.restore();
  }
});

test('Datalog subscriptions decode split UTF-8 lines and preserve public errors while masking malformed events', async () => {
  const first = { data: { changes: { predicate: 'café' } } };
  const failure = { errors: [{ message: 'Invalid change cursor' }] };
  const bytes = new TextEncoder().encode(`${JSON.stringify(first)}\r\n\n${JSON.stringify(failure)}`);
  const split = bytes.indexOf(0xc3) + 1;
  for (const malformed of [false, true]) {
    const stream = new ReadableStream({
      start(controller) {
        controller.enqueue(bytes.slice(0, split));
        controller.enqueue(bytes.slice(split));
        if (malformed) controller.enqueue(new TextEncoder().encode('\nprivate diagnostics\n'));
        controller.close();
      }
    });
    const result = await executeGraphql({ query: 'subscription @datalog { changes { predicate } }' }, {
      userId: 'reader', async *changes() {},
      async request() { return new Response(stream, { headers: { 'content-type': 'application/x-ndjson' } }); }
    }, 'subscription');
    assert.ok(isEventStream(result));
    const events = [];
    for await (const event of result) events.push(event);
    assert.deepEqual(JSON.parse(JSON.stringify(events)), malformed
      ? [first, failure, { errors: [{ message: 'GraphQL operation failed' }] }]
      : [first, failure]);
  }
});

test('Datalog NDJSON reaches HTTP clients as GraphQL SSE', { timeout: 2000 }, async () => {
  process.env.HUB_HTTP = 'http://hub.test';
  delete process.env.HUB_CALLER_SECRET_FILE;
  const warn = mock.method(console, 'warn', () => {});
  const events = ['one', 'two'].map((cursor) => ({ data: { changes: { cursor } } }));
  const fetchMock = mock.method(globalThis, 'fetch', async (url: string, init: RequestInit) => {
    assert.equal(new URL(url).pathname, '/api/datalog/graphql');
    assert.equal(new Headers(init.headers).get('x-hub-actor-kind'), 'human');
    assert.equal(JSON.parse(String(init.body)).operation, 'subscription');
    return new Response(events.map((event) => JSON.stringify(event) + '\n').join(''), {
      headers: { 'content-type': 'application/x-ndjson' }
    });
  });
  try {
    const response = await handleGraphqlHttp(post('subscription @datalog { changes { cursor } }',
      new Headers({ accept: 'text/event-stream' })), { origin, userId: 'reader' });
    assert.match(response.headers.get('content-type')!, /^text\/event-stream/);
    assert.equal(response.headers.get('cache-control'), 'private, no-store');
    const sse = await response.text();
    assert.match(sse, /event: complete/);
    const results = sse.split('\n').filter((line) => line.startsWith('data: {')).map((line) => JSON.parse(line.slice(6)));
    assert.deepEqual(results, events);
  } finally {
    fetchMock.mock.restore();
    warn.mock.restore();
  }
});

test('typed subscription shares one authorized node read per event across a busy stream', async () => {
  process.env.HUB_HTTP = 'http://hub.test';
  delete process.env.HUB_CALLER_SECRET_FILE;
  const warn = mock.method(console, 'warn', () => {});
  let delivered = 0;
  let nodeReads = 0;
  try {
    const context = createGraphqlContext({ userId: 'reader', async fetchImpl(input, init) {
      assert.equal(new Headers(init?.headers).get('x-hub-actor'), 'user:reader');
      const { pathname, searchParams } = new URL(String(input));
      if (pathname === '/api/ontology') return Response.json(ontology);
      if (pathname === '/api/graph-events') {
        const cursor = String(++delivered);
        return Response.json({ cursor, items: [{ cursor, kind: 'ticket', nodeId: '1' }] });
      }
      assert.equal(pathname, '/api/property-graph');
      assert.equal(searchParams.get('id'), '1');
      nodeReads++;
      return Response.json({ total: 1, items: [{ id: '1', name: 'Visible ticket', label: 'ticket', properties: {} }] });
    } });
    const result = await executeGraphql({ query: 'subscription { changes { node { id } same: node { name } } }' }, context);
    assert.ok(isEventStream(result));
    for await (const event of result) {
      assert.equal(event.errors, undefined);
      assert.deepEqual(JSON.parse(JSON.stringify(event.data)), { changes: {
        node: { id: '1' }, same: { name: 'Visible ticket' }
      } });
      if (delivered === 260) break;
    }
    assert.equal(delivered, 260);
    assert.equal(nodeReads, delivered);
  } finally {
    warn.mock.restore();
  }
});

test('typed graph views and writes preserve exact edge IDs across the HTTP boundary', async () => {
  process.env.HUB_HTTP = 'http://hub.test';
  delete process.env.HUB_CALLER_SECRET_FILE;
  const warn = mock.method(console, 'warn', () => {});
  const exact = '9223372036854775807';
  const publicId = '7ZZZZZZZZZZZZ';
  const closed: string[] = [];
  const json = (text: string) => new Response(text, { headers: { 'content-type': 'application/json' } });
  const edge = (id: string) => `{"id":${id},"src":"one","dst":"two","properties":{"id":123}}`;
  const fetchMock = mock.method(globalThis, 'fetch', async (url: string, init: RequestInit) => {
    const path = new URL(url).pathname;
    if (path === '/api/ontology') return Response.json({ node_kinds: [{ label: 'ticket', name: 'Ticket', properties: {} }],
      edge_types: [{ label: 'blocks', name: 'Blocks', from: 'ticket', to: 'ticket', linkable: true,
        acyclic: true, single: false, needs_confirm: false, properties: {} }] });
    if (path === '/api/graph') return json(`{"edges":[${edge(exact)}],"nodes":[{"code":"one"}]}`);
    if (path === '/api/tickets/one/links') return json(`{"links":[${edge(exact)}],"documents":[]}`);
    if (path === '/api/documents/docs/index.md') {
      return json(`{"documents":[{"edge_id":${exact},"repo":"examples/hub","path":"docs/related.md"}],"tickets":[]}`);
    }
    if (path === '/api/property-graph/edges') {
      assert.equal(init.method, 'POST');
      return Response.json({ id: exact, from: '1', to: '2', label: 'blocks', name: 'blocks', properties: { id: 123 } });
    }
    assert.equal(init.method, 'PATCH');
    const id = /^\/api\/property-graph\/edges\/([0-9]+)$/.exec(path)?.[1];
    assert.ok(id);
    closed.push(id);
    return Response.json({ id, changed: true });
  });
  const request = async (query: string) => (await handleGraphqlHttp(post(query), { origin, userId: 'reader' })).json();
  const publicEdge = { id: publicId };
  const removed = { id: publicId, changed: true };
  try {
    assert.deepEqual(await request(`{
      plan: graphView(input: { planningGraph: { project: "example" } }) { planningGraph { edges { id } nodes { code } } }
      links: graphView(input: { ticketLinks: { code: "one" } }) { ticketLinks { links { id } documents { path } } }
      doc: graphView(input: { document: { path: "docs/index.md", repo: "examples/hub" } }) { document { documents { edgeId repo path } } }
    }`), { data: {
      plan: { planningGraph: { edges: [publicEdge], nodes: [{ code: 'one' }] } },
      links: { ticketLinks: { links: [publicEdge], documents: [] } },
      doc: { document: { documents: [{ edgeId: publicId, repo: 'examples/hub', path: 'docs/related.md' }] } }
    } });
    assert.deepEqual(await request(`mutation {
      connectNodes(input: {from:"1", to:"2", label:"blocks"}) { id properties }
      compact: disconnectEdge(id: "${publicId}", reason: REMOVED) { id changed }
      fixed: disconnectEdge(id: "P777777777776", reason: REMOVED) { id changed }
      thirtyTwo: disconnectEdge(id: "010", reason: REMOVED) { id changed }
      ten: disconnectEdge(id: "10", reason: REMOVED) { id changed }
    }`), { data: {
      connectNodes: { ...publicEdge, properties: { id: 123 } }, compact: removed, fixed: removed,
      thirtyTwo: { ...removed, id: '010' }, ten: { ...removed, id: 'A' }
    } });
    const withId = async (jsonId: string) => {
      const query = 'mutation Close($id: ID!) { disconnectEdge(id: $id, reason: REMOVED) { id changed } }';
      const request = new Request(`${origin}/api/graphql`, {
        method: 'POST', headers: { origin, 'content-type': 'application/json' },
        body: `{"query":${JSON.stringify(query)},"variables":{"id":${jsonId}}}`
      });
      return (await handleGraphqlHttp(request, { origin, userId: 'reader' })).json();
    };
    const rejected = await withId(exact);
    assert.match(rejected.errors?.[0]?.message ?? '', /Send large IDs as strings/);
    assert.deepEqual(await withId(JSON.stringify(exact)), { data: { disconnectEdge: removed } });
    assert.deepEqual(closed, [exact, exact, '32', '10', exact]);
  } finally {
    fetchMock.mock.restore();
    warn.mock.restore();
  }
});

test('a subscription skips events revoked between deliveries', async () => {
  process.env.HUB_HTTP = 'http://hub.test';
  delete process.env.HUB_CALLER_SECRET_FILE;
  const pending = [
    { cursor: '1', kind: 'updated', nodeId: 'first' },
    { cursor: '2', kind: 'updated', nodeId: 'revoked' },
    { cursor: '3', kind: 'updated', nodeId: 'still-visible' }
  ];
  let canReadSecond = true;
  const warn = mock.method(console, 'warn', () => {});
  const fetchMock = mock.method(globalThis, 'fetch', async (url: string) => {
    const request = new URL(url);
    assert.equal(request.pathname, '/api/graph-events');
    const after = Number(request.searchParams.get('after'));
    const limit = Number(request.searchParams.get('limit'));
    const visible = pending.slice(after).filter((event) => canReadSecond || event.nodeId !== 'revoked');
    const items = visible.slice(0, limit);
    return Response.json({ cursor: items.length === limit ? items.at(-1)?.cursor : '3', items });
  });
  const stream = createGraphqlContext({ userId: 'reader', signal: AbortSignal.timeout(2000) })
    .changes('0')[Symbol.asyncIterator]();
  try {
    assert.equal((await stream.next()).value?.nodeId, 'first');
    canReadSecond = false;
    assert.equal((await stream.next()).value?.nodeId, 'still-visible');
  } finally {
    await stream.return?.();
    fetchMock.mock.restore();
    warn.mock.restore();
  }
});

test('GraphQL SSE sends selected fields as the signed-in actor and aborts its source on disconnect', { timeout: 2000 }, async () => {
  process.env.HUB_HTTP = 'http://hub.test';
  delete process.env.HUB_CALLER_SECRET_FILE;
  const warn = mock.method(console, 'warn', () => {});
  let sourceSignal: AbortSignal | undefined;
  const fetchMock = mock.method(globalThis, 'fetch', async (url: string, init: { headers: Record<string, string>; signal: AbortSignal }) => {
    assert.equal(init.headers['x-hub-actor'], 'user:reader');
    assert.equal(init.headers['x-hub-actor-kind'], 'human');
    if (url.endsWith('/api/ontology')) return Response.json(ontology);
    sourceSignal = init.signal;
    assert.match(url, /\/api\/graph-events\?limit=1&after=[12]$/);
    if (url.endsWith('after=2')) return Response.json({ cursor: '2', items: [] });
    return Response.json({ cursor: '2', items: [{ cursor: '2', kind: 'updated', nodeId: '3' }] });
  });
  const abort = new AbortController();
  try {
    const response = await handleGraphqlHttp(post('subscription { changes(after: "1") { cursor nodeId } }',
      new Headers({ accept: 'text/event-stream' }), abort.signal), { origin, userId: 'reader' });
    assert.equal(response.status, 200);
    assert.match(response.headers.get('content-type')!, /^text\/event-stream/);
    assert.equal(response.headers.get('access-control-allow-origin'), null);
    assert.equal(response.headers.get('cache-control'), 'private, no-store');
    const reader = response.body!.getReader();
    const decoder = new TextDecoder();
    let data = '';
    while (!data.includes('"nodeId"')) {
      const { value, done } = await reader.read();
      assert.equal(done, false, data);
      data += decoder.decode(value, { stream: true });
    }
    assert.match(data, /event: next/);
    assert.match(data, /"data":\{"changes":\{"cursor":"2","nodeId":"3"\}\}/);
    assert.ok(!data.includes('"kind"'));
    await reader.cancel();
    assert.equal(sourceSignal?.aborted, true);
  } finally {
    abort.abort();
    fetchMock.mock.restore();
    warn.mock.restore();
  }
});

test('read-only HTTP schema omits all mutations, including control mode, and rejects selected writes', async () => {
  const previous = process.env.HUB_GRAPHQL_READ_ONLY;
  let count = 0;
  const fetchMock = mock.method(globalThis, 'fetch', async () => Response.json({
    ...ontology, control_only: ++count > 1, circle_policy_revision: 4
  }));
  const warn = mock.method(console, 'warn', () => {});
  process.env.HUB_HTTP = 'http://hub.test';
  delete process.env.HUB_CALLER_SECRET_FILE;
  try {
    const read = async (q: string) => (await handleGraphqlHttp(post(q), { origin, userId: 'reader' })).json();
    assert.match((await read('mutation @datalog { __typename }')).errors[0].message, /write_datalog/);
    process.env.HUB_GRAPHQL_READ_ONLY = 'true';
    assert.match((await read('mutation { __typename }')).errors[0].message, /write_datalog/);
    assert.equal(fetchMock.mock.callCount(), 0);
    for (const control of [false, true]) {
      const result = await read('{ __schema { mutationType { name } subscriptionType { name } } ontology { commands { name } } }');
      assert.deepEqual(result.data, {
        __schema: { mutationType: null, subscriptionType: control ? null : { name: 'Subscription' } },
        ontology: { commands: [] }
      });
    }
  } finally {
    if (previous === undefined) delete process.env.HUB_GRAPHQL_READ_ONLY;
    else process.env.HUB_GRAPHQL_READ_ONLY = previous;
    fetchMock.mock.restore();
    warn.mock.restore();
  }
});
