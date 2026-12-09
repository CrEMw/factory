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

test('legacy graph queries and writes preserve exact edge IDs across the HTTP boundary', async () => {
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
    if (path === '/api/ontology') return Response.json(ontology);
    if (path === '/api/graph') return json(`{"edges":[${edge(exact)}],"nodes":[{"code":"one"}]}`);
    if (path === '/api/tickets/one/links') return json(`{"links":[${edge(exact)}],"documents":[]}`);
    if (path === '/api/documents/docs/index.md') {
      return json(`{"documents":[{"edge_id":${exact},"repo":"examples/hub","path":"docs/related.md"}],"tickets":[]}`);
    }
    assert.equal(init.method, 'POST');
    if (path === '/api/edges') return json(edge(exact));
    const id = /^\/api\/edges\/([0-9]+)\/close$/.exec(path)?.[1];
    assert.ok(id);
    closed.push(id);
    return json(edge(id));
  });
  const request = async (query: string) => (await handleGraphqlHttp(post(query), { origin, userId: 'reader' })).json();
  const publicEdge = { id: publicId, src: 'one', dst: 'two', properties: { id: 123 } };
  try {
    assert.deepEqual(await request(`{
      planningGraph(project: "example")
      ticketLinks(code: "one")
      document(path: "docs/index.md", repo: "examples/hub")
    }`), { data: {
      planningGraph: { edges: [publicEdge], nodes: [{ code: 'one' }] },
      ticketLinks: { links: [publicEdge], documents: [] },
      document: { documents: [{ edge_id: publicId, repo: 'examples/hub', path: 'docs/related.md' }], tickets: [] }
    } });
    assert.deepEqual(await request(`mutation {
      link(input: { src: { kind: "ticket", key: "one" }, dst: { kind: "ticket", key: "two" }, rel: "blocks" })
      compact: unlink(edgeId: "${publicId}", reason: "removed")
      fixed: unlink(edgeId: "P777777777776", reason: "removed")
      thirtyTwo: unlink(edgeId: "010", reason: "removed")
      ten: unlink(edgeId: "10", reason: "removed")
    }`), { data: {
      link: publicEdge, compact: publicEdge, fixed: publicEdge,
      thirtyTwo: { ...publicEdge, id: '010' }, ten: { ...publicEdge, id: 'A' }
    } });
    const withId = async (jsonId: string) => {
      const query = 'mutation Close($id: ID!) { unlink(edgeId: $id, reason: "removed") }';
      const request = new Request(`${origin}/api/graphql`, {
        method: 'POST', headers: { origin, 'content-type': 'application/json' },
        body: `{"query":${JSON.stringify(query)},"variables":{"id":${jsonId}}}`
      });
      return (await handleGraphqlHttp(request, { origin, userId: 'reader' })).json();
    };
    const rejected = await withId(exact);
    assert.match(rejected.errors?.[0]?.message ?? '', /Send large IDs as strings/);
    assert.deepEqual(await withId(JSON.stringify(exact)), { data: { unlink: publicEdge } });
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
