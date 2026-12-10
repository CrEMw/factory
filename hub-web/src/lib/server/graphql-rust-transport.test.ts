import assert from 'node:assert/strict';
import { test } from 'node:test';
import { executeRustGraphql, forwardRustGraphql } from '#lib/server/graphql-rust-transport';

process.env.HUB_HTTP = 'http://hub.test';

test('the proxy forwards only the authenticated actor and the selected operation', async () => {
  const document = { query: 'mutation Change($id: ID!) { __typename }', operationName: 'Change', variables: { id: '35' } };
  const signal = new AbortController().signal;
  const result = await executeRustGraphql(document, {
    userId: 'reader', actorKind: 'agent', clientId: 'client', claim: { why: 'verify contract' },
    expected: 'mutation', signal,
    async fetchImpl(input, init) {
      assert.equal(String(input), 'http://hub.test/api/graphql');
      assert.equal(init?.method, 'POST');
      assert.equal(init?.redirect, 'error');
      assert.equal(init?.signal, signal);
      const headers = new Headers(init?.headers);
      assert.equal(headers.get('x-hub-caller'), 'hub-web');
      assert.equal(headers.get('x-hub-actor'), 'user:reader');
      assert.equal(headers.get('x-hub-actor-kind'), 'agent');
      assert.equal(headers.get('x-hub-graphql-operation'), 'mutation');
      assert.deepEqual(JSON.parse(headers.get('x-hub-actor-meta')!), { client: 'client', claim: { why: 'verify contract' } });
      assert.deepEqual(JSON.parse(String(init?.body)), document);
      return Response.json({ data: { __typename: 'Mutation' } }, { headers: { 'content-type': 'application/graphql-response+json' } });
    }
  });
  assert.deepEqual(result, { data: { __typename: 'Mutation' } });

  const raw = '{"query":"{ __typename }", "variables":{"number":9223372036854775807}}';
  const browser = await forwardRustGraphql(raw, {
    userId: 'reader', actorKind: 'human', fresh: true,
    async fetchImpl(_input, init) {
      assert.equal(init?.body, raw);
      const headers = new Headers(init?.headers);
      assert.equal(headers.get('x-hub-actor-kind'), 'human');
      assert.equal(headers.get('x-hub-fresh'), '1');
      assert.equal(headers.get('x-hub-actor-meta'), null);
      return Response.json({ data: { __typename: 'Query' } }, { headers: { 'set-cookie': 'upstream=hidden' } });
    }
  });
  assert.equal(browser.headers.get('set-cookie'), null);
  assert.equal(browser.headers.get('cache-control'), 'private, no-store');
  assert.deepEqual(await browser.json(), { data: { __typename: 'Query' } });
});

test('an upstream failure does not expose an internal response body', async () => {
  const response = await forwardRustGraphql('{ __typename }', {
    userId: 'reader', actorKind: 'human',
    async fetchImpl() { return Response.json({ configuration: 'private' }, { status: 503 }); }
  });
  assert.equal(response.status, 503);
  assert.deepEqual(await response.json(), {
    errors: [{ message: 'Hub request failed (503)', extensions: { httpStatus: 503 } }]
  });
});

test('the one-event adapter decodes a chunked SSE event and releases the upstream body', async () => {
  let cancelled = false;
  const response = new Response(new ReadableStream<Uint8Array>({
    start(controller) {
      const bytes = new TextEncoder().encode(':ready\r\n\r\nevent: next\r\ndata: {"data":\r\ndata: {"name":"José"}}\r\n\r\n');
      for (const byte of bytes) controller.enqueue(Uint8Array.of(byte));
    },
    cancel() { cancelled = true; }
  }), { headers: { 'content-type': 'text/event-stream; charset=utf-8' } });
  const events = await executeRustGraphql({ query: 'subscription { changes { cursor } }' }, {
    userId: 'reader', actorKind: 'agent', expected: 'subscription',
    async fetchImpl(_input, init) {
      assert.match(new Headers(init?.headers).get('accept') ?? '', /text\/event-stream/);
      return response;
    }
  });
  assert.ok(Symbol.asyncIterator in events);
  for await (const event of events) {
    assert.deepEqual(event, { data: { name: 'José' } });
    break;
  }
  assert.ok(cancelled);
  assert.equal(response.body?.locked, false);
});

test('aborting the adapter cancels a pending SSE read', async () => {
  const abort = new AbortController();
  const response = new Response(new ReadableStream({}), { headers: { 'content-type': 'text/event-stream' } });
  const events = await executeRustGraphql({ query: 'subscription { changes { cursor } }' }, {
    userId: 'reader', actorKind: 'agent', expected: 'subscription', signal: abort.signal,
    async fetchImpl() { return response; }
  });
  assert.ok(Symbol.asyncIterator in events);
  const pending = events[Symbol.asyncIterator]().next();
  abort.abort();
  assert.equal((await pending).done, true);
  assert.equal(response.body?.locked, false);
});
