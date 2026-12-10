import assert from 'node:assert/strict';
import { test } from 'node:test';
import { graphql, parse, subscribe, type GraphQLInputObjectType } from 'graphql';
import { createGraphqlSchema, type GraphqlContext, type Ontology } from '#lib/server/graphql-schema';

const ontology: Ontology = {
  node_kinds: [{ name: 'Ticket', label: 'ticket', properties: { wsjf: { type: 'integer', storage: 'native' } } }],
  edge_types: []
};
const time = '2026-01-02T03:04:05Z';
const version = { code: 'abc', valid_from: time, actor: 'user:alice', actor_kind: 'agent' };
const ticket = {
  code: 'abc', project: 'apps', summary: 'Example ticket', status: 'open', priority: null,
  tags: [], updated_at: time, created_at: time, seq: 42, body: '', transcript_ref: null, assignee: null, components: []
};
const page = { total: 1, items: [ticket] };

function context(request: GraphqlContext['request']): GraphqlContext {
  return { userId: 'alice', request, async *changes() {} };
}

function data(result: { data?: unknown; errors?: ReadonlyArray<Error> }): unknown {
  assert.equal(result.errors, undefined, result.errors?.map(error => error.message).join('\n') ?? 'GraphQL should succeed');
  return JSON.parse(JSON.stringify(result.data));
}

test('generated ticket views preserve defaults, ready ordering, typed history and edge identities', async () => {
  const schema = createGraphqlSchema(ontology);
  const calls: string[] = [];
  const result = await graphql({ schema, contextValue: context(async (method, path) => {
    assert.equal(method, 'GET');
    calls.push(path);
    if (path === '/api/ticket-page?status=open%2Cdoing') return page;
    if (path === '/api/ticket-page?project=apps&limit=50&sort=prio&ready=true') return { ...page, ready: true };
    if (path === '/api/tickets/abc/history') return [{ at: time, field: 'priority', old: 'p1', new: null, actor: 'user:alice', actor_kind: 'agent' }];
    if (path === '/api/tickets/abc/links') return {
      code: 'abc', open_blockers: 1, open_children: 0, documents: [],
      links: [{ id: '011', rel: 'blocks', state: 'confirmed', dir: 'in', kind: 'ticket', key: 'other', created_by: 'user:alice', created_at: time }]
    };
    assert.fail(`Unexpected request ${path}`);
  }), source: `{
    all: graphView(input: { tickets: {} }) { tickets { total items { code updatedAt } } }
    ready: graphView(input: { readyTickets: { project: "apps" } }) { readyTickets { ready items { code } } }
    history: graphView(input: { ticketHistory: { code: "ABC" } }) { ticketHistory { field old new actorKind } }
    links: graphView(input: { ticketLinks: { code: "ABC" } }) { ticketLinks { openBlockers links { id key } } }
  }` });
  assert.deepEqual(data(result), {
    all: { tickets: { total: 1, items: [{ code: 'abc', updatedAt: time }] } },
    ready: { readyTickets: { ready: true, items: [{ code: 'abc' }] } },
    history: { ticketHistory: [{ field: 'priority', old: 'p1', new: null, actorKind: 'agent' }] },
    links: { ticketLinks: { openBlockers: 1, links: [{ id: '011', key: 'other' }] } }
  });
  assert.equal(calls.length, 4);
});

