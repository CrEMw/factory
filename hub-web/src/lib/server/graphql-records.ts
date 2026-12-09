import {
  GraphQLError, GraphQLInputObjectType, GraphQLInt, GraphQLList, GraphQLNonNull, GraphQLString,
  type GraphQLFieldConfigMap, type GraphQLInputFieldConfigMap, type GraphQLInputType, type GraphQLInterfaceType
} from 'graphql';
import { GraphJson, type GraphqlContext } from '#lib/server/graphql-schema';
import { decodeNodeId, encodeEdgeId, encodeNodeId, GraphId } from '#lib/server/node-id';

export type WritableProperty = { key: string; field: string; type: GraphQLInputType };
export type WritableKind = {
  label: string;
  graphqlType: string;
  from?: string;
  to?: string;
  writeFields: WritableProperty[];
};

function typedInputs(name: string, kinds: WritableKind[], keyFor: (kind: WritableKind) => string) {
  const entries = kinds.filter(kind => kind.writeFields.length > 0).map(kind => [keyFor(kind), kind] as const);
  const definitions = new Map(entries);
  const fields = Object.fromEntries(entries.map(([key, kind]) => [key, { type: new GraphQLInputObjectType({
    name: `Graph_${kind.graphqlType}_Properties`,
    fields: Object.fromEntries(kind.writeFields.map(field => [field.field, { type: field.type }]))
  }) }]));
  const typedProperties: GraphQLInputFieldConfigMap = entries.length === 0 ? {} : {
    typedProperties: { type: new GraphQLInputObjectType({ name, fields, isOneOf: true }) }
  };
  return { typedProperties, definitions };
}

function writeProperties(input: Record<string, unknown>, definitions: Map<string, WritableKind>):
  { body: Record<string, unknown>; kind?: WritableKind } {
  const { typedProperties, ...body } = input;
  if (typedProperties == null) return { body };
  if (body.properties !== undefined) throw new GraphQLError('Supply either properties or typedProperties');
  const [[key, values]] = Object.entries(typedProperties) as [string, Record<string, unknown>][];
  const kind = definitions.get(key);
  if (!kind) throw new GraphQLError('Unknown writable graph type');
  const properties = Object.fromEntries(kind.writeFields.flatMap(({ key, field }) =>
    Object.hasOwn(values, field) ? [[key, values[field]]] : []));
  return { body: { ...body, properties }, kind };
}

export function recordMutations(
  node: GraphQLInterfaceType, edge: GraphQLInterfaceType, scoped: boolean, canEditOntology: boolean,
  nodes: WritableKind[], edges: (WritableKind & { linkable?: boolean })[],
  nodeLabel: (context: GraphqlContext, id: string) => Promise<string | undefined>
): GraphQLFieldConfigMap<unknown, GraphqlContext> {
  const nodeInput = typedInputs('Graph_NodePropertiesInput', nodes, ({ label }) => label);
  const connectSupported = edges.some(({ linkable }) => typeof linkable === 'boolean');
  const edgeInput = typedInputs('Graph_EdgePropertiesInput', edges.filter(({ linkable }) => linkable === true), ({ graphqlType }) =>
    graphqlType[0].toLowerCase() + graphqlType.slice(1));
  const name = { type: GraphQLString };
  const required = { type: new GraphQLNonNull(GraphQLString) };
  const id = { type: new GraphQLNonNull(GraphId) };
  const label = required;
  const properties = { type: GraphJson };
  const linkFields = { from: id, to: id, label, name, state: name, properties };
  const input = (type: GraphQLInputObjectType) => ({ type: new GraphQLNonNull(type) });
  const linkBody = (body: Record<string, unknown>) => ({
    ...body, from: decodeNodeId(body.from, scoped), to: decodeNodeId(body.to, scoped)
  });
  return {
    createNode: { type: node, args: { input: input(new GraphQLInputObjectType({
      name: 'CreateNodeInput', fields: { label, name: required, properties, ...nodeInput.typedProperties,
        ...(scoped && { circleLabels: { type: new GraphQLList(new GraphQLNonNull(GraphQLString)) }, writerCircle: name })
      }
    })) }, resolve: (_, { input }, context) => {
      const { body, kind } = writeProperties(input, nodeInput.definitions);
      if (kind && kind.label !== body.label) throw new GraphQLError('Typed properties do not match the node label');
      const { circleLabels, writerCircle, ...fields } = body;
      return context.request('POST', '/api/property-graph/nodes', {
        ...fields,
        ...(circleLabels !== undefined && { circle_labels: circleLabels }),
        ...(writerCircle !== undefined && { writer_circle: writerCircle })
      });
    } },
    updateNode: { type: node, args: { id, input: input(new GraphQLInputObjectType({
      name: 'UpdateNodeInput', fields: { name, properties, ...nodeInput.typedProperties }
    })) }, async resolve(_, { id, input }, context) {
      const { body, kind } = writeProperties(input, nodeInput.definitions);
      const key = decodeNodeId(id, scoped);
      if (kind && kind.label !== await nodeLabel(context, key)) {
        throw new GraphQLError('Typed properties do not match a visible node');
      }
      return context.request('PATCH', `/api/property-graph/nodes/${key}`, body);
    } },
    ...(connectSupported && { connectNodes: { type: edge, args: { input: input(new GraphQLInputObjectType({
      name: 'Graph_ConnectNodesInput', fields: { ...linkFields, ...edgeInput.typedProperties }
    })) }, resolve: (_, { input }, context) => {
      const { body, kind } = writeProperties(input, edgeInput.definitions);
      if (kind && kind.label !== body.label) throw new GraphQLError('Typed properties do not match the edge label');
      // Old Hub replicas reject these keys before writing, even when no typed properties were supplied.
      return context.request('POST', '/api/property-graph/edges?representation=graph', {
        ...linkBody(body), expected_from_label: kind?.from ?? null, expected_to_label: kind?.to ?? null
      });
    } } }),
    linkNodes: { type: GraphJson, deprecationReason: connectSupported ? 'Use connectNodes to select typed edge fields.' : undefined,
      args: { input: input(new GraphQLInputObjectType({ name: 'LinkNodesInput', fields: linkFields })) },
      async resolve(_, { input }, context) {
        const { id, from, to, ...fields } = await context.request(
          'POST', '/api/property-graph/edges', linkBody(input)) as Record<string, unknown>;
        return { ...fields, id: encodeEdgeId(id), from: encodeNodeId(from), to: encodeNodeId(to) };
      }
    },
    ...(canEditOntology && {
      applyOntology: { type: GraphJson, args: {
        circle: { ...name, description: 'Editable circle, omitted for the installation scope.' },
        expectedRevision: { type: new GraphQLNonNull(GraphQLInt) },
        definitions: { type: new GraphQLNonNull(GraphJson) }
      }, description: 'Add ontology definitions in an authorized scope and return its current revision.',
      resolve: (_, { circle, expectedRevision, definitions }, context) => context.request('POST', '/api/ontology', {
        scope: circle ?? null, expected_revision: expectedRevision, definitions
      }) }
    })
  };
}
