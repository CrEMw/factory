import { createHash } from 'node:crypto';
import {
  GraphQLBoolean, GraphQLError, GraphQLInputObjectType, GraphQLInt, GraphQLList, GraphQLNonNull, GraphQLString,
  type GraphQLFieldConfig, type GraphQLFieldConfigArgumentMap, type GraphQLFieldConfigMap,
  type GraphQLInputFieldConfigMap, type GraphQLInterfaceType
} from 'graphql';
import { GraphJson, type GraphqlContext } from '#lib/server/graphql-schema';
import { encodeMeetingNodes, meetingPath, type Meeting } from '#lib/server/meetings';
import { decodeEdgeId, decodeNodeId, encodeEdgeId, encodeNodeId, GraphId } from '#lib/server/node-id';

type Args = Record<string, unknown>;
type Field = GraphQLFieldConfig<unknown, GraphqlContext>;
type Fields = GraphQLFieldConfigMap<unknown, GraphqlContext>;
const text = { type: GraphQLString };
const integer = { type: GraphQLInt };
const required = { type: new GraphQLNonNull(GraphQLString) };
const flag = { type: GraphQLBoolean };
const id = { type: new GraphQLNonNull(GraphId) };
const strings = { type: new GraphQLList(new GraphQLNonNull(GraphQLString)) };
const page = { limit: integer, offset: integer };

function withQuery(path: string, args: Args): string {
  const search = new URLSearchParams();
  for (const [key, value] of Object.entries(args)) {
    if (value !== undefined && value !== null) search.set(key.replace(/[A-Z]/g, c => `_${c.toLowerCase()}`), String(value));
  }
  return search.size ? `${path}?${search}` : path;
}

function ticketPath(code: unknown): string {
  return `/api/tickets/${encodeURIComponent(String(code).toLowerCase())}`;
}

function documentPath(path: unknown): string {
  const parts = String(path).split('/');
  if (parts.some(part => !part || part === '.' || part === '..')) throw new GraphQLError('Invalid document path');
  return `/api/documents/${parts.map(encodeURIComponent).join('/')}`;
}

function read(
  path: string | ((args: Args) => string), args: GraphQLFieldConfigArgumentMap = {},
  result?: (value: unknown) => unknown
): Field {
  return {
    type: GraphJson, args,
    resolve: (_root, values, context) => {
      const request = context.request('GET', typeof path === 'string' ? withQuery(path, values) : path(values));
      return result ? request.then(result) : request;
    }
  };
}

function encodeMeetingDetail(value: unknown): unknown {
  const meeting = value as Meeting;
  return Array.isArray(meeting?.captures) ? encodeMeetingNodes(meeting) : value;
}

export function domainQueries(): Fields {
  return {
    tickets: read(args => withQuery('/api/ticket-page', { status: 'open,doing', ...args }), {
      ...page, project: text, status: text, priority: text, tag: text, q: text, assignee: text, component: text, sort: text
    }),
    ticket: read(({ code }) => ticketPath(code), { code: required }),
    ticketHistory: read(({ code }) => `${ticketPath(code)}/history`, { code: required }),
    ticketLinks: read(({ code }) => `${ticketPath(code)}/links`, { code: required }),
    ticketStats: read('/api/ticket-stats', { project: text }),
    projects: read('/api/projects'),
    people: read('/api/people'),
    components: read('/api/components'),
    readyTickets: read(args => withQuery('/api/ticket-page', { ...args, limit: args.limit ?? 50, sort: 'prio', ready: true }), {
      project: text, assignee: text, limit: integer
    }),
    nextTask: read('/api/next', { person: required }),
    backlog: read('/api/backlog', { project: text, limit: integer }),
    plan: read(({ scope }) => `/api/plan/${encodeURIComponent(String(scope).toLowerCase())}`, { scope: required }),
    planningGraph: read('/api/graph', { project: text, root: text, depth: integer }),
    deliveryGraph: read('/api/delivery-graph', { ...page, project: text, repo: text }),
    documents: read('/api/document-page', { ...page, role: text, q: text, repo: text, includeRetired: flag }),
    document: read(({ path, repo }) => withQuery(documentPath(path), { repo }), {
      path: required, repo: text
    }),
    mailbox: read('/api/mailbox/feed', { afterId: { type: GraphId } }),
    meetingSeries: read('/api/meetings/series', { ...page, series: text }),
    meetings: read('/api/meetings', { ...page, series: text, ticket: text }),
    meeting: read(({ series, occurrence, includeTranscript, segmentOffset, segmentLimit }) => withQuery(
      `/api/meetings/${encodeURIComponent(String(series))}/${encodeURIComponent(String(occurrence))}`,
      includeTranscript ? { includeTranscript, segmentOffset, segmentLimit } : {}
    ), { series: required, occurrence: required, includeTranscript: flag, segmentOffset: integer, segmentLimit: integer },
    encodeMeetingDetail)
  };
}

