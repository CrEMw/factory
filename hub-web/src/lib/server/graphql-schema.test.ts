import assert from 'node:assert/strict';
import { test } from 'node:test';
import { graphql, parse, subscribe } from 'graphql';
import { createGraphqlSchema, type GraphqlContext, type Ontology } from '#lib/server/graphql-schema';

const ontology: Ontology = {
  node_kinds: [
    { name: 'Ticket', label: 'ticket', properties: { summary: { type: 'string', required: true } } },
    { name: 'Meeting', label: 'meeting', properties: { starts_at: { type: 'datetime', required: true } } },
    { name: 'Meeting Series', label: 'meeting_series', properties: {} },
    { name: 'Transcript', label: 'transcript', properties: {} }
  ],
  edge_types: [
    { name: 'Discussed in', label: 'discussed_in', from: 'ticket', to: 'meeting', single: false,
      acyclic: false, needs_confirm: true, properties: { segment_index: { type: 'integer', required: true } } },
    { name: 'Contains', label: 'contains', from: 'meeting_series', to: 'meeting', single: false,
      acyclic: false, needs_confirm: false, properties: {} },
    { name: 'Contains', label: 'contains', from: 'meeting', to: 'transcript', single: false,
      acyclic: false, needs_confirm: false, properties: {} }
  ]
};

function fixture(): GraphqlContext {
  const ticket = { id: '1', name: 'Example ticket', label: 'ticket', properties: { summary: 'Example ticket' } };
  const meeting = { id: '2', name: 'Example meeting', label: 'meeting', properties: { starts_at: '2026-01-02T03:04:05Z' } };
  return {
    userId: 'alice',
    async request(method, path) {
      assert.equal(method, 'GET');
      const { pathname, searchParams } = new URL(path, 'https://example.com');
      assert.equal(pathname, '/api/property-graph');
      if (searchParams.get('kind') === 'edge') {
        const label = searchParams.get('label');
        if (label === 'contains') {
          assert.equal(searchParams.get('node'), '2');
          return { items: [{ id: '11', name: 'contains', label,
            from: '2', to: '3', from_label: 'meeting', to_label: 'transcript', properties: {} }], total: 1 };
        }
        assert.equal(searchParams.get('node'), '1');
        assert.equal(label, 'discussed_in');
        return { items: [{ id: '10', name: 'discussed in', label,
          from: '1', to: '2', from_label: 'ticket', to_label: 'meeting', properties: { segment_index: 4 } }], total: 1 };
      }
      const id = searchParams.get('id');
      if (id === '2') return { items: [meeting], total: 1 };
      if (id !== null) return id === '1' ? { items: [ticket], total: 1 } : { items: [], total: 0 };
      assert.equal(searchParams.get('label'), 'ticket');
      assert.equal(searchParams.get('limit'), '2');
      assert.equal(searchParams.get('offset'), '1');
      return { items: [ticket], total: 3 };
    },
    async *changes(after) {
      assert.equal(after, '10');
      yield { cursor: '11', kind: 'created', nodeId: '1' };
    }
  };
}

test('the installed graph appears in GraphQL introspection and ontology metadata', async () => {
  const result = await graphql({ schema: createGraphqlSchema(ontology), contextValue: fixture(), source: `{
    ticket: __type(name: "Ticket") { interfaces { name } fields { name type { kind name ofType { name } } } }
    relation: __type(name: "DiscussedInTicketToMeetingEdge") { fields { name type { kind name ofType { name } } } }
    ontology { nodeKinds { label graphqlType fields { key field type required } } }
  }` });
  assert.equal(result.errors, undefined);
  type IntrospectedField = { name: string; type: { name: string | null; ofType: { name: string } | null } };
  const { ticket, relation, ontology: metadata } = result.data as {
    ticket: { interfaces: { name: string }[]; fields: IntrospectedField[] };
    relation: { fields: IntrospectedField[] };
    ontology: { nodeKinds: { label: string; graphqlType: string; fields: object[] }[] };
  };
  assert.equal(ticket.interfaces[0].name, 'Node');
  assert.equal(ticket.fields.find(({ name }) => name === 'summary')?.type.ofType?.name, 'String');
  assert.equal(relation.fields.find(({ name }) => name === 'target')?.type.name, 'Meeting');
  const meeting = metadata.nodeKinds.find(({ label }) => label === 'meeting');
  assert.deepEqual(JSON.parse(JSON.stringify(meeting)), {
    label: 'meeting', graphqlType: 'Meeting', fields: [{ key: 'starts_at', field: 'startsAt', type: 'datetime', required: true }]
  });
});