test('generated ticket commands keep status, remaining duration, and clear-versus-omit fields together', async () => {
  const schema = createGraphqlSchema(ontology);
  const calls: unknown[] = [];
  const result = await graphql({ schema, contextValue: context(async (method, path, body) => {
    calls.push([method, path, body]);
    if (path.endsWith('/fields')) return { code: 'abc', assignee: null, components: [] };
    return { ...ticket, status: method === 'PATCH' ? 'doing' : 'open' };
  }), source: `mutation {
    made: graphCommand(input: { createTicket: { input: { project: "apps", summary: "Example ticket" } } }) {
      createTicket { code status }
    }
    started: graphCommand(input: { updateTicket: { code: "ABC", input: { status: "doing", remainingHd: 3, priority: null } } }) {
      updateTicket { status priority }
    }
    cleared: graphCommand(input: { setTicketFields: { code: "ABC", input: { assignee: null } } }) {
      setTicketFields { code assignee components }
    }
  }` });
  assert.deepEqual(data(result), {
    made: { createTicket: { code: 'abc', status: 'open' } },
    started: { updateTicket: { status: 'doing', priority: null } },
    cleared: { setTicketFields: { code: 'abc', assignee: null, components: [] } }
  });
  assert.deepEqual(calls, [
    ['POST', '/api/tickets', { project: 'apps', summary: 'Example ticket' }],
    ['PATCH', '/api/tickets/abc', { status: 'doing', remaining_hd: 3, priority: null }],
    ['POST', '/api/tickets/abc/fields', { assignee: null }]
  ]);
});

test('planner commands write inputs and generated reads share the planner score and null behavior', async () => {
  const schema = createGraphqlSchema(ontology);
  let score: number | null = null;
  const graphTicket = () => ({ id: '42', label: 'ticket', name: ticket.summary, properties: { wsjf: score } });
  const ctx = context(async (method, path, body) => {
    if (path === '/api/tickets/abc/wsjf') {
      assert.equal(method, 'PUT');
      assert.deepEqual(body, { business_value: 5, time_criticality: 8, risk_opportunity: 13 });
      return { ...version, ...body as object, cost_of_delay: 26, effort_sp: null, wsjf: null };
    }
    if (path === '/api/tickets/abc/estimate') {
      assert.equal(method, 'PUT');
      assert.deepEqual(body, { effort_sp: 8, remaining_hd: 0 });
      score = 325;
      return { ...version, effort_sp: 8, aggressive_hd: null, safe_hd: null, remaining_hd: 0, start_not_before: null };
    }
    assert.equal(method, 'GET');
    if (path === '/api/backlog?limit=1') return { total: 1, items: [{ ...ticket, wsjf: score }], scopes: [] };
    assert.equal(path, '/api/property-graph?kind=node&id=42');
    return { total: 1, items: [graphTicket()] };
  });
  const before = await graphql({ schema, contextValue: ctx, source: `mutation {
    graphCommand(input: { setWsjf: { code: "ABC", input: { businessValue: 5, timeCriticality: 8, riskOpportunity: 13 } } }) {
      setWsjf { costOfDelay effortSp wsjf }
    }
  }` });
  assert.deepEqual(data(before), { graphCommand: { setWsjf: { costOfDelay: 26, effortSp: null, wsjf: null } } });
  const view = '{ graphView(input: { backlog: { limit: 1 } }) { backlog { items { wsjf } } } node(id: "42") { ... on Ticket { wsjf } } }';
  assert.deepEqual(data(await graphql({ schema, contextValue: ctx, source: view })), {
    graphView: { backlog: { items: [{ wsjf: null }] } }, node: { wsjf: null }
  });
  const estimate = await graphql({ schema, contextValue: ctx, source: `mutation {
    graphCommand(input: { setEstimate: { code: "ABC", input: { effortSp: 8, remainingHd: 0 } } }) {
      setEstimate { effortSp remainingHd startNotBefore }
    }
  }` });
  assert.deepEqual(data(estimate), { graphCommand: { setEstimate: { effortSp: 8, remainingHd: 0, startNotBefore: null } } });
  assert.deepEqual(data(await graphql({ schema, contextValue: ctx, source: view })), {
    graphView: { backlog: { items: [{ wsjf: 325 }] } }, node: { wsjf: 325 }
  });
  ctx.changes = async function *() { yield { cursor: '1', kind: 'updated', nodeId: '42', readNode: async () => graphTicket() }; };
  const stream = await subscribe({ schema, contextValue: ctx, document: parse('subscription { changes { node { ... on Ticket { wsjf } } } }') });
  assert.ok(Symbol.asyncIterator in stream);
  for await (const event of stream) {
    assert.deepEqual(data(event), { changes: { node: { wsjf: 325 } } });
  }
  const directScore = await graphql({ schema, contextValue: ctx, source: `mutation {
    graphCommand(input: { setWsjf: { code: "ABC", input: { wsjf: 900 } } }) { setWsjf { wsjf } }
  }` });
  assert.ok(directScore.errors?.length);
});

