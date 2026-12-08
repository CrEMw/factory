import {
  GraphQLBoolean, GraphQLError, GraphQLID, GraphQLInputObjectType, GraphQLInt, GraphQLList, GraphQLNonNull, GraphQLString,
  type GraphQLFieldConfig, type GraphQLFieldConfigArgumentMap, type GraphQLFieldConfigMap,
  type GraphQLInputFieldConfigMap, type GraphQLInterfaceType
} from 'graphql';
import { GraphJson, type GraphqlContext } from '#lib/server/graphql-schema';

type Args = Record<string, unknown>;
type Field = GraphQLFieldConfig<unknown, GraphqlContext>;
type Fields = GraphQLFieldConfigMap<unknown, GraphqlContext>;
const text = { type: GraphQLString };
const integer = { type: GraphQLInt };
const required = { type: new GraphQLNonNull(GraphQLString) };
const flag = { type: GraphQLBoolean };
const id = { type: new GraphQLNonNull(GraphQLID) };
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

function read(path: string | ((args: Args) => string), args: GraphQLFieldConfigArgumentMap = {}): Field {
  return {
    type: GraphJson, args,
    resolve: (_root, values, context) => context.request('GET', typeof path === 'string' ? withQuery(path, values) : path(values))
  };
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
    mailbox: read('/api/mailbox/feed', { afterId: { type: GraphQLID } }),
    meetingSeries: read('/api/meetings/series', { ...page, series: text }),
    meetings: read('/api/meetings', { ...page, series: text, ticket: text }),
    meeting: read(({ series, occurrence, includeTranscript, segmentOffset, segmentLimit }) => withQuery(
      `/api/meetings/${encodeURIComponent(String(series))}/${encodeURIComponent(String(occurrence))}`,
      includeTranscript ? { includeTranscript, segmentOffset, segmentLimit } : {}
    ), { series: required, occurrence: required, includeTranscript: flag, segmentOffset: integer, segmentLimit: integer })
  };
}

function input(name: string, fields: GraphQLInputFieldConfigMap) {
  return { type: new GraphQLNonNull(new GraphQLInputObjectType({ name, fields })) };
}

function body(args: Args): Args {
  return Object.fromEntries(Object.entries(args).map(([key, value]) => [key.replace(/[A-Z]/g, c => `_${c.toLowerCase()}`), value]));
}

function write(
  method: 'POST' | 'PUT' | 'PATCH', path: string | ((args: Args) => string),
  args: GraphQLFieldConfigArgumentMap,
  payload: (args: Args, context: GraphqlContext) => unknown = args => body(args.input as Args)
): Field {
  return {
    type: GraphJson, args,
    resolve: (_root, values, context) => context.request(
      method, typeof path === 'string' ? path : path(values), payload(values, context)
    )
  };
}

export function domainMutations(nodeType: GraphQLInterfaceType, scoped: boolean): Fields {
  const properties = { type: GraphJson };
  const nodeIdPattern = scoped ? /^[0-9a-f]{8}-(?:[0-9a-f]{4}-){3}[0-9a-f]{12}$/ : /^[1-9][0-9]{0,18}$/;
  const graphMutations: Fields = {
    createNode: { ...write('POST', '/api/property-graph/nodes', {
      input: input('CreateNodeInput', {
        label: required, name: required, properties, ...(scoped && { circleLabels: strings, writerCircle: text })
      })
    }), type: nodeType },
    updateNode: { ...write('PATCH', ({ id }) => {
      if (typeof id !== 'string' || !nodeIdPattern.test(id)) throw new GraphQLError('Invalid node ID');
      return `/api/property-graph/nodes/${id}`;
    }, { id, input: input('UpdateNodeInput', { name: text, properties }) }), type: nodeType },
    linkNodes: write('POST', '/api/property-graph/edges', {
      input: input('LinkNodesInput', { from: id, to: id, label: required, name: text, state: text, properties })
    })
  };
  if (scoped) return graphMutations;

  const editable = { project: text, summary: text, body: text, priority: text, tags: strings, assignee: text, components: strings, properties };
  const nodeRef = input('GraphNodeRefInput', { kind: required, key: required });
  const requiredInt = { type: new GraphQLNonNull(GraphQLInt) };
  return {
    ...graphMutations,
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
    unlink: write('POST', ({ edgeId }) => `/api/edges/${encodeURIComponent(String(edgeId))}/close`, {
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
