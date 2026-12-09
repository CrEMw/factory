import {
  GraphQLBoolean, GraphQLError, GraphQLFloat, GraphQLInt, GraphQLInterfaceType, GraphQLList,
  GraphQLNonNull, GraphQLObjectType, GraphQLScalarType, GraphQLSchema, GraphQLString, Kind,
  type GraphQLFieldConfigMap, type GraphQLType, getNamedType, isInputObjectType, valueFromASTUntyped
} from 'graphql';
import { domainMutations, domainQueries } from '#lib/server/graphql-operations';
import { decodeNodeId, encodeEdgeId, encodeNodeId, GraphId } from '#lib/server/node-id';

type NodeKind = { name: string; label: string; writable?: boolean; properties: Record<string, unknown> };
type EdgeShape = NodeKind & { from: string; to: string; single: boolean; acyclic: boolean; needs_confirm: boolean };
type OntologyEditScope = { circle: string | null; namespace: string | null; revision: number };

export interface Ontology {
  node_kinds: NodeKind[];
  edge_types: EdgeShape[];
  scoped?: boolean;
  circles?: string[];
  edit_scopes?: OntologyEditScope[];
}

export interface GraphChange {
  cursor: string;
  kind: string;
  nodeId: string;
}

export interface GraphqlContext {
  userId: string;
  request(method: 'GET' | 'POST' | 'PUT' | 'PATCH', path: string, body?: unknown): Promise<unknown>;
  changes(after?: string): AsyncIterable<GraphChange>;
}

type Entity = NodeKind & { id: string; from?: string; to?: string; from_label?: string; to_label?: string };
type Page = { items: Entity[]; total: number };
type Filters = { label?: string; offset?: number; limit?: number; id?: string; node?: string };
type Fields = GraphQLFieldConfigMap<Entity, GraphqlContext>;
type DeclaredProperty = { key: string; field: string; type: string; required: boolean; readOnly: boolean };
type KindMetadata = { graphqlType: string; fields: DeclaredProperty[] };

export const GraphJson = new GraphQLScalarType({
  name: 'JSON',
  serialize: (value) => value,
  parseValue: (value) => value,
  parseLiteral: valueFromASTUntyped
});

function dateTime(value: unknown): string {
  if (typeof value !== 'string' || !/^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:Z|[+-]\d{2}:\d{2})$/.test(value) || !Number.isFinite(Date.parse(value))) {
    throw new GraphQLError('Expected an ISO 8601 date and time with a timezone');
  }
  return value;
}

const GraphDateTime = new GraphQLScalarType({
  name: 'DateTime',
  description: 'An ISO 8601 date and time with a timezone.',
  serialize: dateTime,
  parseValue: dateTime,
  parseLiteral: (ast) => dateTime(ast.kind === Kind.STRING ? ast.value : undefined)
});

const scalars = new Map<string, GraphQLScalarType>([
  ['string', GraphQLString], ['integer', GraphQLInt], ['number', GraphQLFloat],
  ['boolean', GraphQLBoolean], ['datetime', GraphDateTime]
]);

function record(value: unknown): value is Record<string, unknown> {
  return value !== null && typeof value === 'object' && !Array.isArray(value);
}

function kindDefinition(value: unknown): value is NodeKind {
  return record(value) && typeof value.name === 'string' && typeof value.label === 'string' &&
    /^[a-z][a-z_]{1,39}$/.test(value.label) && record(value.properties);
}

function pascalCase(key: string): string {
  return key.split('_').filter(Boolean).map((part) => part[0].toUpperCase() + part.slice(1)).join('');
}

function uniqueName(preferred: string, alternative: string, used: Set<string>): string {
  let name = used.has(preferred) ? alternative : preferred;
  for (let suffix = 2; used.has(name); suffix++) name = `${alternative}${suffix}`;
  used.add(name);
  return name;
}

