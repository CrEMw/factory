import assert from 'node:assert/strict';
import { mock, test } from 'node:test';
import type { ExecutionResult } from 'graphql';
import { waitForGraphqlEvent } from '#lib/server/graphql-mcp';
import { handleGraphqlHttp } from '#lib/server/graphql-transport';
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
  const write = { program: 'home_note("a").', circle: 'home', sourceKey: 'note-1' };
  const readResult = { columns: ['X'], rows: [['a']], truncated: false };
  const writeResult = { sourceKey: 'note-1', statements: 1 };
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
    assert.match(readTool.description, /fresh predicate names.*declarations or retractions/);
    assert.deepEqual(Object.keys(readTool.inputSchema.properties).sort(), ['limit', 'program']);
    assert.deepEqual(Object.keys(writeTool.inputSchema.properties).sort(), ['circle', 'claim', 'private', 'program', 'sourceKey']);
    const run = async (name: string, args: object) => JSON.parse((await tool(name, args, 'alice')).result.content[0].text);
    assert.deepEqual(await run('read_datalog', { program }), readResult);
    assert.deepEqual(await run('read_datalog', { program, limit: 1 }), readResult);
    assert.deepEqual(await run('write_datalog', { ...write, claim }), writeResult);
    assert.deepEqual(await run('write_datalog', { ...write, private: true, claim }), writeResult);
    const client = 'test-client';
    assert.deepEqual(sent, [
      { path: '/api/datalog/read', body: { program, limit: 100 }, meta: { client } },
      { path: '/api/datalog/read', body: { program, limit: 1 }, meta: { client } },
      { path: '/api/datalog/write', body: { ...write, private: false }, meta: { client, claim } },
      { path: '/api/datalog/write', body: { ...write, private: true }, meta: { client, claim } }
    ]);
  } finally {
    fetchMock.mock.restore();
    warn.mock.restore();
  }
});

