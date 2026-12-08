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
