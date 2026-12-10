import {
  GraphQLBoolean, GraphQLEnumType, GraphQLError, GraphQLInputObjectType, GraphQLInt, GraphQLList, GraphQLNonNull,
  GraphQLObjectType, GraphQLString,
  type GraphQLFieldConfigMap, type GraphQLInputFieldConfigMap, type GraphQLInputType, type GraphQLInterfaceType
} from 'graphql';
import { GraphJson, type GraphqlContext } from '#lib/server/graphql-schema';
import type { DirectoryIdentity } from '#lib/server/identity/index';
import { decodeEdgeId, decodeNodeId, encodeEdgeId, GraphId } from '#lib/server/node-id';

export type WritableProperty = { key: string; field: string; type: GraphQLInputType; description?: string };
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
    fields: Object.fromEntries(kind.writeFields.map(field => [field.field, { type: field.type, description: field.description }]))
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
  canAdministerInstallation: boolean,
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
  const expectedRevision = { type: GraphQLInt };
  const evidence = { type: new GraphQLInputObjectType({ name: 'Graph_SegmentEvidenceInput', fields: {
    captureId: { ...required, description: 'Original source part ID returned with the transcript segment.' },
    segmentIndex: { type: new GraphQLNonNull(GraphQLInt), description: 'Zero-based index within that source part.' }
  } }) };
  const directoryFields: GraphQLInputFieldConfigMap = !scoped && canAdministerInstallation ? {
    directoryIdentity: { description: 'Register a person verified in the installation directory.',
      type: new GraphQLInputObjectType({ name: 'Graph_DirectoryIdentityInput', fields: { tenantId: required, objectId: required } })
    }
  } : {};
  const nodeFields = { label, name: required, properties, ...nodeInput.typedProperties,
    key: { ...name, description: 'Stable key within the type and parent. Directory identities supply their own key.' },
    parent: { type: GraphId }, expectedRevision, evidence, ...directoryFields,
    ...(scoped && { circleLabels: { type: new GraphQLList(new GraphQLNonNull(GraphQLString)) }, writerCircle: name })
  };
  const linkFields = { label, name, state: name, properties, expectedRevision, evidence };
  const input = (type: GraphQLInputObjectType) => ({ type: new GraphQLNonNull(type) });
  const endpoint = input(new GraphQLInputObjectType({ name: 'Graph_WriteEndpointInput', isOneOf: true,
    fields: { id: { type: GraphId }, ref: name }
  }));
  const listOf = (type: GraphQLInputObjectType) => ({ type: new GraphQLList(new GraphQLNonNull(type)) });
  const coordinate = (value: unknown) => {
    if (value == null) return undefined;
    const { captureId, segmentIndex } = value as { captureId: string; segmentIndex: number };
    return { capture_id: captureId, segment_index: segmentIndex };
  };
  const createBody = (value: Record<string, unknown>) => {
    const { body, kind } = writeProperties(value, nodeInput.definitions);
    if (kind && kind.label !== body.label) throw new GraphQLError('Typed properties do not match the node label');
    const { circleLabels, writerCircle, parent, expectedRevision, evidence, directoryIdentity, ...fields } = body;
    const identity = directoryIdentity as DirectoryIdentity | null | undefined;
    return { ...fields,
      ...(parent != null && { parent: decodeNodeId(parent, scoped) }),
      ...(expectedRevision != null && { expected_revision: expectedRevision }),
      ...(evidence != null && { evidence: coordinate(evidence) }),
      ...(circleLabels !== undefined && { circle_labels: circleLabels }),
      ...(writerCircle !== undefined && { writer_circle: writerCircle }),
      ...(identity != null && { directory_identity: {
        tenant_id: identity.tenantId, object_id: identity.objectId
      } })
    };
  };
  const linkBody = (value: Record<string, unknown>, decode: (value: unknown) => unknown) => {
    const { body, kind } = writeProperties(value, edgeInput.definitions);
    if (kind && kind.label !== body.label) throw new GraphQLError('Typed properties do not match the edge label');
    const { from, to, expectedRevision, evidence, ...fields } = body;
    return { ...fields, from: decode(from), to: decode(to),
      ...(expectedRevision != null && { expected_revision: expectedRevision }),
      ...(evidence != null && { evidence: coordinate(evidence) }),
      ...(kind && { expected_from_label: kind.from, expected_to_label: kind.to })
    };
  };
  const decodeId = (value: unknown) => decodeNodeId(value, scoped);
  const decodeEndpoint = (value: unknown) => {
    const { id, ref } = value as { id?: string; ref?: string };
    return id === undefined ? { ref } : { id: decodeId(id) };
  };
  return {
    createNode: { type: node, args: { input: input(new GraphQLInputObjectType({
      name: 'CreateNodeInput', fields: nodeFields
    })) }, resolve: (_, { input }, context) => context.request('POST', '/api/property-graph/nodes', createBody(input)) },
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
      name: 'Graph_ConnectNodesInput', fields: { ...linkFields, from: id, to: id, ...edgeInput.typedProperties }
    })) }, resolve: (_, { input }, context) => context.request('POST', '/api/property-graph/edges?representation=graph', {
      expected_from_label: null, expected_to_label: null, ...linkBody(input, decodeId)
    }) } }),
    ...(!scoped && connectSupported && { disconnectEdge: {
      type: new GraphQLObjectType({ name: 'Graph_DisconnectResult', fields: {
        id: { ...id, resolve: ({ id }) => encodeEdgeId(id) },
        changed: { type: new GraphQLNonNull(GraphQLBoolean) }
      } }),
      args: { id, reason: { type: new GraphQLNonNull(new GraphQLEnumType({ name: 'Graph_EdgeCloseReason', values: {
        REMOVED: { value: 'removed' }, REJECTED: { value: 'rejected' }
      } })) } },
      resolve: (_, { id, reason }, context) => context.request('PATCH', `/api/property-graph/edges/${decodeEdgeId(id)}`, { reason })
    } }),
    writeGraph: {
      description: 'Create graph nodes and directed edges in one transaction. Batch nodes require stable keys or verified directory identities.',
      type: new GraphQLObjectType({ name: 'Graph_WriteResult', fields: {
        nodes: { type: new GraphQLNonNull(new GraphQLList(new GraphQLNonNull(node))) },
        edges: { type: new GraphQLNonNull(new GraphQLList(new GraphQLNonNull(edge))) }
      } }),
      args: { input: input(new GraphQLInputObjectType({ name: 'Graph_WriteInput', fields: {
        nodes: listOf(new GraphQLInputObjectType({ name: 'Graph_WriteNodeInput', fields: { ...nodeFields, ref: name } })),
        edges: listOf(new GraphQLInputObjectType({ name: 'Graph_WriteEdgeInput',
          fields: { ...linkFields, from: endpoint, to: endpoint, ...edgeInput.typedProperties }
        }))
      } })) },
      resolve: (_, { input }, context) => context.request('POST', '/api/property-graph/write', {
        nodes: input.nodes?.map(createBody) ?? [],
        edges: input.edges?.map((value: Record<string, unknown>) => linkBody(value, decodeEndpoint)) ?? []
      })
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
    }),
    ...(!scoped && canAdministerInstallation && {
      setMeetingWriteGrant: { type: GraphJson, args: {
        meeting: id, person: id, enabled: { type: new GraphQLNonNull(GraphQLBoolean) }
      }, description: 'Grant or revoke additive writes for an active registered reader of one imported occurrence.',
      resolve: (_, { meeting, person, enabled }, context) => context.request('POST', '/api/property-graph/meeting-write-grants', {
        meeting: decodeId(meeting), person: decodeId(person), enabled
      }) }
    })
  };
}