function input(name: string, fields: GraphQLInputFieldConfigMap) {
  return { type: new GraphQLNonNull(new GraphQLInputObjectType({ name, fields })) };
}

function body(args: Args): Args {
  return Object.fromEntries(Object.entries(args).map(([key, value]) => [key.replace(/[A-Z]/g, c => `_${c.toLowerCase()}`), value]));
}

function encodeMeetingResult(value: unknown): Args {
  const { node_id, ...meeting } = value as Args;
  return { ...meeting, nodeId: encodeNodeId(node_id) };
}

function meetingKnowledgeInput(value: unknown): Args {
  const draft = { ...(value as Args) };
  for (const field of ['attendees', 'projects', 'document_ids']) {
    const ids = draft[field];
    if (Array.isArray(ids)) draft[field] = ids.map(id => decodeNodeId(id, false));
  }
  if (Array.isArray(draft.items)) {
    draft.items = draft.items.map((item: Args) => !Array.isArray(item?.owner_ids) ? item : {
      ...item, owner_ids: item.owner_ids.map(id => decodeNodeId(id, false))
    });
  }
  return draft;
}

function encodeMeetingKnowledge(value: unknown): Args {
  const result = encodeMeetingResult(value);
  for (const field of ['items', 'materials']) {
    const entries = result[field];
    if (Array.isArray(entries)) result[field] = entries.map(encodeMeetingResult);
  }
  return result;
}

function write(
  method: 'POST' | 'PUT' | 'PATCH', path: string | ((args: Args) => string),
  args: GraphQLFieldConfigArgumentMap,
  payload: (args: Args, context: GraphqlContext) => unknown = args => body(args.input as Args),
  result?: (value: unknown) => unknown
): Field {
  return {
    type: GraphJson, args,
    resolve: (_root, values, context) => {
      const request = context.request(method, typeof path === 'string' ? path : path(values), payload(values, context));
      return result ? request.then(result) : request;
    }
  };
}

