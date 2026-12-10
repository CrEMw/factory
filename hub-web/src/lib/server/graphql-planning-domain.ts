import { list, object, required, type DomainField, type DomainOperation, type DomainType } from '#lib/server/graphql-domain';

type Args = Record<string, unknown>;

const strings = list('string');
const numbers = list('number');
const wsjf = { type: 'integer', description: 'Canonical WSJF in hundredths. Null until both the scoring inputs and effort estimate exist.' } as const;

function raw(key: string, type: DomainType, present = false): DomainField {
  return { key, type, required: present };
}

const ticketSummary = {
  code: required('string'), project: required('string'), summary: required('string'), status: required('string'), priority: 'string'
} satisfies Record<string, DomainField>;
const ticketRelations = { assignee: 'string', components: required(strings) } satisfies Record<string, DomainField>;
const ticketRow = {
  ...ticketSummary, ...ticketRelations, tags: required(strings), updatedAt: raw('updated_at', 'datetime', true)
};
const ticketSnapshot = {
  ...ticketRow, seq: required('number'), body: required('string'),
  transcriptRef: raw('transcript_ref', 'string'), createdAt: raw('created_at', 'datetime', true)
};
const ticketRecord = object('DomainTicketRecord', ticketSnapshot);
const ticketPage = object('DomainTicketPage', {
  total: required('number'), items: required(list(object('DomainTicketListItem', ticketRow))),
  ready: 'boolean', assignee: 'string', component: 'string'
});
const documentRef = object('DomainTicketDocument', {
  repo: required('string'), path: required('string'), role: required('string'), title: required('string'), rel: required('string')
});
const ticketDetail = object('DomainTicketDetail', { ...ticketSnapshot, documents: required(list(documentRef)) });
const historyRecord = object('DomainTicketHistoryRecord', {
  at: required('datetime'), field: required('string'), old: 'json', new: 'json', actor: required('string'),
  actorKind: raw('actor_kind', 'string', true), meta: 'json'
});
const ticketLinks = object('DomainTicketLinks', {
  code: required('string'), openBlockers: raw('open_blockers', 'number', true), openChildren: raw('open_children', 'number', true),
  documents: required(list(documentRef)), links: required(list(object('DomainTicketLink', {
    id: required('id'), rel: required('string'), state: required('string'), dir: required('string'),
    kind: required('string'), key: required('string'), summary: 'string', status: 'string', project: 'string',
    createdBy: raw('created_by', 'string', true), createdAt: raw('created_at', 'datetime', true)
  })))
});
const ticketStats = object('DomainTicketStats', {
  cells: required(list(object('DomainTicketStatusCount', {
    status: required('string'), priority: 'string', tickets: required('number')
  }))),
  activeTags: raw('active_tags', list(object('DomainTicketTagCount', { tag: required('string'), tickets: required('number') })), true)
});