test('circle schemas keep planner and ticket operations; meetings stay out', async () => {
  const schema = createGraphqlSchema({ ...ontology, scoped: true });
  const calls: string[] = [];
  const ctx = context(async (method, path) => {
    calls.push(`${method} ${path}`);
    return path === '/api/backlog' ? { total: 0, items: [] } : { code: 'abc', effort_sp: 1 };
  });
  assert.deepEqual(data(await graphql({ schema, contextValue: ctx,
    source: '{ graphView(input: { backlog: {} }) { backlog { total } } }' })), { graphView: { backlog: { total: 0 } } });
  assert.deepEqual(data(await graphql({ schema, contextValue: ctx, source:
    'mutation { graphCommand(input: { setEstimate: { code: "abc", input: { effortSp: 1 } } }) { setEstimate { effortSp } } }' })),
  { graphCommand: { setEstimate: { effortSp: 1 } } });
  assert.deepEqual(calls, ['GET /api/backlog', 'PUT /api/tickets/abc/estimate']);
  const names = (type: string) => Object.keys((schema.getType(type) as GraphQLInputObjectType).getFields());
  for (const name of ['createTicket', 'updateTicket', 'setTicketFields', 'setEstimate', 'setWsjf', 'exchangeMailbox']) {
    assert.ok(names('Graph_CommandInput').includes(name), name);
  }
  for (const name of ['backlog', 'nextTask', 'plan', 'ticket', 'documents', 'mailbox']) assert.ok(names('Graph_ViewInput').includes(name), name);
  assert.ok(!names('Graph_ViewInput').includes('meetings'));
  assert.ok(!names('Graph_CommandInput').includes('importMeeting'));
});

test('generated CCPM views preserve native half-days, resource order and layout', async () => {
  const schema = createGraphqlSchema(ontology);
  const ctx = context(async (method, path) => {
    assert.equal(method, 'GET');
    if (path === '/api/plan/abc') return {
      root: 'abc', scope: { root: 'abc' }, source: 'live', today: '2026-01-02', pending: false,
      calendar: { unit: 'half_day', epoch: '2024-01-01', workdays: 'mon-fri' },
      plan: {
        start: 1080, end: 1084, pending: false,
        tasks: [{ seq: 42, code: 'abc', status: 'doing', on_chain: true, ready: false, flags: [], start: 1080, end: 1082, wsjf: 325 }],
        resource_order: [{ kind: 'pool', key: 'qa', unit: 1, tasks: [42] }]
      }
    };
    assert.equal(path, '/api/graph?root=abc&depth=2');
    return {
      root: 'abc', layers: 2, truncated: false, nodes: [{ ...ticket, layer: 0, order: 0 }],
      edges: [{ id: '011', src: 'abc', dst: 'next', rel: 'blocks', state: 'confirmed' }]
    };
  });
  const result = await graphql({ schema, contextValue: ctx, source: `{
    plan: graphView(input: { plan: { scope: "ABC" } }) {
      plan { scope { root } calendar { unit } plan { end tasks { start end wsjf } resourceOrder { key unit tasks } } }
    }
    graph: graphView(input: { planningGraph: { root: "abc", depth: 2 } }) {
      planningGraph { layers nodes { code layer order } edges { id src dst } }
    }
  }` });
  assert.deepEqual(data(result), {
    plan: { plan: { scope: { root: 'abc' }, calendar: { unit: 'half_day' }, plan: {
      end: 1084, tasks: [{ start: 1080, end: 1082, wsjf: 325 }], resourceOrder: [{ key: 'qa', unit: 1, tasks: [42] }]
    } } },
    graph: { planningGraph: { layers: 2, nodes: [{ code: 'abc', layer: 0, order: 0 }], edges: [{ id: '011', src: 'abc', dst: 'next' }] } }
  });
  assert.equal(schema.getQueryType()?.getFields().plan, undefined);
  assert.equal(schema.getMutationType()?.getFields().setEstimate, undefined);
});
