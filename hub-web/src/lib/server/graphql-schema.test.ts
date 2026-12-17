import assert from 'node:assert/strict';
import { test } from 'node:test';
import { graphql, parse, subscribe, type GraphQLInputObjectType } from 'graphql';
import { createGraphqlSchema, type GraphqlContext, type Ontology } from '#lib/server/graphql-schema';
import { decodeNodeId, encodeEdgeId, encodeNodeId } from '#lib/server/node-id';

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
          return { items: [{ id: '["has_transcript", "2", "3"]', name: 'contains', label,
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

test('circle policy bootstrap generates a control-only schema and normalizes record IDs', async () => {
  const context = fixture();
  const scopedEdgeId = 'c2120fa8-ddc3-401a-b247-6ba9756c00fe';
  context.request = async (method, path, body) => {
    assert.equal(method, 'POST');
    assert.equal(path, '/api/ontology/circle-policy');
    assert.deepEqual(JSON.parse(JSON.stringify(body)), { expected_revision: 0, request_key: 'initial-policy', policy: {
      circles: [{ id: 'home', home: true }],
      memberships: [
        { circle: 'home', userId: 'alice', canWrite: true, agentRead: true, agentWrite: true, canSchema: true, isOwner: true },
        { circle: 'home', userId: 'bob', canWrite: true, agentRead: false, canSchema: false, isOwner: false }
      ],
      classifyNodes: [{ recordId: '5998', circleLabels: ['home'], writerCircle: 'home' }],
      classifyEdges: [{ recordId: '10', circleLabels: ['home'], writerCircle: 'home' },
        { recordId: scopedEdgeId, circleLabels: ['home'], writerCircle: 'home' }]
    } });
    return { revision: 1 };
  };
  const schema = createGraphqlSchema({ scoped: true, control_only: true, circle_policy_revision: 0,
    node_kinds: [], edge_types: [] });
  assert.deepEqual(Object.keys(schema.getQueryType()!.getFields()), ['ontology']);
  assert.deepEqual(Object.keys(schema.getMutationType()!.getFields()), ['graphCommand']);
  assert.equal(schema.getSubscriptionType(), undefined);
  assert.equal(schema.getType('Node'), undefined);
  const catalog = await graphql({ schema, source: '{ ontology { circlePolicyRevision commands { name } } }' });
  assert.deepEqual(JSON.parse(JSON.stringify(catalog.data)), { ontology: {
    circlePolicyRevision: 0, commands: [{ name: 'applyCirclePolicy' }]
  } });
  const change = await graphql({ schema, contextValue: context, source: `mutation {
    graphCommand(input: { applyCirclePolicy: { expectedRevision: 0, requestKey: "initial-policy", policy: {
      circles: [{ id: "home", home: true }],
      memberships: [
        { circle: "home", userId: "alice", canWrite: true, agentRead: true, agentWrite: true, canSchema: true, isOwner: true },
        { circle: "home", userId: "bob", canWrite: true, agentRead: false, canSchema: false, isOwner: false }
      ],
      classifyNodes: [{ recordId: "5ve", circleLabels: ["home"], writerCircle: "home" }],
      classifyEdges: [{ recordId: "A", circleLabels: ["home"], writerCircle: "home" },
        { recordId: "${encodeNodeId(scopedEdgeId)}", circleLabels: ["home"], writerCircle: "home" }]
    } } }) { applyCirclePolicy { revision } }
  }` });
  assert.equal(change.errors, undefined);
  assert.deepEqual(JSON.parse(JSON.stringify(change.data)), { graphCommand: { applyCirclePolicy: { revision: 1 } } });
  const ordinary = createGraphqlSchema({ ...ontology, scoped: true, circle_policy_revision: null, member_policy_revision: 7 });
  const commands = ordinary.getType('Graph_CommandInput') as GraphQLInputObjectType;
  assert.ok(commands.getFields().createTicket, 'planning commands stay in a circle schema');
  assert.equal(commands.getFields().applyCirclePolicy, undefined, 'only an authorized operator gets the circle policy command');
  const allowed = await graphql({ schema: ordinary, source: '{ ontology { circlePolicyRevision } }' });
  assert.deepEqual(JSON.parse(JSON.stringify(allowed.data)), { ontology: { circlePolicyRevision: 7 } });
});

test('ontology editors can submit a declarative change through the GraphQL mutation', async () => {
  const definitions = { edgeTypes: [{ label: 'product_owner', from: 'person', to: 'project' }] };
  const context = fixture();
  context.request = async (method, path, body) => {
    assert.equal(method, 'POST');
    assert.equal(path, '/api/ontology');
    assert.deepEqual(body, { scope: null, expected_revision: 3, definitions });
    return { revision: 4, added: 1 };
  };
  const schema = createGraphqlSchema({ ...ontology, edit_scopes: [{ circle: null, namespace: null, revision: 3 }] });
  const result = await graphql({ schema, contextValue: context,
    source: 'mutation($defs: JSON!) { applyOntology(expectedRevision: 3, definitions: $defs) }',
    variableValues: { defs: definitions } });
  assert.equal(result.errors, undefined);
  assert.deepEqual(result.data?.applyOntology, { revision: 4, added: 1 });
  const read = await graphql({ schema, source: '{ ontology { revision } }' });
  assert.equal((read.data?.ontology as { revision: number }).revision, 3);
  assert.equal(createGraphqlSchema(ontology).getMutationType()?.getFields().applyOntology, undefined);
  assert.equal(createGraphqlSchema({ ...ontology, scoped: true })
    .getMutationType()?.getFields().applyOntology, undefined);
  const circleScope = { circle: 'team-one', namespace: 'one', revision: 7 };
  const circleSchema = createGraphqlSchema({ ...ontology, scoped: true, edit_scopes: [circleScope] });
  const scopes = await graphql({ schema: circleSchema, source: '{ ontology { editScopes { circle namespace revision } } }' });
  assert.deepEqual(JSON.parse(JSON.stringify(scopes.data)), { ontology: { editScopes: [circleScope] } });
  assert.ok(circleSchema.getMutationType()?.getFields().applyOntology);
});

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

test('native read-model fields are generated from ontology descriptors', async () => {
  const catalog: Ontology = {
    ...ontology,
    node_kinds: ontology.node_kinds.map(entry => entry.label !== 'ticket' ? entry : {
      ...entry,
      properties: { ...entry.properties, wsjf: { type: 'integer', storage: 'native',
        description: 'WSJF in hundredths.' } }
    })
  };
  const context = fixture();
  const request = context.request;
  context.request = async (method, path, body) => {
    const data = await request(method, path, body) as { items: { label: string; properties: object }[] };
    return { ...data, items: data.items.map(item => item.label !== 'ticket' ? item :
      { ...item, properties: { ...item.properties, wsjf: 333 } }) };
  };
  const schema = createGraphqlSchema(catalog);
  const result = await graphql({ schema, contextValue: context, source: `{
    direct: node(id: "1") { ... on Ticket { wsjf } }
    list: nodes(label: "ticket", limit: 2, offset: 1) { items { ... on Ticket { wsjf } } }
    edges(label: "discussed_in", node: "1") { items { ... on DiscussedInTicketToMeetingEdge { source { wsjf } } } }
    ontology { nodeKinds { label fields { key readOnly storage } } }
    ticket: __type(name: "Ticket") { fields { name description type { kind name } } }
  }` });
  assert.equal(result.errors, undefined);
  const { direct, list, edges, ontology: metadata, ticket } = JSON.parse(JSON.stringify(result.data)) as {
    direct: { wsjf: number };
    list: { items: object[] };
    edges: { items: object[] };
    ontology: { nodeKinds: { label: string; fields: object[] }[] };
    ticket: { fields: { name: string }[] };
  };
  assert.equal(direct.wsjf, 333);
  assert.deepEqual(list, { items: [{ wsjf: 333 }] });
  assert.deepEqual(edges, { items: [{ source: { wsjf: 333 } }] });
  assert.deepEqual(metadata.nodeKinds.find(k => k.label === 'ticket')?.fields,
    [{ key: 'summary', readOnly: false, storage: 'PROPERTIES' }, { key: 'wsjf', readOnly: true, storage: 'NATIVE' }]);
  assert.deepEqual(ticket.fields.find(f => f.name === 'wsjf'),
    { name: 'wsjf', description: 'WSJF in hundredths.', type: { kind: 'SCALAR', name: 'Int' } });
  assert.ok(schema.getMutationType()?.getFields().graphCommand);
  assert.equal(schema.getMutationType()?.getFields().setWsjf, undefined);
  assert.equal(schema.getMutationType()?.getFields().setWsjfScore, undefined);
});

test('domain cases replace the retired GraphQL root fields and are discoverable', async () => {
  const schema = createGraphqlSchema({ ...ontology,
    edge_types: ontology.edge_types.map(e => ({ ...e, linkable: true })),
    edit_scopes: [{ circle: null, namespace: null, revision: 1 }] });
  assert.deepEqual(Object.keys(schema.getQueryType()!.getFields()).sort(),
    ['changeCursor', 'edges', 'graphView', 'node', 'nodeByReference', 'nodes', 'ontology']);
  assert.deepEqual(Object.keys(schema.getMutationType()!.getFields()).sort(),
    ['applyOntology', 'connectNodes', 'createNode', 'disconnectEdge', 'graphCommand', 'setMeetingWriteGrant', 'updateNode', 'writeGraph']);
  assert.deepEqual(Object.keys(schema.getSubscriptionType()!.getFields()), ['changes']);
  const result = await graphql({ schema, source: `{
    ontology { views { name inputType resultType } commands { name inputType resultType } }
    views: __type(name: "Graph_ViewInput") { isOneOf }
    commands: __type(name: "Graph_CommandInput") { isOneOf }
  }` });
  assert.equal(result.errors, undefined);
  const data = JSON.parse(JSON.stringify(result.data));
  assert.equal(data.ontology.views.length, 20);
  assert.equal(data.ontology.commands.length, 9);
  assert.ok(data.ontology.views.some(({ name }: { name: string }) => name === 'meeting'));
  assert.ok(data.ontology.commands.some(({ name }: { name: string }) => name === 'exchangeMailbox'));
  assert.equal(data.views.isOneOf, true);
  assert.equal(data.commands.isOneOf, true);
});

test('graph references use the shared scoped read and keep ticket reference codes intact', async () => {
  const context: GraphqlContext = { ...fixture(), async request(method, path) {
    assert.deepEqual([method, path], ['GET', '/api/property-graph?kind=node&label=ticket&reference=AIM-1026&limit=1']);
    return { items: [{ id: '32', name: 'Example ticket', label: 'ticket', properties: {} }], total: 1 };
  } };
  const result = await graphql({ schema: createGraphqlSchema(ontology), contextValue: context,
    source: '{ nodeByReference(label:"ticket", code:"AIM-1026") { id } }' });
  assert.equal(result.errors, undefined);
  assert.deepEqual(JSON.parse(JSON.stringify(result.data)), { nodeByReference: { id: '010' } });
});

test('lowercase node IDs keep uppercase, decimal and fixed-width Base32 aliases unambiguous', () => {
  for (const [decimal, compact, fixed] of [
    ['10', 'a', 'AAAAAAAAAAAAU'],
    ['32', '010', 'AAAAAAAAAAACA'],
    ['64', '020', 'AAAAAAAAAAAEA'],
    ['4346', '47t', 'AAAAAAAAAAIPU'],
    ['5998', '5ve', 'AAAAAAAAAALW4'],
    ['2677753171990096202', '2aaaaaaaaaaaa', 'EUUUUUUUUUUUU'],
    ['9223372036854775807', '7zzzzzzzzzzzz', 'P777777777776']
  ]) {
    assert.equal(encodeNodeId(decimal), compact);
    for (const id of [decimal, compact, compact.toUpperCase(), fixed]) assert.equal(decodeNodeId(id, false), decimal);
  }
  for (const id of ['0', '01', '0010', '05VE', '5VE=', '8AAAAAAAAAAAA', 'P777777777777']) {
    assert.throws(() => decodeNodeId(id, false), /Invalid node ID/);
  }
  assert.equal(decodeNodeId('5-ve', false), '5998');
  assert.equal(decodeNodeId('o-lO', false), '32');
  assert.equal(decodeNodeId('I', false), '1');
  for (const id of ['i-o', '1-0', `i-${'a'.repeat(12)}`]) {
    assert.throws(() => decodeNodeId(id, false), /Invalid node ID/);
  }
});

test('a UUID with an old RFC spelling gets a distinct canonical Crockford ID', () => {
  const ambiguous = `2${'A'.repeat(25)}`;
  const crockfordUuid = '4a5294a5-294a-5294-a529-4a5294a5294a';
  const oldUuid = 'd0000000-0000-0000-0000-000000000000';
  assert.equal(encodeNodeId(crockfordUuid), `0${ambiguous.toLowerCase()}`);
  assert.equal(decodeNodeId(`0${ambiguous}`, true), crockfordUuid);
  assert.equal(decodeNodeId(`0${ambiguous.toLowerCase()}`, true), crockfordUuid);
  assert.equal(decodeNodeId(`o-${ambiguous.toLowerCase()}`, true), crockfordUuid);
  assert.equal(decodeNodeId(ambiguous, true), oldUuid);
  for (const id of [ambiguous.toLowerCase(), `l-${'a'.repeat(25)}`]) {
    assert.throws(() => decodeNodeId(id, true), /Invalid node ID/);
  }
  assert.equal(decodeNodeId(oldUuid.toUpperCase(), true), oldUuid);
  assert.equal(encodeNodeId('00000000-0000-0000-0000-000000000000'), '0');
  assert.equal(decodeNodeId('0', true), '00000000-0000-0000-0000-000000000000');
  const maxUuid = 'ffffffff-ffff-ffff-ffff-ffffffffffff';
  const maxEncoded = `7${'z'.repeat(25)}`;
  assert.equal(encodeNodeId(maxUuid), maxEncoded);
  assert.equal(decodeNodeId(maxEncoded, true), maxUuid);
  assert.throws(() => decodeNodeId(`8${'Z'.repeat(25)}`, true), /Invalid node ID/);
});

test('scoped GraphQL reads accept historical integer IDs as aliases', async () => {
  const scopedId = '11223344-5566-4777-8888-001122334455';
  const paths: string[] = [];
  const contextValue: GraphqlContext = {
    ...fixture(),
    async request(_, path) {
      paths.push(path);
      const { searchParams } = new URL(path, 'https://example.com');
      return searchParams.get('id') === '5998'
        ? { items: [{ id: scopedId, name: 'Meeting', label: 'meeting', properties: {} }], total: 1 }
        : { items: [], total: 0 };
    }
  };
  const result = await graphql({ schema: createGraphqlSchema({ ...ontology, scoped: true }), contextValue,
    source: '{ node(id: "5ve") { id } edges(node: "AAAAAAAAAALW4") { total } }' });
  assert.equal(result.errors, undefined);
  assert.deepEqual(JSON.parse(JSON.stringify(result.data)), {
    node: { id: encodeNodeId(scopedId) }, edges: { total: 0 }
  });
  assert.ok(paths.some((path) => path.includes('id=5998')));
  assert.ok(paths.some((path) => path.includes('node=5998')));
});

test('fragments, variables and directives select graph data through its scoped endpoints', async () => {
  const result = await graphql({ schema: createGraphqlSchema(ontology), contextValue: fixture(),
    variableValues: { id: 'AAAAAAAAAAAAC', summary: true }, source: `
      query Graph($id: ID!, $summary: Boolean!) {
        nodes(label: "ticket", limit: 2, offset: 1) { total items { id ...TicketFields @include(if: $summary) } }
        node(id: $id) { id }
        hidden: node(id: "AAAAAAAAAAAZG") { id }
        edges(label: "discussed_in", node: $id) { items {
          id from to ... on DiscussedInTicketToMeetingEdge { segmentIndex source { id summary } target { id startsAt } }
        } }
        another: edges(label: "contains", node: "2") { items { id __typename } }
      }
      fragment TicketFields on Ticket { summary }
    ` });
  assert.equal(result.errors, undefined);
  assert.deepEqual(JSON.parse(JSON.stringify(result.data)), {
    nodes: { total: 3, items: [{ id: '1', summary: 'Example ticket' }] },
    node: { id: '1' }, hidden: null,
    edges: { items: [{ id: 'A', from: '1', to: '2', segmentIndex: 4,
      source: { id: '1', summary: 'Example ticket' },
      target: { id: '2', startsAt: '2026-01-02T03:04:05Z' } }] },
    another: { items: [{ id: '01K1TA4VCV5351A3SHSFX', __typename: 'ContainsMeetingToTranscriptEdge' }] }
  });
  const synthetic = await graphql({ schema: createGraphqlSchema({ ...ontology,
    edge_types: ontology.edge_types.map(e => ({ ...e, linkable: true })) }), contextValue: fixture(), source: `mutation {
    disconnectEdge(id: "01k1ta4vcv5351a3shsfx", reason: REMOVED) { id }
  }` });
  assert.match(synthetic.errors?.[0]?.message ?? '', /Read-only edge IDs cannot be unlinked/);
});

test('catalog names cannot override GraphQL built-ins or base fields', async () => {
  const schema = createGraphqlSchema({ node_kinds: [
    { name: 'Query', label: 'query', properties: JSON.parse('{"name":{"type":"boolean"},"__schema":{"type":"string"}}') },
    { name: 'Create Node Input', label: 'create_node_input', properties: {} },
    { name: 'Invalid', label: '__type', properties: {} }
  ], edge_types: [] });
  const result = await graphql({ schema, contextValue: fixture(), source: `{
    ontology { nodeKinds { label graphqlType fields { key field type } } }
  }` });
  assert.equal(result.errors, undefined);
  assert.deepEqual(JSON.parse(JSON.stringify(result.data)), { ontology: { nodeKinds: [
    { label: 'query', graphqlType: 'QueryNode', fields: [{ key: 'name', field: 'propertyName', type: 'boolean' }] },
    { label: 'create_node_input', graphqlType: 'CreateNodeInputNode', fields: [] }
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

test('subscriptions resolve current typed graph records and preserve null for an unavailable node', async () => {
  const context = fixture();
  context.changes = async function* () {
    yield { cursor: '11', kind: 'updated', nodeId: '1' };
    yield { cursor: '12', kind: 'updated', nodeId: '99' };
  };
  const result = await subscribe({ schema: createGraphqlSchema(ontology), contextValue: context,
    document: parse('subscription { changes { cursor nodeId node { ... on Ticket { summary } } } }') });
  assert.ok(Symbol.asyncIterator in result);
  const seen = [];
  for await (const event of result) seen.push(JSON.parse(JSON.stringify(event)));
  assert.deepEqual(seen, [
    { data: { changes: { cursor: '11', nodeId: '1', node: { summary: 'Example ticket' } } } },
    { data: { changes: { cursor: '12', nodeId: '033', node: null } } }
  ]);
});

test('catalog properties generate writable inputs and typed link results', async () => {
  const schema = createGraphqlSchema({
    node_kinds: [...ontology.node_kinds, { name: 'Report', label: 'review_report', writable: true, properties: {
      review_score: { type: 'integer', required: true }, computed_score: { type: 'integer', storage: 'native' }
    } }],
    edge_types: [...ontology.edge_types, { name: 'Review cites', label: 'review_cites',
      from: 'review_report', to: 'ticket', single: false, acyclic: false, needs_confirm: false, linkable: true,
      properties: { note_rank: { type: 'integer', required: true } } }]
  });
  const requests: unknown[][] = [];
  const context: GraphqlContext = { ...fixture(), async request(method, path, body) {
    requests.push([method, path, body]);
    const report = { id: '3', name: 'Report', label: 'review_report', properties: { review_score: 2 } };
    if (method === 'GET') return { items: [report], total: 1 };
    if (path === '/api/property-graph/nodes') return report;
    if (path === '/api/property-graph/nodes/3') return { ...report, properties: { review_score: 4 } };
    assert.match(path, /^\/api\/property-graph\/edges(\?|$)/);
    return { id: '10', label: 'review_cites', name: 'review cites', from: '3', to: '1',
      ...(path.endsWith('?representation=graph') && { from_label: 'review_report', to_label: 'ticket' }),
      properties: { note_rank: 5 } };
  } };
  const result = await graphql({ schema, contextValue: context, source: `mutation {
    createNode(input: { label: "review_report", name: "Report", typedProperties: { review_report: { reviewScore: 2 } } }) {
      id ... on ReviewReport { reviewScore }
    }
    updateNode(id: "3", input: { typedProperties: { review_report: { reviewScore: 4 } } }) { ... on ReviewReport { reviewScore } }
    connectNodes(input: { from: "3", to: "1", label: "review_cites", typedProperties: {
      reviewCitesReviewReportToTicketEdge: { noteRank: 5 }
    } }) { id ... on ReviewCitesReviewReportToTicketEdge { noteRank } }
    compatible: connectNodes(input: { from: "3", to: "1", label: "review_cites", properties: { note_rank: 5 } }) { id }
  }` });
  assert.equal(result.errors, undefined);
  assert.deepEqual(JSON.parse(JSON.stringify(result.data)), {
    createNode: { id: '3', reviewScore: 2 }, updateNode: { reviewScore: 4 },
    connectNodes: { id: 'A', noteRank: 5 }, compatible: { id: 'A' }
  });
  assert.deepEqual(JSON.parse(JSON.stringify(requests.filter(([method]) => method !== 'GET').map(([, , body]) => body))), [
    { label: 'review_report', name: 'Report', properties: { review_score: 2 } },
    { properties: { review_score: 4 } },
    { from: '3', to: '1', label: 'review_cites', properties: { note_rank: 5 },
      expected_from_label: 'review_report', expected_to_label: 'ticket' },
    { from: '3', to: '1', label: 'review_cites', properties: { note_rank: 5 },
      expected_from_label: null, expected_to_label: null }
  ]);
  requests.length = 0;
  for (const [source, expected] of [
    ['typedProperties: { review_report: { computedScore: 1 } }', /computedScore/],
    ['typedProperties: { review_report: { reviewScore: "2" } }', /cannot represent/],
    ['properties: {}, typedProperties: { review_report: { reviewScore: 2 } }', /either properties or typedProperties/]
  ] as const) {
    const write = await graphql({ schema, contextValue: context, source: `mutation {
      createNode(input: { label: "review_report", name: "Report", ${source} }) { id }
    }` });
    assert.match(write.errors?.[0]?.message ?? '', expected);
  }
  assert.deepEqual(requests, []);
});

test('graph records and generated commands share the authenticated mutation contract', async () => {
  const schema = createGraphqlSchema({ ...ontology, edge_types: ontology.edge_types.map(e => ({ ...e, linkable: true })),
    node_kinds: [...ontology.node_kinds,
    { name: 'Review Record', label: 'review_record', properties: { review_score: { type: 'integer', required: true } } }
  ] });
  const requests: unknown[][] = [];
  const context: GraphqlContext = { ...fixture(), async request(method, path, body) {
    requests.push([method, path, body]);
    const node = { id: '9223372036854775807', name: 'Report', label: 'review_record' };
    if (path === '/api/property-graph/nodes') return { ...node, properties: { review_score: 2 } };
    if (path === '/api/property-graph/nodes/9223372036854775807') return { ...node, properties: { review_score: 3 } };
    if (path === '/api/property-graph/edges?representation=graph') return { id: '10', from: '5998', to: '32', label: 'discussed_in', properties: {} };
    return { code: 'example-1' };
  } };
  const result = await graphql({ schema, contextValue: context, source: `mutation {
    createNode(input: { label: "review_record", name: "Report", properties: { review_score: 2 } }) {
      id label ... on ReviewRecord { reviewScore }
    }
    updateNode(id: "P777777777776", input: { properties: { review_score: 3 } }) { id name ... on ReviewRecord { reviewScore } }
    connectNodes(input: { from: "5VE", to: "010", label: "discussed_in" }) { id from to properties }
    create: graphCommand(input: { createTicket: { input: { project: "example", summary: "Task", properties: { customKey: true } } } }) { createTicket { code } }
    update: graphCommand(input: { updateTicket: { code: "Example-1", input: { properties: { customKey: false } } } }) { updateTicket { code } }
  }` });
  assert.equal(result.errors, undefined);
  assert.deepEqual(JSON.parse(JSON.stringify(result.data)), {
    createNode: { id: '7zzzzzzzzzzzz', label: 'review_record', reviewScore: 2 },
    updateNode: { id: '7zzzzzzzzzzzz', name: 'Report', reviewScore: 3 },
    connectNodes: { id: 'A', from: '5ve', to: '010', properties: {} },
    create: { createTicket: { code: 'example-1' } }, update: { updateTicket: { code: 'example-1' } }
  });
  assert.deepEqual(JSON.parse(JSON.stringify(requests)), [
    ['POST', '/api/property-graph/nodes', { label: 'review_record', name: 'Report', properties: { review_score: 2 } }],
    ['PATCH', '/api/property-graph/nodes/9223372036854775807', { properties: { review_score: 3 } }],
    ['POST', '/api/property-graph/edges?representation=graph', { from: '5998', to: '32', label: 'discussed_in',
      expected_from_label: null, expected_to_label: null }],
    ['POST', '/api/tickets', { project: 'example', summary: 'Task', properties: { customKey: true } }],
    ['PATCH', '/api/tickets/example-1', { properties: { customKey: false } }]
  ]);
});

test('a scoped schema exposes graph and domain operations and discoverable circles', async () => {
  const catalog = { ...ontology, scoped: true, circles: ['reviewers'] };
  const schema = createGraphqlSchema(catalog);
  assert.deepEqual(Object.keys(schema.getQueryType()!.getFields()).sort(),
    ['changeCursor', 'edges', 'graphView', 'node', 'nodeByReference', 'nodes', 'ontology']);
  assert.deepEqual(Object.keys(schema.getMutationType()!.getFields()).sort(),
    ['createNode', 'graphCommand', 'updateNode', 'writeGraph']);
  const current = createGraphqlSchema({ ...catalog, edge_types: catalog.edge_types.map(edge => ({ ...edge, linkable: true })) });
  assert.ok(current.getMutationType()!.getFields().connectNodes);
  assert.ok(current.getMutationType()!.getFields().disconnectEdge);
  assert.deepEqual(Object.keys(schema.getSubscriptionType()!.getFields()), ['changes']);
  const result = await graphql({ schema, source: '{ ontology { scoped circles } }' });
  assert.equal(result.errors, undefined);
  assert.deepEqual(JSON.parse(JSON.stringify(result.data)), { ontology: { scoped: true, circles: ['reviewers'] } });
});

test('importPrivateTranscript uses the authenticated context for an existing meeting', async () => {
  const transcript = {
    externalId: 'personal-example',
    segments: [{ startMs: 0, endMs: 100, text: 'Example private note' }]
  };
  const context = { ...fixture(), async request(method, path, body) {
    assert.equal(method, 'POST');
    assert.equal(path, '/api/meetings/planning/first/private-transcripts');
    assert.deepEqual(body, {
      external_id: 'personal-example',
      segments: [{ start_ms: 0, end_ms: 100, text: 'Example private note' }]
    });
    return { series: 'planning', occurrence: 'first', capture_id: 'personal:example',
      node_id: '5998', unmatched_tickets: [] };
  } } satisfies GraphqlContext;
  const result = await graphql({ schema: createGraphqlSchema(ontology), contextValue: context,
    variableValues: { transcript }, source: `
      mutation($transcript: GraphDomain_PrivateTranscriptInput!) {
        graphCommand(input: { importPrivateTranscript: { series: "planning", occurrence: "first", transcript: $transcript } }) {
          importPrivateTranscript { series occurrence captureId nodeId unmatchedTickets { legacyId } }
        }
      }` });
  assert.equal(result.errors, undefined);
  assert.deepEqual(JSON.parse(JSON.stringify(result.data)), { graphCommand: {
    importPrivateTranscript: { series: 'planning', occurrence: 'first', captureId: 'personal:example',
      nodeId: '5ve', unmatchedTickets: [] }
  } });
});

test('importMeeting forwards the existing meeting payload with a stable occurrence key', async () => {
  const series = 'planning:review';
  const iCalUid = ' calendar+id ';
  const occurrence = '2f1ba43aa13243b914b836b9ca808ad8fab3a60fdbf316751fe2706e8734b52c';
  const snapshot = {
    title: 'Planning', startsAt: '2026-01-02T03:04:05Z', seriesRevision: 2,
    captures: [{ source: 'teams', externalId: 'Transcript-1', segments: [{ startMs: 0, endMs: 1000, text: 'Hello' }] }],
    ticketLinks: [{ legacyId: 'SOURCE-1', relation: 'mentioned_in', captureId: 'Transcript-1', segmentIndex: 0 }],
    properties: [{ key: 'source', value: { canonicalCase: true } }]
  };
  const requests: unknown[][] = [];
  const unmatched = { legacy_id: 'SOURCE-1', relation: 'mentioned_in', capture_id: 'Transcript-1', segment_index: 0 };
  const context: GraphqlContext = { ...fixture(), async request(method, path, body) {
    requests.push([method, path, body]);
    return { series, occurrence, node_id: '10', unmatched_tickets: [{ ...unmatched, start_ms: 0 }] };
  } };
  const source = `mutation Import($series: String!, $iCalUid: String!, $snapshot: GraphDomain_MeetingSnapshotInput!) {
    graphCommand(input: { importMeeting: { series: $series, iCalUid: $iCalUid, snapshot: $snapshot } }) {
      importMeeting { series occurrence nodeId unmatchedTickets { legacyId relation captureId segmentIndex startMs } }
    }
  }`;
  const execute = (args = {}, scoped = false) => graphql({ schema: createGraphqlSchema({ ...ontology, scoped }),
    contextValue: context, source, variableValues: { series, iCalUid, snapshot, ...args } });
  const result = await execute();
  assert.equal(result.errors, undefined);
  assert.deepEqual(JSON.parse(JSON.stringify(result.data)), { graphCommand: {
    importMeeting: { series, occurrence, nodeId: 'a', unmatchedTickets: [{ ...snapshot.ticketLinks[0], startMs: 0 }] }
  } });

  for (const invalid of ['', ' \t ', '\u00e9'.repeat(513)]) {
    assert.match((await execute({ iCalUid: invalid })).errors?.[0]?.message ?? '', /Invalid iCalUid/);
  }
  assert.match((await execute({ series: '..' })).errors?.[0]?.message ?? '', /Invalid meeting identifier/);
  assert.match((await execute({}, true)).errors?.map(error => error.message).join() ?? '', /unknown field "importMeeting"/);
  assert.deepEqual(requests, [['PUT', `/api/meetings/planning%3Areview/${occurrence}`, {
    title: 'Planning', starts_at: '2026-01-02T03:04:05Z', series_revision: 2,
    captures: [{ source: 'teams', external_id: 'Transcript-1', segments: [{ start_ms: 0, end_ms: 1000, text: 'Hello' }] }],
    ticket_links: [unmatched], properties: snapshot.properties
  }]]);
});

test('writeGraph uses one generic request for typed meeting evidence and batch-local endpoints', async () => {
  const schema = createGraphqlSchema({
    node_kinds: [...ontology.node_kinds, { name: 'Meeting Action', label: 'meeting_action', writable: true,
      properties: { description: { type: 'string', required: true } } }],
    edge_types: [...ontology.edge_types, { name: 'Recorded in', label: 'recorded_in',
      from: 'meeting_action', to: 'meeting', single: false, acyclic: false, needs_confirm: false, linkable: true,
      properties: {} }]
  });
  const requests: unknown[][] = [];
  const context: GraphqlContext = { ...fixture(), async request(method, path, body) {
    requests.push([method, path, body]);
    return {
      nodes: [{ id: '14', name: 'Verify the rollout', label: 'meeting_action',
        properties: { description: 'Check the deployed service.' } }],
      edges: [
        { id: '20', label: 'recorded_in', from: '14', to: '5998', from_label: 'meeting_action', to_label: 'meeting',
          properties: {} },
        { id: '21', label: 'discussed_in', from: '32', to: '5998', from_label: 'ticket', to_label: 'meeting',
          properties: { segment_index: 11 } }
      ]
    };
  } };
  const result = await graphql({ schema, contextValue: context, source: `mutation {
    writeGraph(input: {
      nodes: [{ label: "meeting_action", name: "Verify the rollout", key: "verify-rollout", ref: "action",
        parent: "5VE", expectedRevision: 2, typedProperties: { meeting_action: { description: "Check the deployed service." } },
        evidence: { captureId: "part-2", segmentIndex: 11 } }]
      edges: [
        { from: { ref: "action" }, to: { id: "5VE" }, label: "recorded_in", expectedRevision: 2 }
        { from: { id: "010" }, to: { id: "5VE" }, label: "discussed_in", expectedRevision: 2,
          evidence: { captureId: "part-2", segmentIndex: 11 } }
      ]
    }) {
      nodes { id label ... on MeetingAction { description } }
      edges { id label from to ... on DiscussedInTicketToMeetingEdge { segmentIndex } }
    }
  }` });
  assert.equal(result.errors, undefined);
  assert.deepEqual(JSON.parse(JSON.stringify(result.data)), { writeGraph: {
    nodes: [{ id: 'e', label: 'meeting_action', description: 'Check the deployed service.' }],
    edges: [
      { id: 'M', label: 'recorded_in', from: 'e', to: '5ve' },
      { id: 'N', label: 'discussed_in', from: '010', to: '5ve', segmentIndex: 11 }
    ]
  } });
  assert.deepEqual(requests, [['POST', '/api/property-graph/write', {
    nodes: [{ label: 'meeting_action', name: 'Verify the rollout', key: 'verify-rollout', ref: 'action', parent: '5998',
      properties: { description: 'Check the deployed service.' }, expected_revision: 2,
      evidence: { capture_id: 'part-2', segment_index: 11 } }],
    edges: [
      { from: { ref: 'action' }, to: { id: '5998' }, label: 'recorded_in', expected_revision: 2 },
      { from: { id: '32' }, to: { id: '5998' }, label: 'discussed_in', expected_revision: 2,
        evidence: { capture_id: 'part-2', segment_index: 11 } }
    ]
  }]]);
  assert.equal(Object.hasOwn(schema.getMutationType()!.getFields(), 'addMeetingKnowledge'), false);
});

test('normal node writes accept directory-backed person records only for global graph administrators', async () => {
  const requests: unknown[][] = [];
  const person = { label: 'person', name: 'Alice', id: '14', properties: {} };
  const context: GraphqlContext = { ...fixture(), async request(method, path, body) {
    requests.push([method, path, body]);
    return path.endsWith('/write') ? { nodes: [person], edges: [] } : person;
  } };
  const tenantId = '12345678-4321-4321-8321-000000000001';
  const objectId = '12345678-4321-4321-8321-000000000002';
  const input = `{ label: "person", name: "Alice", directoryIdentity: { tenantId: "${tenantId}", objectId: "${objectId}" } }`;
  const source = `mutation {
    createNode(input: ${input}) { id label }
    writeGraph(input: { nodes: [${input}] }) { nodes { id label } }
  }`;
  const edit_scopes = [{ circle: null, namespace: null, revision: 1 }];
  const settings = { ...ontology, node_kinds: [...ontology.node_kinds, { name: 'Person', label: 'person', properties: {} }] };
  for (const denied of [settings, { ...settings, scoped: true, edit_scopes }]) {
    const result = await graphql({ schema: createGraphqlSchema(denied), contextValue: context, source });
    assert.match(result.errors?.[0]?.message ?? '', /unknown field "directoryIdentity"/);
  }
  const result = await graphql({ schema: createGraphqlSchema({ ...settings, edit_scopes }), contextValue: context, source });
  assert.equal(result.errors, undefined);
  const record = { label: 'person', name: 'Alice', directory_identity: { tenant_id: tenantId, object_id: objectId } };
  assert.deepEqual(requests, [
    ['POST', '/api/property-graph/nodes', record],
    ['POST', '/api/property-graph/write', { nodes: [record], edges: [] }]
  ]);
  assert.deepEqual(JSON.parse(JSON.stringify(result.data)), {
    createNode: { id: 'e', label: 'person' }, writeGraph: { nodes: [{ id: 'e', label: 'person' }] }
  });
});

test('only global graph administrators get the occurrence grant mutation', async () => {
  const requests: unknown[][] = [];
  const context: GraphqlContext = { ...fixture(), async request(method, path, body) {
    requests.push([method, path, body]);
    return { enabled: false, changed: true };
  } };
  const source = 'mutation { setMeetingWriteGrant(meeting: "e", person: "4", enabled: false) }';
  const scopes = [{ circle: null, namespace: null, revision: 1 }];
  for (const settings of [ontology, { ...ontology, scoped: true, edit_scopes: scopes }]) {
    const result = await graphql({ schema: createGraphqlSchema(settings), contextValue: context, source });
    assert.match(result.errors?.[0]?.message ?? '', /Cannot query field "setMeetingWriteGrant"/);
  }
  const result = await graphql({ schema: createGraphqlSchema({ ...ontology, edit_scopes: scopes }), contextValue: context, source });
  assert.equal(result.errors, undefined);
  assert.deepEqual(requests, [['POST', '/api/property-graph/meeting-write-grants', { meeting: '14', person: '4', enabled: false }]]);
});

test('setPrivateTranscriptEmbedding patches only the identified private capture', async () => {
  const requests: unknown[][] = [];
  const vector = { sourceSha256: 'a'.repeat(64), embedding: [0.25, 0.75] };
  const context: GraphqlContext = { ...fixture(), async request(method, path, body) {
    requests.push([method, path, body]);
    return { node_id: '14', dimensions: 2 };
  } };
  const result = await graphql({ schema: createGraphqlSchema(ontology), contextValue: context,
    source: `mutation Set($vector: GraphDomain_PrivateTranscriptEmbeddingInput!) {
      graphCommand(input: { setPrivateTranscriptEmbedding: { series: "planning", occurrence: "first", capture: "E", vector: $vector } }) {
        setPrivateTranscriptEmbedding { nodeId dimensions }
      }
    }`, variableValues: { vector } });
  assert.equal(result.errors, undefined);
  assert.deepEqual(JSON.parse(JSON.stringify(result.data)), {
    graphCommand: { setPrivateTranscriptEmbedding: { nodeId: 'e', dimensions: 2 } }
  });
  assert.deepEqual(requests, [['PATCH', '/api/meetings/planning/first/private-transcripts/14/embedding', {
    source_sha256: vector.sourceSha256, embedding: vector.embedding
  }]]);
});

test('a Teams part ID resolves to the same transcript and meeting reads encode its node IDs', async () => {
  const context: GraphqlContext = { ...fixture(), async request(method, path) {
    assert.equal(method, 'GET');
    const url = new URL(path, 'https://example.com');
    if (url.pathname === '/api/property-graph') {
      assert.equal(url.searchParams.get('id'), '101');
      return { total: 1, items: [{ id: '100', label: 'transcript', name: 'Teams', properties: {} }] };
    }
    assert.equal(url.pathname, '/api/meetings/planning/first');
    assert.equal(url.searchParams.get('segment_offset'), '1');
    return { captures: [{ node_id: '100', parts: [{ node_id: '100' }, { node_id: '101' }],
      segments: [{ capture_id: 'part-b', segment_index: 0, start_ms: 10 }] }] };
  } };
  const result = await graphql({ schema: createGraphqlSchema(ontology), contextValue: context,
    variableValues: { id: encodeNodeId('101') }, source: `query($id: ID!) {
      node(id: $id) { id label }
      graphView(input: { meeting: { series: "planning", occurrence: "first", includeTranscript: true, segmentOffset: 1 } }) {
        meeting { captures { nodeId parts { nodeId } segments { captureId segmentIndex startMs } } }
      }
    }` });
  assert.equal(result.errors, undefined);
  assert.deepEqual(JSON.parse(JSON.stringify(result.data)), {
    node: { id: encodeNodeId('100'), label: 'transcript' },
    graphView: { meeting: { captures: [{ nodeId: encodeNodeId('100'),
      parts: [{ nodeId: encodeNodeId('100') }, { nodeId: encodeNodeId('101') }],
      segments: [{ captureId: 'part-b', segmentIndex: 0, startMs: 10 }] }] } }
  });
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
  const schema = createGraphqlSchema({ ...ontology, scoped: true,
    edge_types: ontology.edge_types.map(e => ({ ...e, linkable: true })) });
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
    connectNodes(input: { from: "1", to: "2", label: "discussed_in", circleLabels: ["other"] }) { id }
  }` });
  assert.equal(relabel.errors?.length, 2);
  assert.equal(requests.length, 1);
});

test('a scoped writer disconnects an edge by its scoped ID', async () => {
  const schema = createGraphqlSchema({ ...ontology, scoped: true,
    edge_types: ontology.edge_types.map(e => ({ ...e, linkable: true })) });
  const edgeId = 'c2120fa8-ddc3-401a-b247-6ba9756c00fe';
  const requests: unknown[][] = [];
  const context: GraphqlContext = { ...fixture(), async request(method, path, body) {
    requests.push([method, path, body]);
    return { id: edgeId, changed: true };
  } };
  const result = await graphql({ schema, contextValue: context, source: `mutation {
    disconnectEdge(id: "${encodeEdgeId(edgeId)}", reason: REMOVED) { id changed }
  }` });
  assert.equal(result.errors, undefined);
  assert.deepEqual(JSON.parse(JSON.stringify(result.data)), { disconnectEdge: { id: encodeEdgeId(edgeId), changed: true } });
  assert.deepEqual(requests, [['PATCH', `/api/property-graph/edges/${edgeId}`, { reason: 'removed' }]]);
});

test('scoped queries, mutations and subscriptions publish lowercase node IDs and accept old inputs', async () => {
  const schema = createGraphqlSchema({ ...ontology, scoped: true,
    edge_types: ontology.edge_types.map(e => ({ ...e, linkable: true })) });
  const id = 'a4d1681d-047a-4f66-87ea-fe69d44db652';
  const publicId = '54t5m1t13t9xk8ftqyd7a4vdjj';
  const edgeId = publicId.toUpperCase();
  const oldId = 'UTIWQHIEPJHWNB7K7ZU5ITNWKI';
  const target = '00000000-0000-0000-0000-000000000001';
  const edge = { id, from: id, to: target, label: 'discussed_in', name: 'Discussed in', properties: {} };
  const context: GraphqlContext = { userId: 'alice', async request(method, path, body) {
    const item = { id, label: 'ticket', name: 'Updated ticket', properties: {} };
    if (method === 'GET') {
      if (path === `/api/property-graph?kind=node&id=${id}`) return { items: [item], total: 1 };
      assert.equal(path, `/api/property-graph?kind=edge&node=${id}`);
      return { items: [edge], total: 1 };
    }
    if (method === 'POST') {
      assert.deepEqual([path, body], ['/api/property-graph/edges?representation=graph', { from: id, to: target, label: 'discussed_in',
        expected_from_label: null, expected_to_label: null }]);
      return edge;
    }
    assert.deepEqual([method, path, body], ['PATCH', `/api/property-graph/nodes/${id}`, { name: 'Updated ticket' }]);
    return item;
  }, async *changes() { yield { nodeId: id, cursor: '11', kind: 'updated' }; } };
  const result = await graphql({ schema, contextValue: context,
    source: 'mutation Update($id: ID!) { updateNode(id: $id, input: { name: "Updated ticket" }) { id } }',
    variableValues: { id: publicId.toUpperCase() }
  });
  assert.equal(result.errors, undefined);
  assert.deepEqual(JSON.parse(JSON.stringify(result.data)), { updateNode: { id: publicId } });
  const node = await graphql({ schema, contextValue: context, source: 'query Read($id: ID!) { node(id: $id) { id } }',
    variableValues: { id: oldId } });
  assert.equal(node.errors, undefined);
  assert.deepEqual(JSON.parse(JSON.stringify(node.data)), { node: { id: publicId } });
  const links = await graphql({ schema, contextValue: context,
    source: 'query Edges($id: ID!) { edges(node: $id) { items { id from to } } }',
    variableValues: { id: publicId } });
  assert.equal(links.errors, undefined);
  assert.deepEqual(JSON.parse(JSON.stringify(links.data)), { edges: { items: [{ id: edgeId, from: publicId, to: '1' }] } });
  const joined = await graphql({ schema, contextValue: context, source: `mutation {
    connectNodes(input: { from: "${publicId}", to: "1", label: "discussed_in" }) { id from to label name properties }
  }` });
  assert.equal(joined.errors, undefined);
  assert.deepEqual(JSON.parse(JSON.stringify(joined.data?.connectNodes)), { ...edge, id: edgeId, from: publicId, to: '1' });
  const stream = await subscribe({ schema, contextValue: context, document: parse('subscription { changes { nodeId } }') });
  assert.ok(Symbol.asyncIterator in stream);
  for await (const event of stream) {
    assert.deepEqual(JSON.parse(JSON.stringify(event)), { data: { changes: { nodeId: publicId } } });
  }
  const bad = await graphql({ schema, contextValue: context,
    source: `{ wrongWidth: node(id: "${'Z'.repeat(28)}") { id }
      badPadding: node(id: "UTIWQHIEPJHWNB7K7ZU5ITNWKJ") { id } }` });
  assert.deepEqual(bad.errors?.map(({ message }) => message), ['Invalid node ID', 'Invalid node ID']);
});

test('read-only GraphQL still identifies the writable Datalog namespace without operator commands', async () => {
  const previous = process.env.HUB_GRAPHQL_READ_ONLY;
  process.env.HUB_GRAPHQL_READ_ONLY = 'true';
  try {
    const team = { circle: 'team', namespace: 'team', revision: 1 };
    const schema = createGraphqlSchema({ ...ontology, scoped: true, member_policy_revision: 5,
      edit_scopes: [team, { circle: null, namespace: null, revision: 7 }] });
    assert.equal(schema.getMutationType(), undefined);
    const result = await graphql({ schema, source:
      '{ ontology { circlePolicyRevision editScopes { circle namespace revision } commands { name } } }' });
    assert.deepEqual(JSON.parse(JSON.stringify(result.data)), { ontology: {
      circlePolicyRevision: 5, editScopes: [team], commands: []
    } });
  } finally {
    if (previous === undefined) delete process.env.HUB_GRAPHQL_READ_ONLY;
    else process.env.HUB_GRAPHQL_READ_ONLY = previous;
  }
});
