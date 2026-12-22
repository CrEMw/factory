import assert from 'node:assert/strict';
import { mock, test } from 'node:test';
import type { ExecutionResult } from 'graphql';
import { waitForGraphqlEvent } from '#lib/server/graphql-mcp';
import { mcpHandler } from '#lib/server/mcp';

async function request(method: string, params = {}, sub?: string) {
  const response = await mcpHandler.fetch(new Request('https://hub.example.com/mcp', {
    method: 'POST', headers: { accept: 'application/json, text/event-stream', 'content-type': 'application/json' },
    body: JSON.stringify({ jsonrpc: '2.0', id: 1, method, params })
  }), { authInfo: { token: '', clientId: 'test-client', scopes: [], extra: { sub } } });
  const text = await response.text();
  const frame = text.split('\n').find((line) => line.startsWith('data: '));
  return JSON.parse(frame ? frame.slice(6) : text);
}
const tool = (name: string, args: object, sub?: string) => request('tools/call', { name, arguments: args }, sub);

test('direct Datalog tools send only program inputs to Hub and preserve signed-in agent metadata', async () => {
  process.env.HUB_HTTP = 'http://hub.test';
  delete process.env.HUB_CALLER_SECRET_FILE;
  const warn = mock.method(console, 'warn', () => {});
  const program = 'temporary("a"). selected(X) :- temporary(X). ?- selected(X).';
  const claim = { why: 'verify program provenance', session: 'local' };
  const readResult = { columns: ['X'], rows: [['a']], truncated: false };
  const writeResult = { statements: 1, private: 0 };
  const sent: { path: string; body: unknown; meta: unknown }[] = [];
  const fetchMock = mock.method(globalThis, 'fetch', async (url: string, init: RequestInit) => {
    assert.equal(init.method, 'POST');
    const headers = new Headers(init.headers);
    assert.equal(headers.get('x-hub-caller'), 'hub-web');
    assert.equal(headers.get('x-hub-actor-kind'), 'agent');
    assert.equal(headers.get('x-hub-actor'), 'user:alice');
    assert.ok(init.signal);
    const path = new URL(url).pathname;
    sent.push({ path, body: JSON.parse(String(init.body)), meta: JSON.parse(headers.get('x-hub-actor-meta')!) });
    return Response.json(path.endsWith('/read') ? readResult : writeResult);
  });
  try {
    const { result: { tools } } = await request('tools/list');
    const readTool = tools.find((t: { name: string }) => t.name === 'read_datalog');
    const writeTool = tools.find((t: { name: string }) => t.name === 'write_datalog');
    assert.equal(readTool.annotations.readOnlyHint, true);
    assert.equal(writeTool.annotations.readOnlyHint, false);
    assert.match(writeTool.description, /optional final \?- query/);
    assert.match(readTool.description, /fresh predicate names.*declarations or retractions/);
    assert.deepEqual(Object.keys(readTool.inputSchema.properties), ['program']);
    assert.deepEqual(Object.keys(writeTool.inputSchema.properties), ['program']);
    const run = async (name: string, args: object) => JSON.parse((await tool(name, args, 'alice')).result.content[0].text);
    assert.deepEqual(await run('read_datalog', { program }), readResult);
    const write = { program: 'home_note("a")@"home".' };
    assert.deepEqual(await run('write_datalog', write), writeResult);
    const client = 'test-client';
    assert.deepEqual(sent, [
      { path: '/api/datalog/read', body: { program }, meta: { client } },
      { path: '/api/datalog/write', body: write, meta: { client, claim: { why: 'Write with write_datalog' } } }
    ]);
  } finally {
    fetchMock.mock.restore();
    warn.mock.restore();
  }
});

test('direct Datalog rejects invalid or unsigned tool arguments before HTTP', async () => {
  const fetchMock = mock.method(globalThis, 'fetch', async () => { throw new Error('unexpected Hub request'); });
  const read = { program: '?- home_note(X).' };
  const write = { program: 'home_note("a").' };
  try {
    assert.equal((await tool('read_datalog', read)).result.isError, true);
    assert.equal((await tool('write_datalog', write)).result.isError, true);
    for (const extra of [{ program: '' }, { program: 'a'.repeat(32_001) }, { limit: 1 }, { actor: 'bob' }]) {
      const response = await tool('read_datalog', { ...read, ...extra }, 'alice');
      assert.ok(response.error || response.result?.isError);
    }
    for (const extra of [{ program: ' ' }, { program: 'é'.repeat(128 * 1024 + 1) }, { circle: 'home' },
      { sourceKey: 'note-1' }, { private: true }, { owner: 'bob' }, { claim: { why: 'a' } }]) {
      const response = await tool('write_datalog', { ...write, ...extra }, 'alice');
      assert.ok(response.error || response.result?.isError);
    }
    assert.equal(fetchMock.mock.callCount(), 0);
  } finally {
    fetchMock.mock.restore();
  }
});

