import {
  GraphQLBoolean, GraphQLEnumType, GraphQLError, GraphQLInputObjectType, GraphQLInt, GraphQLList, GraphQLNonNull,
  GraphQLObjectType, GraphQLString,
  type GraphQLFieldConfig, type GraphQLFieldConfigMap, type GraphQLInputFieldConfigMap, type GraphQLInputType, type GraphQLInterfaceType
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

const requiredString = new GraphQLNonNull(GraphQLString);
const requiredInt = new GraphQLNonNull(GraphQLInt);
const ontologyNodeKind = new GraphQLInputObjectType({ name: 'OntologyNodeKindInput', fields: {
  label: { type: requiredString, description: 'Label for the node kind.' }
} });
const ontologyEdgeType = new GraphQLInputObjectType({ name: 'OntologyEdgeTypeInput', fields: {
  label: { type: requiredString, description: 'Label for the directed relation.' },
  from: { type: requiredString, description: 'Node kind label at the source.' },
  to: { type: requiredString, description: 'Node kind label at the target.' }
} });
const ontologyPropertyTarget = new GraphQLInputObjectType({ name: 'OntologyPropertyTargetInput', isOneOf: true, fields: {
  nodeKind: { type: GraphQLString, description: 'Node kind label to receive the property.' },
  edge: { type: ontologyEdgeType, description: 'Directed relation shape to receive the property.' }
} });
const ontologyPropertyType = new GraphQLEnumType({ name: 'OntologyPropertyType', values: Object.fromEntries(
  ['string', 'integer', 'number', 'boolean', 'datetime', 'array', 'object', 'json'].map(type => [type.toUpperCase(), { value: type }])
) });
const ontologyProperty = new GraphQLInputObjectType({ name: 'OntologyPropertyInput', fields: {
  target: { type: new GraphQLNonNull(ontologyPropertyTarget), description: 'The node kind or directed edge that owns this property.' },
  key: { type: requiredString, description: 'Property key in its owning type.' },
  type: { type: new GraphQLNonNull(ontologyPropertyType), description: 'Value type enforced for the property.' },
  required: { type: GraphQLBoolean, description: 'Require a non-null value. Declare a new required property with its new owning type.' },
  description: { type: GraphQLString, description: 'Text displayed in GraphQL introspection.' }
} });
const ontologyChangeInput = new GraphQLInputObjectType({ name: 'OntologyChangeInput', fields: {
  circle: { type: GraphQLString, description: 'Editable circle. Omit for the installation scope.' },
  expectedRevision: { type: requiredInt, description: 'Current revision from ontology.editScopes.' },
  nodeKinds: { type: new GraphQLList(new GraphQLNonNull(ontologyNodeKind)), description: 'Node kinds to declare.' },
  edgeTypes: { type: new GraphQLList(new GraphQLNonNull(ontologyEdgeType)), description: 'Directed relations to declare.' },
  properties: { type: new GraphQLList(new GraphQLNonNull(ontologyProperty)), description: 'Properties to declare for a node kind or an edge shape.' }
} });
const ontologyChangeResult = new GraphQLObjectType({ name: 'OntologyChangeResult', fields: {
  revision: { type: requiredInt, description: 'Current revision of the edited scope.' },
  added: { type: requiredInt, description: 'Number of new definitions applied.' }
} });

type OntologyEdge = { label: string; from: string; to: string };
type OntologyProperty = {
  target: { nodeKind: string } | { edge: OntologyEdge }; key: string; type: string;
  required?: boolean | null; description?: string | null;
};
type OntologyChange = {
  circle?: string | null; expectedRevision: number;
  nodeKinds?: { label: string }[] | null; edgeTypes?: OntologyEdge[] | null; properties?: OntologyProperty[] | null;
};

const applyOntology: GraphQLFieldConfig<unknown, GraphqlContext, { input: OntologyChange }> = {
  type: new GraphQLNonNull(ontologyChangeResult),
  args: { input: { type: new GraphQLNonNull(ontologyChangeInput) } },
  description: 'Add definitions atomically to an authorized ontology scope.',
  resolve: (_, { input: { circle, expectedRevision, nodeKinds, edgeTypes, properties } }, context) =>
    context.request('POST', '/api/ontology', {
      scope: circle ?? null, expected_revision: expectedRevision,
      definitions: {
        ...(nodeKinds != null && { nodeKinds }),
        ...(edgeTypes != null && { edgeTypes }),
        ...(properties != null && { properties: properties.map(({ target, key, type, required, description }) => ({
          ...('nodeKind' in target ? { nodeKind: target.nodeKind } : {
            edgeType: target.edge.label, from: target.edge.from, to: target.edge.to
          }),
          key, type,
          ...(required != null && { required }),
          ...(description != null && { description })
        })) })
      }
    })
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
  const required = { type: requiredString };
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
    ...(canEditOntology && { applyOntology }),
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