test('direct Datalog rejects invalid or unsigned tool arguments before HTTP', async () => {
  const fetchMock = mock.method(globalThis, 'fetch', async () => { throw new Error('unexpected Hub request'); });
  const read = { program: '?- home_note(X).' };
  const write = { program: 'home_note("a").', circle: 'home', sourceKey: 'note-1', claim: { why: 'test' } };
  try {
    assert.equal((await tool('read_datalog', read)).result.isError, true);
    assert.equal((await tool('write_datalog', write)).result.isError, true);
    for (const extra of [{ program: '' }, { program: 'a'.repeat(32_001) }, { limit: 0 }, { limit: 1001 },
      { limit: 1.5 }, { actor: 'bob' }, { claim: write.claim }]) {
      const response = await tool('read_datalog', { ...read, ...extra }, 'alice');
      assert.ok(response.error || response.result?.isError);
    }
    for (const extra of [{ program: ' ' }, { program: 'é'.repeat(128 * 1024 + 1) }, { circle: '' }, { sourceKey: '' },
      { private: 'true' }, { owner: 'bob' }, { claim: undefined }, { claim: { why: ' ' } }, { claim: { why: 'a', owner: 'bob' } }]) {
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
    const start = await tool('query', { query: 'query @datalog { changeCursor }' }, 'alice');
    const after = JSON.parse(start.result.content[0].text).data.changeCursor;
    const written = await tool('mutate', { ...mutation, claim }, 'alice');
    assert.equal(written.result.isError, true);
    assert.match(written.result.content[0].text, /write_datalog/);
    const result = await tool('subscribe', {
      query: 'subscription($after: String!) @datalog { changes(after:$after) { predicate cursor } }', variables: { after }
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

test('the Hub registers five tools and GraphQL operations use the MCP user', async () => {
  process.env.HUB_HTTP = 'http://hub.test';
  delete process.env.HUB_CALLER_SECRET_FILE;
  const warn = mock.method(console, 'warn', () => {});
  type RequestInit = { method: string; headers: Record<string, string>; body?: string };
  const seen: (RequestInit & { url: string })[] = [];
  let canManageCircles = true;
  const occurrence = '80a6e574b5ae0e204d43d5483496397f8655b4feb376b079bb1147e9d9a2dbd2';
  const imported = { series: 'planning', occurrence, unmatched_tickets: [] };
  const fetchMock = mock.method(globalThis, 'fetch', async (url: string, init: RequestInit) => {
    seen.push({ url, ...init });
    if (url.endsWith('/api/ontology')) {
      if (init.headers['x-hub-actor'] === 'user:policy-operator') {
        return canManageCircles
          ? Response.json({ node_kinds: [], edge_types: [], scoped: true, control_only: true, circle_policy_revision: 0 })
          : new Response('graph access is not authorized', { status: 403 });
      }
      if (init.method === 'POST') {
        const { definitions } = JSON.parse(init.body ?? '');
        if (definitions.properties?.[0]?.key === 'Title') {
          return new Response('ontology revision or definition conflict', { status: 409 });
        }
        return Response.json({ revision: 3, added: 1 });
      }
      const editor = init.headers['x-hub-actor'] === 'user:editor';
      const node_kinds = editor ? [{ label: 'one_plan', name: 'Plan', properties: { title: { type: 'string' } } }] : [];
      return Response.json({ node_kinds, edge_types: [], scoped: editor,
        edit_scopes: editor ? [{ circle: 'team-one', namespace: 'one', revision: 2 }] : []
      });
    }
    if (url.endsWith('/api/ontology/circle-policy')) return Response.json({ revision: 1 });
    if (url.endsWith('/api/tickets')) return Response.json({ code: 'example-1' });
    if (url.endsWith(`/api/meetings/planning/${occurrence}`)) {
      return init.headers['x-hub-actor'] === 'user:writer'
        ? Response.json({ ...imported, node_id: '10' }) : new Response(null, { status: 403 });
    }
    assert.match(url, /\/api\/graph-events\?limit=1&after=1$/);
    return Response.json({ cursor: '2', items: [{ cursor: '2', kind: 'updated', nodeId: '10' }] });
  });
  try {
    const initial = await request('initialize', { protocolVersion: '2025-11-25', capabilities: {}, clientInfo: { name: 'test', version: '1' } });
    assert.match(initial.result.instructions, /__schema.*ontology/);
    const { result: { tools } } = await request('tools/list');
    assert.deepEqual(tools.map((entry: { name: string }) => entry.name).sort(),
      ['mutate', 'query', 'read_datalog', 'subscribe', 'write_datalog']);
    assert.match(tools.find((entry: { name: string }) => entry.name === 'query').description, /ontology.*__schema/);
    assert.equal((await tool('query', { query: '{ __typename }' })).result.isError, true);
    const wrong = await tool('query', { query: 'mutation Change { __typename }' }, 'reader');
    assert.match(wrong.result.content[0].text, /requires a query operation/);
    const missingClaim = await tool('mutate', { query: 'mutation Change { __typename }' }, 'reader');
    assert.ok(missingClaim.error || missingClaim.result?.isError);
    assert.equal(seen.length, 0);

    const provenance = { why: 'verify journal provenance' };
    const result = await tool('mutate', {
      query: 'mutation($input: GraphDomain_DomainCreateTicketInput!) { graphCommand(input:{ createTicket:{input:$input} }) { createTicket { code } } }',
      variables: { input: { project: 'example', summary: 'Synthetic task' } }, claim: provenance
    }, 'reader');
    assert.deepEqual(JSON.parse(result.result.content[0].text), { data: { graphCommand: { createTicket: { code: 'example-1' } } } });
    assert.deepEqual(JSON.parse(seen[1].headers['x-hub-actor-meta']), { client: 'test-client', claim: provenance });
    assert.deepEqual(JSON.parse(seen[1].body ?? ''), { project: 'example', summary: 'Synthetic task' });

    const subscription = await tool('subscribe', { query: 'subscription { changes(after: "1") { cursor nodeId } }' }, 'reader');
    assert.deepEqual(JSON.parse(subscription.result.content[0].text), { data: { changes: { cursor: '2', nodeId: 'a' } } });
    assert.equal(seen[3].headers['x-hub-actor'], 'user:reader');
    assert.equal(seen[3].headers['x-hub-actor-kind'], 'agent');
    assert.equal(seen.length, 4);

    const snapshot = { title: 'Planning', seriesRevision: 3, startsAt: '2026-01-02T03:04:05Z', captures: [], ticketLinks: [] };
    const importArgs = {
      query: `mutation($input: GraphDomain_MeetingSnapshotInput!) {
        graphCommand(input:{ importMeeting:{series:"planning", iCalUid:"example-calendar-uid", snapshot:$input} }) {
          importMeeting { series occurrence nodeId unmatchedTickets { legacyId } }
        }
      }`,
      variables: { input: snapshot }, claim: provenance
    };
    assert.equal((await tool('mutate', importArgs)).result.isError, true);
    assert.equal(seen.length, 4);
    const forbidden = await tool('mutate', importArgs, 'reader');
    assert.equal(JSON.parse(forbidden.result.content[0].text).errors[0].extensions.httpStatus, 403);
    const importResult = await tool('mutate', importArgs, 'writer');
    assert.deepEqual(JSON.parse(importResult.result.content[0].text), {
      data: { graphCommand: { importMeeting: { series: imported.series, occurrence, nodeId: 'a', unmatchedTickets: [] } } }
    });
    const sent = seen[7];
    assert.equal(sent.method, 'PUT');
    assert.equal(sent.headers['x-hub-caller'], 'hub-web');
    assert.equal(sent.headers['x-hub-actor'], 'user:writer');
    assert.equal(sent.headers['x-hub-actor-kind'], 'agent');
    assert.deepEqual(JSON.parse(sent.headers['x-hub-actor-meta']), { client: 'test-client', claim: provenance });
    assert.deepEqual(JSON.parse(sent.body ?? ''), { title: snapshot.title, series_revision: snapshot.seriesRevision,
      starts_at: snapshot.startsAt, captures: [], ticket_links: [] });

    const definitions = { nodeKinds: [{ label: 'one_report' }] };
    const edit = {
      query: 'mutation($defs: JSON!) { applyOntology(circle: "team-one", expectedRevision: 2, definitions: $defs) }',
      variables: { defs: definitions }, claim: provenance
    };
    const deniedEdit = await tool('mutate', edit, 'reader');
    assert.match(JSON.parse(deniedEdit.result.content[0].text).errors[0].message, /applyOntology/);
    assert.equal(seen.at(-1)?.method, 'GET');
    const edited = await tool('mutate', edit, 'editor');
    assert.deepEqual(JSON.parse(edited.result.content[0].text), { data: { applyOntology: { revision: 3, added: 1 } } });
    const sentEdit = seen.at(-1)!;
    assert.equal(sentEdit.method, 'POST');
    assert.equal(sentEdit.headers['x-hub-actor'], 'user:editor');
    assert.deepEqual(JSON.parse(sentEdit.headers['x-hub-actor-meta']), { client: 'test-client', claim: provenance });
    assert.deepEqual(JSON.parse(sentEdit.body ?? ''), { scope: 'team-one', expected_revision: 2, definitions });

    const inspection = { query: '{ ontology { nodeKinds { label graphqlType fields { key field } } } }' };
    const before = await tool('query', inspection, 'editor');
    assert.deepEqual(JSON.parse(before.result.content[0].text), { data: { ontology: { nodeKinds: [{
      label: 'one_plan', graphqlType: 'OnePlan', fields: [{ key: 'title', field: 'title' }]
    }] } } });
    const conflict = await tool('mutate', { ...edit, variables: { defs: {
      properties: [{ nodeKind: 'one_plan', key: 'Title', type: 'integer' }]
    } } }, 'editor');
    const failure = JSON.parse(conflict.result.content[0].text);
    assert.equal(failure.errors[0].extensions.httpStatus, 409);
    assert.equal(failure.errors[0].extensions.hub, 'ontology revision or definition conflict');
    const after = await tool('query', inspection, 'editor');
    assert.deepEqual(JSON.parse(after.result.content[0].text), JSON.parse(before.result.content[0].text));

    const policy = { query: `mutation {
      graphCommand(input: { applyCirclePolicy: { expectedRevision: 0, requestKey: "bootstrap", policy: {
        circles: [{ id: "home", home: true }]
      } } }) { applyCirclePolicy { revision } }
    }`, claim: provenance };
    const deniedPolicy = await tool('mutate', policy, 'editor');
    assert.match(JSON.parse(deniedPolicy.result.content[0].text).errors[0].message, /unknown field "applyCirclePolicy"/);
    assert.equal(seen.at(-1)?.method, 'GET');
    const appliedPolicy = await tool('mutate', policy, 'policy-operator');
    const expected = { data: { graphCommand: { applyCirclePolicy: { revision: 1 } } } };
    assert.deepEqual(JSON.parse(appliedPolicy.result.content[0].text), expected);
    const sentPolicy = seen.at(-1)!;
    assert.equal(sentPolicy.headers['x-hub-actor-kind'], 'agent');
    assert.deepEqual(JSON.parse(sentPolicy.headers['x-hub-actor-meta']), { client: 'test-client', claim: provenance });
    const origin = 'https://hub.example.com';
    const response = await handleGraphqlHttp(new Request(`${origin}/api/graphql`, {
      method: 'POST', headers: { origin, 'content-type': 'application/json' }, body: JSON.stringify({ query: policy.query })
    }), { origin, userId: 'policy-operator' });
    assert.deepEqual(await response.json(), expected);
    assert.equal(seen.at(-1)?.headers['x-hub-actor-kind'], 'human');
    assert.equal(seen.at(-1)?.body, sentPolicy.body);
    canManageCircles = false;
    const revokedPolicy = await tool('mutate', policy, 'policy-operator');
    assert.equal(JSON.parse(revokedPolicy.result.content[0].text).errors[0].extensions.httpStatus, 403);
    assert.equal(seen.at(-1)?.method, 'GET');
  } finally {
    fetchMock.mock.restore();
    warn.mock.restore();
  }
});

test('after client cutover only write_datalog can write over MCP', async () => {
  const previous = process.env.HUB_GRAPHQL_READ_ONLY;
  process.env.HUB_GRAPHQL_READ_ONLY = 'true';
  try {
    const { result: { tools } } = await request('tools/list');
    assert.deepEqual(tools.map((entry: { name: string }) => entry.name).sort(),
      ['query', 'read_datalog', 'subscribe', 'write_datalog']);
    const rejected = await tool('mutate', { query: 'mutation { __typename }', claim: { why: 'test' } }, 'alice');
    assert.ok(rejected.error || rejected.result?.isError);
  } finally {
    if (previous === undefined) delete process.env.HUB_GRAPHQL_READ_ONLY;
    else process.env.HUB_GRAPHQL_READ_ONLY = previous;
  }
});