function propertyFields(definition: NodeKind, base: Fields, scoped: boolean) {
  const used = new Set(Object.keys(base));
  const configs: Fields = Object.create(null);
  const metadata: DeclaredProperty[] = [];
  for (const key of Object.keys(definition.properties).sort()) {
    const descriptor = definition.properties[key];
    if (!/^[A-Za-z][A-Za-z0-9_]{0,99}$/.test(key) || !record(descriptor) || typeof descriptor.type !== 'string') continue;
    const upper = pascalCase(key);
    const field = uniqueName(upper[0].toLowerCase() + upper.slice(1), `property${upper}`, used);
    const scalar = scalars.get(descriptor.type) ?? GraphJson;
    const required = descriptor.required === true;
    configs[field] = {
      type: required && !scoped ? new GraphQLNonNull(scalar) : scalar,
      description: typeof descriptor.description === 'string' ? descriptor.description : undefined,
      deprecationReason: typeof descriptor.deprecationReason === 'string' ? descriptor.deprecationReason : undefined,
      resolve: (entity) => entity.properties && Object.hasOwn(entity.properties, key) ? entity.properties[key] : null
    };
    metadata.push({ key, field, type: descriptor.type, required, readOnly: descriptor.storage === 'native' });
  }
  return { configs, metadata };
}

const pagination = { label: { type: GraphQLString }, offset: { type: GraphQLInt }, limit: { type: GraphQLInt } };
const list = (type: GraphQLObjectType | GraphQLInterfaceType) => new GraphQLNonNull(new GraphQLList(new GraphQLNonNull(type)));

async function graph(context: GraphqlContext, kind: 'node' | 'edge', filters: Filters): Promise<Page> {
  const params = new URLSearchParams({ kind });
  for (const [key, value] of Object.entries(filters)) {
    if (value !== null && value !== undefined) params.set(key, String(value));
  }
  const page = await context.request('GET', `/api/property-graph?${params}`);
  if (!record(page) || !Array.isArray(page.items) || typeof page.total !== 'number') {
    throw new GraphQLError('Hub returned an invalid graph page');
  }
  return { items: page.items, total: page.total };
}

async function nodeById(context: GraphqlContext, id: string | undefined, label?: string): Promise<Entity | null> {
  if (!id) return null;
  const page = await graph(context, 'node', { id });
  const [item] = page.items;
  if (page.total !== 1 || page.items.length !== 1 || (label && item.label !== label)) return null;
  // The graph resolves a Teams part ID to its visible logical transcript.
  return item.id === id || item.label === 'transcript' ? item : null;
}

const entityFields: Fields = {
  id: { type: new GraphQLNonNull(GraphId) },
  name: { type: new GraphQLNonNull(GraphQLString) },
  label: { type: new GraphQLNonNull(GraphQLString) },
  properties: { type: new GraphQLNonNull(GraphJson) }
};
const nodeIdField = { type: new GraphQLNonNull(GraphId), description: 'The opaque Crockford Base32 identifier of a graph node.' };
const nodeFields: Fields = {
  ...entityFields,
  id: { ...nodeIdField, resolve: ({ id }) => encodeNodeId(id) }
};

const DeclaredField = new GraphQLObjectType({ name: 'PropertyDefinition', fields: {
  key: { type: new GraphQLNonNull(GraphQLString) },
  field: { type: new GraphQLNonNull(GraphQLString) },
  type: { type: new GraphQLNonNull(GraphQLString) },
  required: { type: new GraphQLNonNull(GraphQLBoolean) },
  readOnly: { type: new GraphQLNonNull(GraphQLBoolean),
    description: 'The value is supplied by a Hub module and cannot be set in the generic properties object.' }
} });
const typeFields = {
  name: { type: new GraphQLNonNull(GraphQLString) },
  label: { type: new GraphQLNonNull(GraphQLString) },
  graphqlType: { type: new GraphQLNonNull(GraphQLString) },
  fields: { type: list(DeclaredField) },
  properties: { type: new GraphQLNonNull(GraphJson) }
};
const NodeKindType = new GraphQLObjectType({ name: 'NodeKind', fields: {
  ...typeFields,
  writable: { type: new GraphQLNonNull(GraphQLBoolean), resolve: (definition: NodeKind) => definition.writable === true }
} });
const EdgeShapeType = new GraphQLObjectType({ name: 'EdgeType', fields: {
  ...typeFields,
  from: { type: new GraphQLNonNull(GraphQLString) },
  to: { type: new GraphQLNonNull(GraphQLString) },
  single: { type: new GraphQLNonNull(GraphQLBoolean) },
  acyclic: { type: new GraphQLNonNull(GraphQLBoolean) },
  needsConfirm: { type: new GraphQLNonNull(GraphQLBoolean) }
} });
const OntologyEditScopeType = new GraphQLObjectType({ name: 'OntologyEditScope', fields: {
  circle: { type: GraphQLString },
  namespace: { type: GraphQLString },
  revision: { type: new GraphQLNonNull(GraphQLInt) }
} });
const OntologyType = new GraphQLObjectType({ name: 'Ontology', fields: {
  nodeKinds: { type: list(NodeKindType) },
  edgeTypes: { type: list(EdgeShapeType) },
  scoped: { type: new GraphQLNonNull(GraphQLBoolean) },
  circles: { type: new GraphQLNonNull(new GraphQLList(new GraphQLNonNull(GraphQLString))) },
  revision: { type: GraphQLInt, description: 'Current installation-wide revision when editable.' },
  editScopes: { type: list(OntologyEditScopeType) }
} });
const ChangeType = new GraphQLObjectType({ name: 'GraphChange', fields: {
  cursor: { type: new GraphQLNonNull(GraphQLString) },
  kind: { type: new GraphQLNonNull(GraphQLString) },
  nodeId: { ...nodeIdField, resolve: ({ nodeId }: GraphChange) => encodeNodeId(nodeId) }
} });

