import assert from 'node:assert/strict';
import { mock, test } from 'node:test';
import { getIntrospectionQuery } from 'graphql';
import { executeGraphql, handleGraphqlHttp, isEventStream, MAX_GRAPHQL_BODY_BYTES } from '#lib/server/graphql-transport';
import { type GraphqlContext } from '#lib/server/graphql-hub';

const origin = 'https://hub.example.com';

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
    userId: 'reader', async request(method, path) {
      assert.equal(method, 'POST');
      assert.equal(path, '/api/datalog/graphql');
      return { data: { __schema: { mutationType: null } } };
    }, async *changes() {}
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

test('HTTP never falls back to the old graph on missing fields or mutations', async () => {
  process.env.HUB_HTTP = 'http://hub.test';
  delete process.env.HUB_CALLER_SECRET_FILE;
  const warn = mock.method(console, 'warn', () => {});
  const missing = { errors: [{ message: 'Unknown field ontology' }] };
  const fetchMock = mock.method(globalThis, 'fetch', async (url: string, init: RequestInit) => {
    assert.equal(new URL(url).pathname, '/api/datalog/graphql');
    assert.equal(JSON.parse(String(init.body)).request.query, '{ ontology { scoped } }');
    return Response.json(missing);
  });
  try {
    const read = async (q: string) => (await handleGraphqlHttp(post(q), { origin, userId: 'reader' })).json();
    for (const directive of ['', '@datalog']) {
      assert.match((await read(`mutation ${directive} { __typename }`)).errors[0].message, /write_datalog/);
    }
    assert.equal(fetchMock.mock.callCount(), 0);
    assert.deepEqual(await read('{ ontology { scoped } }'), missing);
    assert.equal(fetchMock.mock.callCount(), 1);
  } finally {
    fetchMock.mock.restore();
    warn.mock.restore();
  }
});