export function domainMutations(nodeType: GraphQLInterfaceType, scoped: boolean, canEditOntology: boolean): Fields {
  const properties = { type: GraphJson };
  const requiredInt = { type: new GraphQLNonNull(GraphQLInt) };
  const graphMutations: Fields = {
    createNode: { ...write('POST', '/api/property-graph/nodes', {
      input: input('CreateNodeInput', {
        label: required, name: required, properties, ...(scoped && { circleLabels: strings, writerCircle: text })
      })
    }), type: nodeType },
    updateNode: { ...write('PATCH', ({ id }) => `/api/property-graph/nodes/${decodeNodeId(id, scoped)}`,
      { id, input: input('UpdateNodeInput', { name: text, properties }) }), type: nodeType },
    linkNodes: write('POST', '/api/property-graph/edges', {
      input: input('LinkNodesInput', { from: id, to: id, label: required, name: text, state: text, properties })
    }, ({ input }) => {
      const { from, to, ...fields } = input as Args;
      return { ...body(fields), from: decodeNodeId(from, scoped), to: decodeNodeId(to, scoped) };
    }, (value) => {
      const { id, from, to, ...fields } = value as Args;
      return { ...fields, id: encodeEdgeId(id), from: encodeNodeId(from), to: encodeNodeId(to) };
    })
  };
  if (canEditOntology) {
    graphMutations.applyOntology = {
      ...write('POST', '/api/ontology', {
        circle: { ...text, description: 'Editable circle, omitted for the installation scope.' },
        expectedRevision: requiredInt,
        definitions: { type: new GraphQLNonNull(GraphJson) }
      }, ({ circle, expectedRevision, definitions }) => ({
        scope: circle ?? null, expected_revision: expectedRevision, definitions
      })),
      description: 'Add ontology definitions in an authorized scope and return its current revision.'
    };
  }
  if (scoped) return graphMutations;

  const editable = { project: text, summary: text, body: text, priority: text, tags: strings, assignee: text, components: strings, properties };
  const nodeRef = input('GraphNodeRefInput', { kind: required, key: required });
  return {
    ...graphMutations,
    importMeeting: {
      ...write('PUT', ({ series, iCalUid }) => {
        const uid = String(iCalUid);
        if (!uid.trim() || Buffer.byteLength(uid) > 1024) throw new GraphQLError('Invalid iCalUid');
        return meetingPath(String(series), createHash('sha256').update(uid).digest('hex'));
      }, {
        series: required,
        iCalUid: { ...required, description: 'The exact calendar iCalUId of this occurrence.' },
        input: { type: new GraphQLNonNull(GraphJson), description:
          'A meeting snapshot with series_revision, title, starts_at, captures and ticket_links in snake_case.' }
      }, ({ input }) => input, encodeMeetingResult),
      description: 'Import a meeting snapshot for a series for which the signed-in user has import permission.'
    },
    addMeetingKnowledge: {
      ...write('POST', ({ series, occurrence }) =>
        meetingPath(String(series), String(occurrence)) + '/knowledge', {
        series: required,
        occurrence: required,
        input: { type: new GraphQLNonNull(GraphJson), description:
          'Additive records with series_revision and optional attendees, projects, ticket_links, document_ids, materials and items.' }
      }, ({ input }) => meetingKnowledgeInput(input), encodeMeetingKnowledge),
      description: 'Add graph records and shared ticket evidence to a meeting you have permission to annotate.'
    },
    importPrivateTranscript: {
      ...write('POST', ({ series, occurrence }) =>
        `${meetingPath(String(series), String(occurrence))}/private-transcripts`, {
        series: required,
        occurrence: required,
        input: { type: new GraphQLNonNull(GraphJson), description:
          'A private transcript with its external_id, segments and optional capture-level metadata and ticket links.' }
      }, ({ input }) => input, encodeMeetingResult),
      description: 'Import a private transcript into an existing meeting for the signed-in reader only.'
    },
    setPrivateTranscriptEmbedding: {
      ...write('PATCH', ({ series, occurrence, capture }) =>
        `${meetingPath(String(series), String(occurrence))}/private-transcripts/${decodeNodeId(capture, false)}/embedding`, {
        series: required, occurrence: required, capture: id,
        input: { type: new GraphQLNonNull(GraphJson), description:
          'An embedding and source_sha256 of the UTF-8 JSON array of ordered transcript cue texts.' }
      }, ({ input }) => input, encodeMeetingResult),
      description: 'Attach a capture embedding to your private transcript if its source text still matches.'
    },
    createTicket: write('POST', '/api/tickets', {
      input: input('CreateTicketInput', { ...editable, project: required, summary: required })
    }),
    updateTicket: write('PATCH', ({ code }) => ticketPath(code), { code: required, input: input('UpdateTicketInput', { ...editable, status: text }) }),
    setTicketFields: write('POST', ({ code }) => `${ticketPath(code)}/fields`, {
      code: required, input: input('TicketFieldsInput', { assignee: text, components: strings })
    }),
    link: write('POST', '/api/edges', {
      input: input('GraphLinkInput', { src: nodeRef, dst: nodeRef, rel: required, state: text, name: text, properties: { type: GraphJson } })
    }),
    unlink: write('POST', ({ edgeId }) => `/api/edges/${decodeEdgeId(edgeId)}/close`, {
      edgeId: id, reason: required
    }, ({ reason }) => ({ reason })),
    setEstimate: write('PUT', ({ code }) => `${ticketPath(code)}/estimate`, {
      code: required,
      input: input('EstimateInput', { effortSp: requiredInt, aggressiveHd: integer, safeHd: integer, remainingHd: integer, startNotBefore: text })
    }),
    setWsjf: write('PUT', ({ code }) => `${ticketPath(code)}/wsjf`, {
      code: required,
      input: input('WsjfInput', { businessValue: requiredInt, timeCriticality: requiredInt, riskOpportunity: requiredInt })
    }),
    exchangeMailbox: write('POST', '/api/mailbox/exchange-user', { agent: required, message: required },
      ({ agent, message }, context) => ({ user_id: context.userId, agent, msg: message }))
  };
}
