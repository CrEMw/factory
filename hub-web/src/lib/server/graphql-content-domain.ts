import { GraphQLError } from 'graphql';
import { list, object, required, type DomainOperation } from '#lib/server/graphql-domain';

const createdAt = { type: 'datetime', key: 'created_at', required: true } as const;
const retiredAt = { type: 'datetime', key: 'retired_at' } as const;
const documentFields = { repo: required('string'), path: required('string'), title: required('string'), role: required('string') };

function withQuery(route: string, args: Record<string, unknown>): string {
  const query = new URLSearchParams();
  for (const [key, value] of Object.entries(args)) {
    if (value != null) query.set(key, String(value));
  }
  return query.size ? `${route}?${query}` : route;
}

const project = object('ProjectCount', { project: required('string'), tickets: required('number') });
const person = object('PersonDirectoryEntry', {
  handle: required('string'), name: required('string'), email: 'string', aliases: required(list('string')),
  isAgent: { type: 'boolean', key: 'is_agent', required: true }, retired: required('boolean'),
  tickets: required('number'), active: required('number')
});
const component = object('ComponentDirectoryEntry', {
  slug: required('string'), title: required('string'), description: 'string', project: 'string',
  retired: required('boolean'), tickets: required('number'), active: required('number')
});

const deliveryNode = object('DeliveryNodeRef', { kind: required('string'), key: required('string') });
const deliveryEdge = object('DeliveryEdgeRef', {
  src: required('string'), srcKind: { type: 'string', key: 'src_kind', required: true },
  dst: required('string'), dstKind: { type: 'string', key: 'dst_kind', required: true }, rel: required('string')
});
const deliveryPage = object('DeliveryPage', {
  total: required('number'), offset: required('integer'), limit: required('integer'),
  nodes: required(list(deliveryNode)), edges: required(list(deliveryEdge))
});

const documentItem = object('DocumentListItem', {
  ...documentFields, createdAt, retiredAt, tickets: required('number')
});
const documentRole = object('DocumentRoleCount', { role: required('string'), documents: required('number') });
const documentProblem = object('DocumentSyncProblem', { path: 'string', kind: 'string', detail: 'string' });
const documentRepo = object('DocumentRepositoryState', {
  repo: required('string'), project: required('string'), revision: 'string', syncedAt: { type: 'datetime', key: 'synced_at' },
  problems: required(list(documentProblem)), documents: required('number')
});
const documentPage = object('DocumentPageResult', {
  total: required('number'), roles: required(list(documentRole)), repos: list(documentRepo), items: required(list(documentItem))
});
const documentLink = object('DocumentLinkView', {
  ...documentFields, edgeId: { type: 'id', key: 'edge_id', required: true }, rel: required('string'),
  dir: required('string'), state: required('string'), retired: required('boolean')
});
const documentTicket = object('DocumentTicketRef', {
  code: required('string'), project: required('string'), summary: required('string'), status: required('string'), rel: required('string')
});
const documentDetail = object('DocumentDetail', {
  ...documentFields, body: required('string'), sha256: required('string'),
  sourceRevision: { type: 'string', key: 'source_revision' }, createdAt, retiredAt,
  syncedAt: { type: 'datetime', key: 'synced_at', required: true }, project: 'string',
  documents: list(documentLink), tickets: required(list(documentTicket))
});

const mailboxItem = object('MailboxMessage', {
  id: required('string'), agent: required('string'), text: required('string'), createdAt
});

export const contentViews = {
  projects: {
    input: object('Projects', {}), output: list(project),
    run: (_, context) => context.request('GET', '/api/projects')
  },
  people: {
    input: object('People', {}), output: list(person),
    run: (_, context) => context.request('GET', '/api/people')
  },
  components: {
    input: object('Components', {}), output: list(component),
    run: (_, context) => context.request('GET', '/api/components')
  },
  deliveryGraph: {
    input: object('Delivery', { project: 'string', repo: 'string', offset: 'integer', limit: 'integer' }),
    output: deliveryPage,
    run: (args, context) => context.request('GET', withQuery('/api/delivery-graph', args))
  },
  documents: {
    input: object('Documents', { role: 'string', q: 'string', repo: 'string', includeRetired: 'boolean',
      offset: 'integer', limit: 'integer' }),
    output: documentPage,
    run: ({ includeRetired, ...args }, context) =>
      context.request('GET', withQuery('/api/document-page', { ...args, include_retired: includeRetired }))
  },
  document: {
    input: object('DocumentByPath', { path: required('string'), repo: 'string' }), output: documentDetail,
    async run({ path, repo }, context) {
      const parts = String(path).split('/');
      if (parts.some(part => !part || part === '.' || part === '..')) throw new GraphQLError('Invalid document path');
      return context.request('GET', withQuery(`/api/documents/${parts.map(encodeURIComponent).join('/')}`, { repo }));
    }
  },
  mailbox: {
    input: object('MailboxFeed', { afterId: 'string' }), output: list(mailboxItem),
    async run({ afterId }, context) {
      const entries = await context.request('GET', withQuery('/api/mailbox/feed', { after_id: afterId })) as
        { id: string | number }[];
      return entries.map(entry => {
        if (typeof entry.id === 'number' && !Number.isSafeInteger(entry.id)) {
          throw new GraphQLError('Mailbox cursor exceeds the exact compatibility range');
        }
        return { ...entry, id: String(entry.id) };
      });
    }
  }
} satisfies Record<string, DomainOperation>;

export const contentCommands = {
  exchangeMailbox: {
    input: object('MailboxExchange', { agent: required('string'), message: required('string') }),
    output: object('MailboxExchangeReceipt', { text: required('string') }),
    async run({ agent, message }, context) {
      const text = await context.request('POST', '/api/mailbox/exchange-user', { user_id: context.userId, agent, msg: message });
      return { text: text ?? '' };
    }
  }
} satisfies Record<string, DomainOperation>;