test('direct Datalog forwards public rejections and masks upstream failures', async () => {
  process.env.HUB_HTTP = 'http://hub.test';
  delete process.env.HUB_CALLER_SECRET_FILE;
  const warn = mock.method(console, 'warn', () => {});
  const fetchMock = mock.method(globalThis, 'fetch', async (_url: string, init: RequestInit) => {
    const { program } = JSON.parse(String(init.body));
    if (program === 'offline') throw new Error('private diagnostics');
    if (program === 'broken') return new Response('private diagnostics');
    return Response.json({ error: 'Rejected program', detail: 'private diagnostics' }, { status: Number(program) });
  });
  try {
    for (const program of ['400', '403', '500', 'offline', 'broken']) {
      const { result } = await tool('read_datalog', { program }, 'alice');
      assert.equal(result.isError, true);
      assert.deepEqual(JSON.parse(result.content[0].text), {
        error: ['400', '403'].includes(program) ? 'Rejected program' : 'Hub request failed'
      });
    }
  } finally {
    fetchMock.mock.restore();
    warn.mock.restore();
  }
});

test('GraphQL @datalog rejects writes and closes an open subscription after one result', { timeout: 3000 }, async () => {
  process.env.HUB_HTTP = 'http://hub.test';
  delete process.env.HUB_CALLER_SECRET_FILE;
  const warn = mock.method(console, 'warn', () => {});
  const claim = { why: 'verify Datalog provenance' };
  const program = 'decl note(text: string). note("@datalog").';
  const change = { data: { changes: { predicate: 'note', cursor: 'next' } } };
  const closed = Promise.withResolvers<void>();
  const fetchMock = mock.method(globalThis, 'fetch', async (url: string, init: RequestInit) => {
    assert.equal(new URL(url).pathname, '/api/datalog/graphql');
    assert.equal(init.method, 'POST');
    const headers = new Headers(init.headers);
    assert.equal(headers.get('x-hub-actor-kind'), 'agent');
    assert.equal(headers.get('x-hub-actor'), 'user:alice');
    const { operation, request } = JSON.parse(String(init.body));
    if (operation === 'query') return Response.json({ data: { changeCursor: 'start' } });
    assert.equal(operation, 'subscription');
    assert.deepEqual(request.variables, { after: 'start' });
    return new Response(new ReadableStream({
      start(controller) { controller.enqueue(new TextEncoder().encode(JSON.stringify(change) + '\n')); },
      cancel() { closed.resolve(); }
    }), { headers: { 'content-type': 'application/x-ndjson; charset=utf-8' } });
  });
  try {
    const { result: { tools } } = await request('tools/list');
    for (const name of ['query', 'subscribe']) {
      assert.match(tools.find((entry: { name: string }) => entry.name === name).description, /@datalog/);
    }
    const mutation = {
      query: 'mutation($program: String!) @datalog { applyDatalog(program:$program, circle:"home", sourceKey:"note-1") }',
      variables: { program }
    };
    const wrong = await tool('query', mutation, 'alice');
    assert.match(wrong.result.content[0].text, /requires a query operation/);
    const unsigned = await tool('mutate', mutation, 'alice');
    assert.ok(unsigned.error || unsigned.result?.isError);
    assert.equal(fetchMock.mock.callCount(), 0);
    const start = await tool('query', { query: 'query { changeCursor }' }, 'alice');
    const after = JSON.parse(start.result.content[0].text).data.changeCursor;
    const written = await tool('mutate', { ...mutation, claim }, 'alice');
    assert.ok(written.error || written.result?.isError);
    const result = await tool('subscribe', {
      query: 'subscription($after: String!) { changes(after:$after) { predicate cursor } }', variables: { after }
    }, 'alice');
    assert.deepEqual(JSON.parse(result.result.content[0].text), change);
    await closed.promise;
    assert.equal(fetchMock.mock.callCount(), 2);
  } finally {
    fetchMock.mock.restore();
    warn.mock.restore();
  }
});

