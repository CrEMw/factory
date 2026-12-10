import { randomUUID } from 'node:crypto';

const READ_HANDOFF = `query DispatchHandoff($id: ID!) {
  node(id: $id) { id ... on Handoff { deliveryState } }
  edges(node: $id, label: "handoff_destination", limit: 2) {
    total
    items {
      from
      ... on HandoffDestinationHandoffToWorkSessionEdge { target { ... on WorkSession { sourceRef } } }
    }
  }
}`;

const ADVANCE_HANDOFF = `mutation AdvanceHandoff($id: ID!, $input: UpdateNodeInput!) {
  updateNode(id: $id, input: $input) { id ... on Handoff { deliveryState } }
}`;

const handoffId = /^[0-9A-HJKMNP-TV-Z]{1,27}$/i;
const threadRef = /^codex:\/\/threads\/([0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12})$/;
const providerId = /^[a-zA-Z0-9:_.-]{1,128}$/;
const states = new Set(['queued', 'dispatching', 'accepted', 'delivered', 'acknowledged', 'completed', 'released']);

function toolPayload(result) {
  if (!result || result.isError) throw new Error('Provider operation failed');
  if (result.structuredContent !== undefined) return result.structuredContent;
  const text = result.content?.find?.(item => item.type === 'text')?.text;
  if (typeof text !== 'string') return result;
  try {
    return JSON.parse(text);
  } catch {
    return text;
  }
}

function hubData(result, operation) {
  const payload = toolPayload(result);
  if (!payload?.data || payload.errors?.length) throw new Error(`Hub rejected handoff ${operation}`);
  return payload.data;
}

async function advance(mutate, id, handoff, expected) {
  const result = await mutate({
    query: ADVANCE_HANDOFF,
    variables: { id, input: { typedProperties: { handoff } } },
    claim: { why: `Record handoff ${handoff.transition} for ${id}.` }
  });
  const { updateNode } = hubData(result, handoff.transition);
  if (updateNode?.id !== id || updateNode.deliveryState !== expected) {
    throw new Error(`Hub did not confirm handoff ${handoff.transition}`);
  }
}

function acceptedReceipt(payload, threadId) {
  if (typeof payload === 'string') {
    const queued = /^Queued message ([\w:.-]+) for thread ([0-9a-f-]+)\.$/.exec(payload.trim());
    return queued?.[2] === threadId && providerId.test(queued[1]) ? queued[1] : undefined;
  }
  const reportedThread = payload?.thread?.id ?? payload?.threadId;
  const receipt = payload?.receipt ?? payload?.turn?.id ?? payload?.turnId;
  return (!reportedThread || reportedThread === threadId) &&
    typeof receipt === 'string' && providerId.test(receipt) ? receipt : undefined;
}

function evidenceFrom(snapshot, threadId, prompt, acknowledgement) {
  if (snapshot?.thread?.id !== threadId || !Array.isArray(snapshot.turns)) {
    throw new Error('Provider returned an unexpected handoff destination');
  }
  const items = snapshot.turns.flatMap(turn => (turn.items ?? []).map(item => ({ turn, item })))
    .filter(({ turn, item }) => typeof turn.id === 'string' && providerId.test(turn.id) &&
      typeof item.id === 'string' && providerId.test(item.id));
  const delivery = items.find(({ item }) => item.type === 'userMessage' &&
    item.content?.length === 1 && item.content[0]?.type === 'text' && item.content[0].text === prompt);
  const ack = items.find(({ item }) => item.type === 'agentMessage' && item.text === acknowledgement);
  const reference = ({ turn, item }) => `codex://threads/${threadId}?turn=${turn.id}&item=${item.id}`;
  return {
    delivery: delivery ? reference(delivery) : undefined,
    acknowledgement: ack ? reference(ack) : undefined
  };
}

export async function dispatchHandoff(id, { query, mutate, send, read }) {
  if (typeof id !== 'string' || !handoffId.test(id)) throw new Error('A canonical Hub handoff ID is required');
  const { node, edges } = hubData(await query({ query: READ_HANDOFF, variables: { id } }), 'read');
  if (node?.id?.toLowerCase() !== id.toLowerCase() || !states.has(node.deliveryState)) {
    throw new Error('Hub handoff is unavailable');
  }
  id = node.id;
  let state = node.deliveryState;
  if (['acknowledged', 'completed', 'released'].includes(state)) return { id, state };

  const edge = edges?.items?.[0];
  const threadId = typeof edge?.target?.sourceRef === 'string' && threadRef.exec(edge.target.sourceRef)?.[1];
  if (edges?.total !== 1 || edge?.from !== id || !threadId) throw new Error('Hub handoff destination is unavailable');
  const marker = id.toLowerCase();
  const acknowledgement = `Hub handoff ${marker} acknowledged.`;
  const prompt = `Hub handoff ${marker}. Read it in Hub. Reply exactly "${acknowledgement}" to acknowledge.`;

  if (state === 'queued') {
    await advance(mutate, id, { transition: 'claim', eventKey: `claim:${randomUUID()}` }, 'dispatching');
    state = 'dispatching';
    let receipt;
    try {
      receipt = acceptedReceipt(toolPayload(await send({ threadId, prompt })), threadId);
    } catch {
      // Transport failures leave the committed claim available for reconciliation.
    }
    if (receipt) {
      await advance(mutate, id, { transition: 'accepted', eventKey: 'accepted', receipt }, 'accepted');
      state = 'accepted';
    }
  }

  const snapshot = toolPayload(await read({ threadId, turnLimit: 10, maxOutputCharsPerItem: 256, includeOutputs: false }));
  const evidence = evidenceFrom(snapshot, threadId, prompt, acknowledgement);
  if (state !== 'delivered' && evidence.delivery) {
    await advance(mutate, id, {
      transition: 'delivered', eventKey: 'delivered', evidence: [{ kind: 'delivery', source_ref: evidence.delivery }]
    }, 'delivered');
    state = 'delivered';
  }
  if (state === 'delivered' && evidence.acknowledgement) {
    await advance(mutate, id, {
      transition: 'acknowledged', eventKey: 'acknowledged',
      evidence: [{ kind: 'acknowledgement', source_ref: evidence.acknowledgement }]
    }, 'acknowledged');
    state = 'acknowledged';
  }
  return { id, state };
}
