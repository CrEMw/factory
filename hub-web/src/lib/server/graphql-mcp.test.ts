import assert from 'node:assert/strict';
import { mock, test } from 'node:test';
import type { ExecutionResult } from 'graphql';
import { waitForGraphqlEvent } from '#lib/server/graphql-mcp';
import { mcpHandler } from '#lib/server/mcp';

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

test('only query, mutate and subscribe register and operate with the MCP user', async () => {
  process.env.HUB_HTTP = 'http://hub.test';
  delete process.env.HUB_CALLER_SECRET_FILE;
  const warn = mock.method(console, 'warn', () => {});
  const seen: { url: string; headers: Record<string, string>; body?: string }[] = [];
  const fetchMock = mock.method(globalThis, 'fetch', async (url: string, init: { headers: Record<string, string>; body?: string }) => {
    seen.push({ url, headers: init.headers, body: init.body });
    if (url.endsWith('/api/ontology')) return Response.json({ node_kinds: [], edge_types: [] });
    if (url.endsWith('/api/tickets')) return Response.json({ code: 'example-1' });
    assert.match(url, /\/api\/graph-events\?limit=50&after=1$/);
    return Response.json({ cursor: '2', items: [{ cursor: '2', kind: 'updated', nodeId: '4' }] });
  });
  const request = async (method: string, params = {}, sub?: string) => {
    const response = await mcpHandler.fetch(new Request('https://hub.example.com/mcp', {
      method: 'POST', headers: { accept: 'application/json, text/event-stream', 'content-type': 'application/json' },
      body: JSON.stringify({ jsonrpc: '2.0', id: 1, method, params })
    }), { authInfo: { token: '', clientId: 'test-client', scopes: [], extra: { sub } } });
    const text = await response.text();
    const frame = text.split('\n').find((line) => line.startsWith('data: '));
    return JSON.parse(frame ? frame.slice(6) : text);
  };
  const tool = (name: string, args: object, sub?: string) => request('tools/call', { name, arguments: args }, sub);
  try {
    const initial = await request('initialize', { protocolVersion: '2025-11-25', capabilities: {}, clientInfo: { name: 'test', version: '1' } });
    assert.match(initial.result.instructions, /__schema.*ontology/);
    const { result: { tools } } = await request('tools/list');
    assert.deepEqual(tools.map((entry: { name: string }) => entry.name).sort(), ['mutate', 'query', 'subscribe']);
    assert.match(tools.find((entry: { name: string }) => entry.name === 'query').description, /ontology.*__schema/);
    assert.equal((await tool('query', { query: '{ __typename }' })).result.isError, true);
    const wrong = await tool('query', { query: 'mutation Change { __typename }' }, 'reader');
    assert.match(wrong.result.content[0].text, /requires a query operation/);
    const missingClaim = await tool('mutate', { query: 'mutation Change { __typename }' }, 'reader');
    assert.ok(missingClaim.error || missingClaim.result?.isError);
    assert.equal(seen.length, 0);

    const provenance = { why: 'verify journal provenance' };
    const result = await tool('mutate', {
      query: 'mutation($input: CreateTicketInput!) { createTicket(input: $input) }',
      variables: { input: { project: 'example', summary: 'Synthetic task' } }, claim: provenance
    }, 'reader');
    assert.deepEqual(JSON.parse(result.result.content[0].text), { data: { createTicket: { code: 'example-1' } } });
    assert.deepEqual(JSON.parse(seen[1].headers['x-hub-actor-meta']), { client: 'test-client', claim: provenance });
    assert.deepEqual(JSON.parse(seen[1].body ?? ''), { project: 'example', summary: 'Synthetic task' });

    const subscription = await tool('subscribe', { query: 'subscription { changes(after: "1") { cursor nodeId } }' }, 'reader');
    assert.deepEqual(JSON.parse(subscription.result.content[0].text), { data: { changes: { cursor: '2', nodeId: '4' } } });
    assert.equal(seen[3].headers['x-hub-actor'], 'user:reader');
    assert.equal(seen[3].headers['x-hub-actor-kind'], 'agent');
    assert.equal(seen.length, 4);
  } finally {
    fetchMock.mock.restore();
    warn.mock.restore();
  }
});
