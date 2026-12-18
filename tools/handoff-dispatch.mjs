import { randomUUID } from 'node:crypto';

const digits = '0123456789abcdefghjkmnpqrstvwxyz';
const handoffId = /^[0-9A-HJKMNP-TV-Z]{1,10}$/i;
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

export async function dispatchHandoff(id, { read_datalog, write_datalog, send, read }) {
  if (typeof id !== 'string' || !handoffId.test(id)) throw new Error('A canonical Hub handoff ID is required');
  id = id.toLowerCase();
  const number = /^[1-9][0-9]*$/.test(id) ? Number(id) : [...id].reduce((n, digit) => n * 32 + digits.indexOf(digit), 0);
  const result = toolPayload(await read_datalog({
    program: `?- hub_dispatch(${number},State,Destination,Circle).`, limit: 2
  }));
  if (result?.truncated !== false || result.rows?.length !== 1 || !Array.isArray(result.rows[0])) {
    throw new Error('Hub handoff destination is unavailable');
  }
  let [[state, destination, circle]] = result.rows;
  const threadId = typeof destination === 'string' && threadRef.exec(destination)?.[1];
  if (!states.has(state) || !threadId || typeof circle !== 'string' || !circle) {
    throw new Error('Hub handoff destination is unavailable');
  }
  if (['acknowledged', 'completed', 'released'].includes(state)) return { id, state };
  async function advance(transition, proof = '') {
    const sourceKey = `handoff:${id}:${transition}${transition === 'claim' ? ':' + randomUUID() : ''}`;
    const terms = [number, destination, transition, proof].map(value => JSON.stringify(value));
    const reply = toolPayload(await write_datalog({
      program: `hub_handoff_step(${terms.join(',')}).`, private: true, sourceKey, circle,
      claim: { why: `Record handoff ${transition} for ${id}.` }
    }));
    if (reply?.sourceKey !== sourceKey || reply.statements !== 1) {
      throw new Error(`Hub did not confirm handoff ${transition}`);
    }
  }
  const marker = id.toLowerCase();
  const acknowledgement = `Hub handoff ${marker} acknowledged.`;
  const prompt = `Hub handoff ${marker}. Read it in Hub. Reply exactly "${acknowledgement}" to acknowledge.`;

  if (state === 'queued') {
    await advance('claim');
    state = 'dispatching';
    let receipt;
    try {
      receipt = acceptedReceipt(toolPayload(await send({ threadId, prompt })), threadId);
    } catch {
      // Transport failures leave the committed claim available for reconciliation.
    }
    if (receipt) {
      await advance('accepted', receipt);
      state = 'accepted';
    }
  }

  const snapshot = toolPayload(await read({ threadId, turnLimit: 10, maxOutputCharsPerItem: 256, includeOutputs: false }));
  const evidence = evidenceFrom(snapshot, threadId, prompt, acknowledgement);
  if (state !== 'delivered' && evidence.delivery) {
    await advance('delivered', evidence.delivery);
    state = 'delivered';
  }
  if (state === 'delivered' && evidence.acknowledgement) {
    await advance('acknowledged', evidence.acknowledgement);
    state = 'acknowledged';
  }
  return { id, state };
}
