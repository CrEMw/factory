import assert from 'node:assert/strict';
import { mock, test } from 'node:test';
import { getIntrospectionQuery } from 'graphql';
import { executeGraphql, handleGraphqlHttp, MAX_GRAPHQL_BODY_BYTES } from '#lib/server/graphql-transport';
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
    assert.match(data, /"data":\{"changes":\{"cursor":"2","nodeId":"AAAAAAAAAAAAG"\}\}/);
    assert.ok(!data.includes('"kind"'));
    await reader.cancel();
    assert.equal(sourceSignal?.aborted, true);
  } finally {
    abort.abort();
    fetchMock.mock.restore();
    warn.mock.restore();
  }
});