const valueVersion = {
  validFrom: raw('valid_from', 'datetime', true), actor: required('string'), actorKind: raw('actor_kind', 'string', true)
};
const effortSp = raw('effort_sp', 'integer');
const estimate = object('DomainPlanningEstimate', {
  ...valueVersion, code: required('string'), effortSp: raw('effort_sp', 'integer', true),
  aggressiveHd: raw('aggressive_hd', 'integer'), safeHd: raw('safe_hd', 'integer'),
  remainingHd: raw('remaining_hd', 'integer'), startNotBefore: raw('start_not_before', 'string')
});
const wsjfInputs = { businessValue: required('integer'), timeCriticality: required('integer'), riskOpportunity: required('integer') };
const wsjfVersion = object('DomainPlanningWsjf', {
  ...valueVersion, code: required('string'), wsjf, effortSp, costOfDelay: raw('cost_of_delay', 'integer', true),
  businessValue: raw('business_value', 'integer', true), timeCriticality: raw('time_criticality', 'integer', true),
  riskOpportunity: raw('risk_opportunity', 'integer', true)
});
const scopeFields = {
  ...valueVersion, id: required('number'), root: required('string'), summary: required('string'),
  dueDate: raw('due_date', 'string'), mode: required('string'), bufferMethod: raw('buffer_method', 'string', true),
  greenAPct: raw('green_a_pct', 'integer', true), redAPct: raw('red_a_pct', 'integer', true),
  zoneSlopePct: raw('zone_slope_pct', 'integer', true), maxDefaultedPct: raw('max_defaulted_pct', 'integer', true)
};
const backlog = object('DomainPlanningBacklog', {
  total: required('number'), items: required(list(object('DomainPlanningBacklogItem', {
    ...ticketSummary, effortSp, costOfDelay: raw('cost_of_delay', 'integer'), wsjf
  }))),
  scopes: required(list(object('DomainPlanningScopeSummary', {
    ...scopeFields, computedAt: raw('computed_at', 'datetime'), planEnd: raw('plan_end', 'integer'),
    wsjfRoot: raw('wsjf_root', 'integer'), pending: required('boolean'), baselineId: raw('baseline_id', 'number')
  })))
});
const nextTask = object('DomainPlanningNextTask', {
  person: required('string'), code: 'string', scope: 'string', flags: required(strings),
  warnings: required(list(object('DomainPlanningNextWarning', {
    code: required('string'), after: required('string'), reason: required('string'), scope: required('string')
  })))
});
const plan = object('DomainPlanningPlan', {
  root: required('string'), scope: required(object('DomainPlanningScope', scopeFields)), source: required('string'),
  computedAt: raw('computed_at', 'datetime'), today: required('string'), endDate: raw('end_date', 'string'), pending: required('boolean'),
  baseline: object('DomainPlanningBaseline', {
    id: required('number'), approvedAt: raw('approved_at', 'datetime', true), approvedBy: raw('approved_by', 'string', true),
    approvedKind: raw('approved_kind', 'string', true), acceptedDefaults: raw('accepted_defaults', 'boolean', true),
    defaultedPct: raw('defaulted_pct', 'integer', true), maxDefaultedPct: raw('max_defaulted_pct', 'integer', true)
  }),
  calendar: required(object('DomainPlanningCalendar', { unit: required('string'), epoch: required('string'), workdays: required('string') })),
  plan: required(object('DomainPlanningSchedule', {
    algoVersion: raw('algo_version', 'integer', true), root: required('number'), today: required('integer'), end: required('integer'),
    lateBy: raw('late_by', 'integer', true), defaultedPct: raw('defaulted_pct', 'integer', true), approvable: required('boolean'),
    wsjfRoot: raw('wsjf_root', 'integer'), flags: required(strings),
    tasks: required(list(object('DomainPlanningTask', {
      seq: required('number'), code: required('string'), status: required('string'), assignee: 'string',
      a: 'integer', aFull: raw('a_full', 'integer'), s: 'integer', start: 'integer', end: 'integer',
      onChain: raw('on_chain', 'boolean', true), buffer: 'string', ready: required('boolean'), wsjf, flags: required(strings), cycle: strings
    }))),
    chain: required(list(object('DomainPlanningChainLink', { seq: required('number'), resourceLink: raw('resource_link', 'boolean', true) }))),
    buffers: required(list(object('DomainPlanningBuffer', {
      key: required('string'), kind: required('string'), entry: 'number', tasks: required(numbers),
      size: required('integer'), start: required('integer'), end: required('integer'), compressed: required('boolean'),
      chainCompletePct: raw('chain_complete_pct', 'integer'), consumedPct: raw('consumed_pct', 'integer'), zone: 'string', penetration: 'integer'
    }))),
    ignoredEdges: raw('ignored_edges', list(object('DomainPlanningIgnoredEdge', {
      src: required('number'), dst: required('number'), reason: required('string')
    })), true),
    resourceWarnings: raw('resource_warnings', list(object('DomainPlanningResourceWarning', {
      assignee: required('string'), seq: required('number'), after: required('number'), reason: required('string')
    })), true),
    resourceOrder: raw('resource_order', list(object('DomainPlanningResourceLane', {
      kind: required('string'), key: required('string'), unit: required('integer'), tasks: required(numbers)
    })))
  }))
});
const planningGraph = object('DomainPlanningGraph', {
  project: 'string', root: 'string', layers: required('integer'), truncated: required('boolean'),
  nodes: required(list(object('DomainPlanningGraphNode', { ...ticketSummary, layer: required('integer'), order: required('integer') }))),
  edges: required(list(object('DomainPlanningGraphEdge', {
    id: required('id'), src: required('string'), dst: required('string'), rel: required('string'), state: required('string')
  })))
});

const codeInput = object('DomainTicketCodeInput', { code: required('string') });
const projectInput = object('DomainPlanningProjectInput', { project: 'string' });
const attrs = { assignee: 'string', components: strings } satisfies Record<string, DomainField>;
const ticketInput = {
  ...attrs, project: 'string', summary: 'string', body: 'string', priority: 'string', tags: strings, properties: 'json'
} satisfies Record<string, DomainField>;

function ticketPath(code: unknown): string {
  return `/api/tickets/${encodeURIComponent(String(code).toLowerCase())}`;
}

