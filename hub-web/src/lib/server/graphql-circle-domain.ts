import { list, object, required, type DomainOperation } from '#lib/server/graphql-domain';
import { decodeNodeLookupId } from '#lib/server/node-id';

const circle = object('CirclePolicyCircle', { id: required('string'), home: required('boolean') });
const parent = object('CirclePolicyParent', { child: required('string'), parent: required('string') });
const member = { circle: required('string'), userId: required('string') };
const membership = object('CirclePolicyMembership', {
  ...member, canWrite: required('boolean'), agentRead: required('boolean'), agentWrite: 'boolean',
  canSchema: required('boolean'), isOwner: required('boolean')
});
const revokeMembership = object('CirclePolicyRevokeMembership', member);
const classification = object('CirclePolicyClassification', {
  recordId: required('id'), circleLabels: required(list('string')), writerCircle: required('string')
});
const declaration = object('CirclePolicyDeclaration', {
  circles: list(circle), parents: list(parent), memberships: list(membership),
  revokeMemberships: list(revokeMembership), classifyNodes: list(classification), classifyEdges: list(classification)
});

export const circlePolicyCommands = {
  applyCirclePolicy: {
    description: 'Apply an authorized circle policy change at its expected revision. Reuse the request key to retry it.',
    input: object('ApplyCirclePolicy', {
      expectedRevision: required('integer'), requestKey: required('string'), policy: required(declaration)
    }),
    output: object('CirclePolicyResult', { revision: required('integer') }),
    run({ expectedRevision, requestKey, policy }, context) {
      const { classifyNodes, classifyEdges, ...rest } = policy as Record<string, unknown>;
      const normalize = (entries: unknown) => Array.isArray(entries)
        ? entries.map(({ recordId, ...entry }) => ({ ...entry, recordId: decodeNodeLookupId(recordId, true) }))
        : entries;
      return context.request('POST', '/api/ontology/circle-policy', {
        expected_revision: expectedRevision, request_key: requestKey,
        policy: { ...rest,
          ...(classifyNodes !== undefined && { classifyNodes: normalize(classifyNodes) }),
          ...(classifyEdges !== undefined && { classifyEdges: normalize(classifyEdges) }) }
      });
    }
  }
} satisfies Record<string, DomainOperation>;