export function createGraphqlSchema(ontology: Ontology): GraphQLSchema {
  const scoped = ontology?.scoped === true;
  const editScopes = ontology?.edit_scopes ?? [];
  const nodeTypes = new Map<string, GraphQLObjectType>();
  const Node = new GraphQLInterfaceType({ name: 'Node', fields: nodeFields,
    resolveType: (node: Entity) => nodeTypes.get(node.label)?.name ?? 'GenericNode' });
  const queries = scoped ? {} : domainQueries();
  const mutations = domainMutations(Node, scoped, editScopes.length > 0);
  const usedNames = new Set([
    'Node', 'Edge', 'GenericNode', 'GenericEdge', 'NodePage', 'EdgePage', 'Query', 'Mutation', 'Subscription',
    'Ontology', 'OntologyEditScope', 'NodeKind', 'EdgeType', 'PropertyDefinition', 'GraphChange', 'JSON', 'DateTime',
    'String', 'ID', 'Boolean', 'Int', 'Float'
  ]);
  // Persisted labels can collide with names of input objects declared by domain operations.
  function reserve(type: GraphQLType) {
    const named = getNamedType(type);
    if (usedNames.has(named.name)) return;
    usedNames.add(named.name);
    if (isInputObjectType(named)) {
      for (const field of Object.values(named.getFields())) reserve(field.type);
    }
  }
  for (const field of [...Object.values(queries), ...Object.values(mutations)]) {
    reserve(field.type);
    for (const arg of Object.values(field.args ?? {})) reserve(arg.type);
  }
  const edgeTypes = new Map<string, GraphQLObjectType>();
  const uniqueEdge = new Map<string, string | null>();
  const shapeKey = (label: string, from?: string, to?: string) => `${label}:${from ?? ''}:${to ?? ''}`;

  const nodeKinds: (NodeKind & KindMetadata)[] = [];
  for (const definition of Array.isArray(ontology?.node_kinds) ? ontology.node_kinds : []) {
    if (!kindDefinition(definition) || nodeTypes.has(definition.label)) continue;
    const name = pascalCase(definition.label);
    const graphqlType = uniqueName(name, `${name}Node`, usedNames);
    const { configs, metadata } = propertyFields(definition, nodeFields, scoped);
    nodeTypes.set(definition.label, new GraphQLObjectType({ name: graphqlType, interfaces: [Node],
      fields: { ...nodeFields, ...configs } }));
    nodeKinds.push({ ...definition, graphqlType, fields: metadata });
  }

  const edgeFields = (source: GraphQLObjectType | GraphQLInterfaceType = Node, target = source,
    fromLabel?: string, toLabel?: string): Fields => ({
    ...entityFields,
    id: { type: new GraphQLNonNull(GraphId), description: 'The opaque Crockford Base32 identifier of a graph edge.',
      resolve: ({ id }) => encodeEdgeId(id) },
    from: { ...nodeIdField, resolve: ({ from }) => encodeNodeId(from) },
    to: { ...nodeIdField, resolve: ({ to }) => encodeNodeId(to) },
    source: { type: source, resolve: (edge, _, context) => nodeById(context, edge.from, fromLabel) },
    target: { type: target, resolve: (edge, _, context) => nodeById(context, edge.to, toLabel) }
  });
  const Edge = new GraphQLInterfaceType({ name: 'Edge', fields: edgeFields(), resolveType: (edge: Entity) => {
    if (edge.from_label && edge.to_label) {
      return edgeTypes.get(shapeKey(edge.label, edge.from_label, edge.to_label))?.name ?? 'GenericEdge';
    }
    return uniqueEdge.get(edge.label) ?? 'GenericEdge';
  } });
  const shapes = (Array.isArray(ontology?.edge_types) ? ontology.edge_types : []).filter((definition) =>
    kindDefinition(definition) && nodeTypes.has(definition.from) && nodeTypes.has(definition.to) &&
    typeof definition.single === 'boolean' && typeof definition.acyclic === 'boolean' && typeof definition.needs_confirm === 'boolean');
  const edgeKinds: (EdgeShape & KindMetadata & { needsConfirm: boolean })[] = [];
  for (const definition of shapes) {
    const { label, from, to } = definition;
    const key = shapeKey(label, from, to);
    if (edgeTypes.has(key)) continue;
    const name = pascalCase(label);
    const withEndpoints = `${name}${pascalCase(from)}To${pascalCase(to)}Edge`;
    const graphqlType = uniqueName(withEndpoints, `${withEndpoints}Type`, usedNames);
    const base = edgeFields(nodeTypes.get(from), nodeTypes.get(to), from, to);
    const { configs, metadata } = propertyFields(definition, base, scoped);
    edgeTypes.set(key, new GraphQLObjectType({ name: graphqlType, interfaces: [Edge], fields: { ...base, ...configs } }));
    uniqueEdge.set(label, uniqueEdge.has(label) ? null : graphqlType);
    edgeKinds.push({ ...definition, needsConfirm: definition.needs_confirm, graphqlType, fields: metadata });
  }

  const pageType = (name: string, type: GraphQLInterfaceType) => new GraphQLObjectType({ name, fields: {
    items: { type: list(type) }, total: { type: new GraphQLNonNull(GraphQLInt) }
  } });
  return new GraphQLSchema({
    types: [...nodeTypes.values(), ...edgeTypes.values(),
      new GraphQLObjectType({ name: 'GenericNode', interfaces: [Node], fields: nodeFields }),
      new GraphQLObjectType({ name: 'GenericEdge', interfaces: [Edge], fields: edgeFields() })],
    query: new GraphQLObjectType<unknown, GraphqlContext>({ name: 'Query', fields: {
      ...queries,
      ontology: { type: new GraphQLNonNull(OntologyType),
        resolve: () => ({ nodeKinds, edgeTypes: edgeKinds, scoped, circles: ontology?.circles ?? [],
          editScopes, revision: editScopes.find(({ circle }) => circle === null)?.revision }) },
      changeCursor: {
        type: new GraphQLNonNull(GraphQLString),
        description: 'Current cursor for a new changes subscription.',
        resolve: async (_root, _args, context) => (await context.request('GET', '/api/graph-events') as { cursor: string }).cursor
      },
      nodes: { type: new GraphQLNonNull(pageType('NodePage', Node)), args: pagination,
        resolve: (_, filters, context) => graph(context, 'node', filters) },
      node: { type: Node, args: { id: { type: new GraphQLNonNull(GraphId) } },
        resolve: (_, { id }, context) => nodeById(context, decodeNodeId(id, scoped)) },
      edges: { type: new GraphQLNonNull(pageType('EdgePage', Edge)), args: { ...pagination, node: { type: GraphId } },
        resolve: (_, { node, ...filters }, context) => graph(context, 'edge', {
          ...filters, node: node == null ? undefined : decodeNodeId(node, scoped)
        }) }
    } }),
    mutation: new GraphQLObjectType<unknown, GraphqlContext>({ name: 'Mutation', fields: mutations }),
    subscription: new GraphQLObjectType<unknown, GraphqlContext>({ name: 'Subscription', fields: {
      changes: { type: new GraphQLNonNull(ChangeType), args: { after: { type: GraphQLString } },
        subscribe: (_, { after }, context) => context.changes(after ?? undefined), resolve: (change) => change }
    } })
  });
}