function query(path: string, args: Args): string {
  const params = new URLSearchParams();
  for (const [key, value] of Object.entries(args)) if (value !== null && value !== undefined) params.set(key, String(value));
  return params.size ? `${path}?${params}` : path;
}

function body(input: unknown): Args {
  return Object.fromEntries(Object.entries(input as Args).map(([key, value]) => [key.replace(/[A-Z]/g, c => `_${c.toLowerCase()}`), value]));
}

export const planningViews = {
  tickets: {
    input: object('DomainTicketPageInput', {
      limit: 'integer', offset: 'integer', project: 'string', status: 'string', priority: 'string', tag: 'string', q: 'string',
      assignee: 'string', component: 'string', sort: 'string'
    }),
    output: ticketPage,
    run: (args, { request }) => request('GET', query('/api/ticket-page', { status: 'open,doing', ...args }))
  },
  ticket: {
    input: codeInput, output: ticketDetail, run: ({ code }, { request }) => request('GET', ticketPath(code))
  },
  ticketHistory: {
    input: codeInput, output: list(historyRecord), run: ({ code }, { request }) => request('GET', `${ticketPath(code)}/history`)
  },
  ticketLinks: {
    input: codeInput, output: ticketLinks,
    run: ({ code }, { request }) => request('GET', `${ticketPath(code)}/links`)
  },
  ticketStats: {
    input: projectInput, output: ticketStats, run: (args, { request }) => request('GET', query('/api/ticket-stats', args))
  },
  readyTickets: {
    input: object('DomainReadyTicketsInput', { project: 'string', assignee: 'string', limit: 'integer' }),
    output: ticketPage,
    run: (args, { request }) => request('GET', query('/api/ticket-page', { ...args, limit: args.limit ?? 50, sort: 'prio', ready: true }))
  },
  nextTask: {
    input: object('DomainPlanningNextTaskInput', { person: required('string') }),
    output: nextTask, run: (args, { request }) => request('GET', query('/api/next', args))
  },
  backlog: {
    input: object('DomainPlanningBacklogInput', { project: 'string', limit: 'integer' }),
    output: backlog, run: (args, { request }) => request('GET', query('/api/backlog', args))
  },
  plan: {
    input: object('DomainPlanningPlanInput', { scope: required('string') }),
    output: plan, run: ({ scope }, { request }) => request('GET', `/api/plan/${encodeURIComponent(String(scope).toLowerCase())}`)
  },
  planningGraph: {
    input: object('DomainPlanningGraphInput', { project: 'string', root: 'string', depth: 'integer' }),
    output: planningGraph,
    run: (args, { request }) => request('GET', query('/api/graph', args))
  }
} satisfies Record<string, DomainOperation>;

export const planningCommands = {
  createTicket: {
    input: object('DomainCreateTicketOperation', {
      input: required(object('DomainCreateTicketInput', { ...ticketInput, project: required('string'), summary: required('string') }))
    }),
    output: ticketRecord, run: ({ input }, { request }) => request('POST', '/api/tickets', body(input))
  },
  updateTicket: {
    input: object('DomainUpdateTicketOperation', {
      code: required('string'), input: required(object('DomainUpdateTicketInput', { ...ticketInput, status: 'string', remainingHd: 'integer' }))
    }),
    output: ticketRecord, run: ({ code, input }, { request }) => request('PATCH', ticketPath(code), body(input))
  },
  setTicketFields: {
    input: object('DomainSetTicketFieldsOperation', {
      code: required('string'), input: required(object('DomainTicketFieldsInput', attrs))
    }),
    output: object('DomainTicketFields', { code: required('string'), ...ticketRelations }),
    run: ({ code, input }, { request }) => request('POST', `${ticketPath(code)}/fields`, body(input))
  },
  setEstimate: {
    description: 'Replace the whole estimate. Omitted duration and start-date values clear those inputs.',
    input: object('DomainSetEstimateOperation', {
      code: required('string'), input: required(object('DomainEstimateInput', {
        effortSp: required('integer'), aggressiveHd: 'integer', safeHd: 'integer', remainingHd: 'integer', startNotBefore: 'string'
      }))
    }),
    output: estimate, run: ({ code, input }, { request }) => request('PUT', `${ticketPath(code)}/estimate`, body(input))
  },
  setWsjf: {
    description: 'Replace the three cost-of-delay inputs. The planning module computes WSJF using the current effort estimate.',
    input: object('DomainSetWsjfOperation', { code: required('string'), input: required(object('DomainWsjfInput', wsjfInputs)) }),
    output: wsjfVersion, run: ({ code, input }, { request }) => request('PUT', `${ticketPath(code)}/wsjf`, body(input))
  }
} satisfies Record<string, DomainOperation>;
