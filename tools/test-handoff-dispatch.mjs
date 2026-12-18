import assert from 'node:assert/strict';
import test from 'node:test';
import { dispatchHandoff } from './handoff-dispatch.mjs';

const id = '7RE';
const threadId = '00000000-0000-7000-8000-000000000001';
const otherThreadId = '00000000-0000-7000-8000-000000000002';
const envelope = value => ({ content: [{ type: 'text', text: JSON.stringify(value) }] });

function fixture(initialState = 'queued') {
  let state = initialState;
  const transitions = [];
  const sent = [];
  const turns = [{ id: 'target-turn', items: [] }];
  const provider = {
    read_datalog: async ({ program }) => {
      assert.equal(program, '?- hub_dispatch("7re",State,Destination,Circle).');
      return envelope({ rows: [[state, `codex://threads/${threadId}`, 'team']], truncated: false });
    },
    write_datalog: async ({ program, sourceKey, circle, private: personal, claim }) => {
      assert.equal(circle, 'team');
      assert.ok(personal && claim.why);
      const [, args] = /^hub_handoff_step\((.*)\)\.$/.exec(program);
      const [key, destination, transition, detail] = JSON.parse(`[${args}]`);
      assert.equal(key, id.toLowerCase());
      assert.equal(destination, `codex://threads/${threadId}`);
      const handoff = { transition, receipt: detail, evidence: [{ source_ref: detail,
        kind: transition === 'delivered' ? 'delivery' : 'acknowledgement' }] };
      if (handoff.transition === 'claim' && state !== 'queued') {
        return envelope({ errors: [{ message: 'Conflict' }] });
      }
      transitions.push(handoff);
      state = handoff.transition === 'claim' ? 'dispatching' : handoff.transition;
      return envelope({ sourceKey, statements: 1 });
    },
    async send(message) {
      assert.equal(message.threadId, threadId);
      sent.push(message);
      return envelope({ receipt: 'provider-receipt' });
    },
    async read(options) {
      assert.equal(options.threadId, threadId);
      assert.equal(options.includeOutputs, false);
      return envelope({ thread: { id: threadId }, turns });
    }
  };
  return { provider, transitions, sent, items: turns[0].items };
}

test('only a new Hub claim dispatches, including when two fresh readers race', async () => {
  const { provider, transitions, sent } = fixture();
  const attempts = await Promise.allSettled([dispatchHandoff(id, provider), dispatchHandoff(id, provider)]);
  assert.equal(attempts.filter(({ status }) => status === 'fulfilled').length, 1);
  assert.equal(sent.length, 1);
  assert.deepEqual(transitions.map(({ transition }) => transition), ['claim', 'accepted']);
  assert.equal(transitions[1].receipt, 'provider-receipt');
  assert.match(sent[0].prompt, /^Hub handoff 7re\./);
  assert.ok(sent[0].prompt.length < 200);
  assert.equal((await dispatchHandoff(id.toLowerCase(), provider)).state, 'accepted');
  assert.equal(sent.length, 1);
});

test('ambiguous send resumes without a resend and only exact native evidence advances it', async () => {
  const { provider, transitions, sent, items } = fixture();
  const send = provider.send.bind(provider);
  provider.send = async message => {
    await send(message);
    throw new Error('Connection closed before the receipt');
  };
  assert.equal((await dispatchHandoff(id, provider)).state, 'dispatching');
  const { prompt } = sent[0];
  items.push({ id: 'quoted-user', type: 'userMessage', content: [{ type: 'text', text: `Quote: ${prompt}` }] });
  items.push({ id: 'earlier-ack', type: 'agentMessage', text: 'Hub handoff 7re acknowledged.' });
  assert.equal((await dispatchHandoff(id, provider)).state, 'dispatching');
  items.pop();
  items.push({ id: 'destination-message', type: 'userMessage', content: [{ type: 'text', text: prompt }] });
  assert.equal((await dispatchHandoff(id, provider)).state, 'delivered');
  assert.match(transitions.at(-1).evidence[0].source_ref, /destination-message/);
  assert.equal(transitions.at(-1).evidence[0].kind, 'delivery');
  items.push({ id: 'destination-ack', type: 'agentMessage', text: 'Hub handoff 7re acknowledged.' });
  assert.equal((await dispatchHandoff(id, provider)).state, 'acknowledged');
  assert.match(transitions.at(-1).evidence[0].source_ref, /destination-ack/);
  assert.equal(transitions.at(-1).evidence[0].kind, 'acknowledgement');
  assert.equal((await dispatchHandoff(id, provider)).state, 'acknowledged');
  assert.deepEqual(transitions.map(({ transition }) => transition), ['claim', 'delivered', 'acknowledged']);
  assert.equal(sent.length, 1);
});

test('unavailable claims and mismatched native destinations never authorize sending', async () => {
  const first = fixture();
  first.provider.write_datalog = async () => envelope({ sourceKey: 'stale', statements: 1 });
  await assert.rejects(() => dispatchHandoff(id, first.provider), /claim/);
  assert.equal(first.sent.length, 0);

  const second = fixture('accepted');
  second.provider.read = async () => envelope({ thread: { id: otherThreadId }, turns: [{
    id: 'other-turn', items: [{ id: 'other-ack', type: 'agentMessage', text: 'Hub handoff 7re acknowledged.' }]
  }] });
  await assert.rejects(() => dispatchHandoff(id, second.provider), /destination/);
  assert.equal(second.transitions.length, 0);
  assert.equal(second.sent.length, 0);
});