test('bounded subscription wait cancels a pending source on timeout or request abort', async () => {
  for (const cancelled of [false, true]) {
    let activeSignal: AbortSignal | undefined;
    let closed = 0;
    const transport = new AbortController();
    const result = await waitForGraphqlEvent(async (signal) => {
      activeSignal = signal;
      return {
        [Symbol.asyncIterator]() {
          return {
            async next(): Promise<IteratorResult<ExecutionResult>> {
              if (cancelled) transport.abort();
              return new Promise(() => {});
            },
            async return() {
              closed += 1;
              return { done: true, value: undefined };
            }
          };
        }
      };
    }, transport.signal, 10);
    assert.deepEqual(result, cancelled ? { cancelled: true } : { timedOut: true });
    assert.equal(activeSignal?.aborted, true);
    assert.equal(closed, 1);
  }
});

test('MCP exposes Datalog reads, subscriptions, program writes and progress appends', async () => {
  const { result: { tools } } = await request('tools/list');
  assert.deepEqual(tools.map((entry: { name: string }) => entry.name).sort(),
    ['append_progress', 'create_ticket', 'get_ticket', 'query', 'read_datalog', 'search_tickets', 'subscribe', 'write_datalog']);
});

test('progress uses the signed-in actor, validates inputs and returns a compact receipt', async () => {
  process.env.HUB_HTTP = 'http://hub.test';
  const input = { ticket: '4r', circle: 'home', operation_id: 'step-1', text: 'Ready' };
  const receipt = { ticket: '4r', change: '3s', body_bytes: 5, replayed: false };
  const send = mock.method(globalThis, 'fetch', async (url: string, init: RequestInit) => {
    assert.equal(new URL(url).pathname, '/api/datalog/append_progress');
    assert.equal(new Headers(init.headers).get('x-hub-actor'), 'user:alice');
    assert.deepEqual(JSON.parse(String(init.body)), input);
    return Response.json({ ...receipt, body: 'not returned' });
  });
  try {
    assert.equal((await tool('append_progress', input)).result.isError, true);
    for (const patch of [{ text: ' ' }, { circle: '' }, { operation_id: '' }, { actor: 'bob' }]) {
      const bad = await tool('append_progress', { ...input, ...patch }, 'alice');
      assert.ok(bad.error || bad.result?.isError);
    }
    assert.equal(send.mock.callCount(), 0);
    const response = await tool('append_progress', input, 'alice');
    assert.deepEqual(JSON.parse(response.result.content[0].text), receipt);
    assert.equal(send.mock.callCount(), 1);
  } finally {
    send.mock.restore();
  }
});

test('ticket tools use the signed-in actor, validate points and omit unsolicited fields', async () => {
  process.env.HUB_HTTP = 'http://hub.test';
  const input = { circle: 'home', title: 'Test', project: 'demo', priority: 'p1', body: 'Details',
    effort: 3, business: 5, criticality: 3, opportunity: 1 };
  const card = { ...input, ticket: '4r', status: 'open', wsjf: 300, links: [] };
  const send = mock.method(globalThis, 'fetch', async (url: string, init: RequestInit) => {
    assert.equal(new Headers(init.headers).get('x-hub-actor'), 'user:alice');
    const path = new URL(url).pathname;
    const body = JSON.parse(String(init.body));
    if (path === '/api/datalog/search_tickets') {
      assert.deepEqual(body, { project: 'demo', after: '5r' });
      return Response.json({ items: [card] });
    }
    if (path === '/api/datalog/create_ticket') assert.deepEqual(body, input);
    else {
      assert.equal(path, '/api/datalog/get_ticket');
      assert.deepEqual(body, { ticket: '4r', include_body: true });
    }
    return Response.json(card);
  });
  try {
    for (const patch of [{ effort: 4 }, { business: undefined }, { actor: 'bob' }]) {
      const bad = await tool('create_ticket', { ...input, ...patch }, 'alice');
      assert.ok(bad.error || bad.result?.isError);
    }
    assert.equal(send.mock.callCount(), 0);
    const run = async (name: string, args: object) => JSON.parse((await tool(name, args, 'alice')).result.content[0].text);
    const created = await run('create_ticket', input);
    assert.equal(created.wsjf, 300);
    assert.equal(created.body, undefined);
    assert.deepEqual(await run('get_ticket', { ticket: '4r', include_body: true }), card);
    assert.deepEqual(await run('search_tickets', { project: 'demo', after: '5r' }),
      { items: [{ ticket: '4r', title: 'Test', status: 'open' }] });
  } finally {
    send.mock.restore();
  }
});