test('fragments, variables and directives select graph data through its scoped endpoints', async () => {
  const result = await graphql({ schema: createGraphqlSchema(ontology), contextValue: fixture(),
    variableValues: { id: '1', summary: true }, source: `
      query Graph($id: ID!, $summary: Boolean!) {
        nodes(label: "ticket", limit: 2, offset: 1) { total items { id ...TicketFields @include(if: $summary) } }
        node(id: "403") { id }
        edges(label: "discussed_in", node: $id) { items {
          from to ... on DiscussedInTicketToMeetingEdge { segmentIndex source { summary } target { startsAt } }
        } }
        another: edges(label: "contains", node: "2") { items { __typename } }
      }
      fragment TicketFields on Ticket { summary }
    ` });
  assert.equal(result.errors, undefined);
  assert.deepEqual(JSON.parse(JSON.stringify(result.data)), {
    nodes: { total: 3, items: [{ id: '1', summary: 'Example ticket' }] }, node: null,
    edges: { items: [{ from: '1', to: '2', segmentIndex: 4, source: { summary: 'Example ticket' },
      target: { startsAt: '2026-01-02T03:04:05Z' } }] },
    another: { items: [{ __typename: 'ContainsMeetingToTranscriptEdge' }] }
  });
});

test('catalog names cannot override GraphQL built-ins or base fields', async () => {
  const schema = createGraphqlSchema({ node_kinds: [
    { name: 'Query', label: 'query', properties: JSON.parse('{"name":{"type":"boolean"},"__schema":{"type":"string"}}') },
    { name: 'Graph Link Input', label: 'graph_link_input', properties: {} },
    { name: 'Invalid', label: '__type', properties: {} }
  ], edge_types: [] });
  const result = await graphql({ schema, contextValue: fixture(), source: `{
    ontology { nodeKinds { label graphqlType fields { key field type } } }
  }` });
  assert.equal(result.errors, undefined);
  assert.deepEqual(JSON.parse(JSON.stringify(result.data)), { ontology: { nodeKinds: [
    { label: 'query', graphqlType: 'QueryNode', fields: [{ key: 'name', field: 'propertyName', type: 'boolean' }] },
    { label: 'graph_link_input', graphqlType: 'GraphLinkInputNode', fields: [] }
  ] } });
});

test('a standard GraphQL subscription forwards its cursor and selects change fields', async () => {
  const result = await subscribe({ schema: createGraphqlSchema(ontology), contextValue: fixture(),
    document: parse('subscription Changes($cursor: String) { changes(after: $cursor) { cursor kind nodeId } }'),
    variableValues: { cursor: '10' } });
  assert.ok(Symbol.asyncIterator in result);
  const seen = [];
  for await (const event of result) seen.push(JSON.parse(JSON.stringify(event)));
  assert.deepEqual(seen, [{ data: { changes: { cursor: '11', kind: 'created', nodeId: '1' } } }]);
});

test('mutations write properties through Hub and return the new ontology type', async () => {
  const schema = createGraphqlSchema({ ...ontology, node_kinds: [...ontology.node_kinds,
    { name: 'Review Record', label: 'review_record', properties: { review_score: { type: 'integer', required: true } } }
  ] });
  const requests: unknown[][] = [];
  const context: GraphqlContext = { ...fixture(), async request(method, path, body) {
    requests.push([method, path, body]);
    const node = { id: '7', name: 'Report', label: 'review_record' };
    if (path === '/api/property-graph/nodes') return { ...node, properties: { review_score: 2 } };
    if (path === '/api/property-graph/nodes/7') return { ...node, properties: { review_score: 3 } };
    return { code: 'example-1' };
  } };
  const result = await graphql({ schema, contextValue: context, source: `mutation {
    createNode(input: { label: "review_record", name: "Report", properties: { review_score: 2 } }) {
      id label ... on ReviewRecord { reviewScore }
    }
    updateNode(id: "7", input: { properties: { review_score: 3 } }) { name ... on ReviewRecord { reviewScore } }
    createTicket(input: { project: "example", summary: "Task", properties: { customKey: true } })
    updateTicket(code: "Example-1", input: { properties: { customKey: false } })
  }` });
  assert.equal(result.errors, undefined);
  assert.deepEqual(JSON.parse(JSON.stringify(result.data)), {
    createNode: { id: '7', label: 'review_record', reviewScore: 2 },
    updateNode: { name: 'Report', reviewScore: 3 },
    createTicket: { code: 'example-1' }, updateTicket: { code: 'example-1' }
  });
  assert.deepEqual(JSON.parse(JSON.stringify(requests)), [
    ['POST', '/api/property-graph/nodes', { label: 'review_record', name: 'Report', properties: { review_score: 2 } }],
    ['PATCH', '/api/property-graph/nodes/7', { properties: { review_score: 3 } }],
    ['POST', '/api/tickets', { project: 'example', summary: 'Task', properties: { customKey: true } }],
    ['PATCH', '/api/tickets/example-1', { properties: { customKey: false } }]
  ]);
});

test('a scoped schema exposes only graph operations and discoverable circles', async () => {
  const catalog = { ...ontology, scoped: true, circles: ['reviewers'] };
  const schema = createGraphqlSchema(catalog);
  assert.deepEqual(Object.keys(schema.getQueryType()!.getFields()).sort(),
    ['changeCursor', 'edges', 'node', 'nodes', 'ontology']);
  assert.deepEqual(Object.keys(schema.getMutationType()!.getFields()).sort(),
    ['createNode', 'linkNodes', 'updateNode']);
  assert.deepEqual(Object.keys(schema.getSubscriptionType()!.getFields()), ['changes']);
  const result = await graphql({ schema, source: '{ ontology { scoped circles } }' });
  assert.equal(result.errors, undefined);
  assert.deepEqual(JSON.parse(JSON.stringify(result.data)), { ontology: { scoped: true, circles: ['reviewers'] } });
});

test('a required circle property can be absent on another record of the same type', async () => {
  const schema = createGraphqlSchema({ ...ontology, scoped: true });
  const context: GraphqlContext = { ...fixture(), async request(_method, path) {
    if (path.includes('kind=edge')) {
      return { items: [{ id: '10', label: 'discussed_in', name: 'Discussed in',
        from_label: 'ticket', to_label: 'meeting', properties: {} }], total: 1 };
    }
    return { items: [{ id: '1', label: 'ticket', name: 'Example ticket', properties: {} }], total: 1 };
  } };
  const result = await graphql({ schema, contextValue: context, source: `{
    nodes { items { ... on Ticket { summary } } }
    edges { items { ... on DiscussedInTicketToMeetingEdge { segmentIndex } } }
    ontology { nodeKinds { fields { required } } }
  }` });
  assert.equal(result.errors, undefined);
  assert.deepEqual(JSON.parse(JSON.stringify(result.data)), {
    nodes: { items: [{ summary: null }] },
    edges: { items: [{ segmentIndex: null }] },
    ontology: { nodeKinds: [{ fields: [{ required: true }] }, { fields: [{ required: true }] },
      { fields: [] }, { fields: [] }] }
  });
});

test('only scoped node creation accepts circle labels and a writer circle', async () => {
  const schema = createGraphqlSchema({ ...ontology, scoped: true });
  const requests: unknown[][] = [];
  const context: GraphqlContext = { ...fixture(), async request(method, path, body) {
    requests.push([method, path, body]);
    return { id: '1', label: 'ticket', name: 'Example ticket', properties: {} };
  } };
  const source = `mutation {
    createNode(input: { label: "ticket", name: "Example ticket", circleLabels: ["reviewers"], writerCircle: "reviewers" }) { id }
  }`;
  const result = await graphql({ schema, contextValue: context, source });
  assert.equal(result.errors, undefined);
  assert.deepEqual(JSON.parse(JSON.stringify(requests)), [['POST', '/api/property-graph/nodes',
    { label: 'ticket', name: 'Example ticket', circle_labels: ['reviewers'], writer_circle: 'reviewers' }]]);
  const outsideScope = await graphql({ schema: createGraphqlSchema(ontology), contextValue: context, source });
  assert.ok(outsideScope.errors?.length);
  const relabel = await graphql({ schema, contextValue: context, source: `mutation {
    updateNode(id: "1", input: { circleLabels: ["other"] }) { id }
    linkNodes(input: { from: "1", to: "2", label: "discussed_in", circleLabels: ["other"] })
  }` });
  assert.equal(relabel.errors?.length, 2);
  assert.equal(requests.length, 1);
});

test('updating a scoped node routes its opaque UUID to the Hub', async () => {
  const schema = createGraphqlSchema({ ...ontology, scoped: true });
  const id = 'a4d1681d-047a-4f66-87ea-fe69d44db652';
  const context: GraphqlContext = { ...fixture(), async request(method, path, body) {
    assert.deepEqual([method, path, body], ['PATCH', `/api/property-graph/nodes/${id}`, { name: 'Updated ticket' }]);
    return { id, label: 'ticket', name: 'Updated ticket', properties: {} };
  } };
  const result = await graphql({ schema, contextValue: context,
    source: 'mutation Update($id: ID!) { updateNode(id: $id, input: { name: "Updated ticket" }) { id } }',
    variableValues: { id }
  });
  assert.equal(result.errors, undefined);
  assert.deepEqual(JSON.parse(JSON.stringify(result.data)), { updateNode: { id } });
});
