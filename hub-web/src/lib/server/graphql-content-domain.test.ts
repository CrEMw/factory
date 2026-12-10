import assert from 'node:assert/strict';
import { test } from 'node:test';
import { graphql } from 'graphql';
import { createGraphqlContext } from '#lib/server/graphql-hub';
import { createGraphqlSchema, type GraphqlContext } from '#lib/server/graphql-schema';

const schema = createGraphqlSchema({ node_kinds: [], edge_types: [] });

test('typed content views keep document edge IDs and decimal mailbox cursors across Hub JSON', async t => {
  const originalHub = process.env.HUB_HTTP;
  process.env.HUB_HTTP = 'http://hub.test';
  t.after(() => {
    if (originalHub === undefined) delete process.env.HUB_HTTP;
    else process.env.HUB_HTTP = originalHub;
  });
  const context = createGraphqlContext({ userId: 'reader', async fetchImpl(input, init) {
    assert.equal(init?.method, 'GET');
    const url = new URL(String(input));
    const send = (json: string) => new Response(json, { headers: { 'content-type': 'application/json' } });
    if (url.pathname === '/api/documents/notes/Release%20Notes%20%23.md') {
      assert.equal(url.searchParams.get('repo'), 'owner/repo');
      return send('{"documents":[{"edge_id":9223372036854775807,"title":"Deployment"}]}');
    }
    assert.equal(url.pathname, '/api/mailbox/feed');
    assert.equal(url.searchParams.get('after_id'), '9223372036854775806');
    return send('[{"id":32,"agent":"reader-agent","text":"Old"},'
      + '{"id":9223372036854775807,"agent":"reader-agent","text":"Ready","other":{"id":9223372036854775807}}]');
  } });
  const rows = await context.request('GET', '/api/mailbox/feed?after_id=9223372036854775806') as
    { id: string | number; other?: { id: number } }[];
  assert.equal(rows[0].id, 32);
  assert.equal(rows[1].id, '9223372036854775807');
  assert.equal(typeof rows[1].other?.id, 'number');
  const result = await graphql({ schema, contextValue: context, source: `{
    document: graphView(input: { document: { path: "notes/Release Notes #.md", repo: "owner/repo" } }) {
      document { documents { edgeId title } }
    }
    mailbox: graphView(input: { mailbox: { afterId: "9223372036854775806" } }) { mailbox { id text } }
  }` });
  assert.equal(result.errors, undefined);
  assert.deepEqual(JSON.parse(JSON.stringify(result.data)), {
    document: { document: { documents: [{ edgeId: '7ZZZZZZZZZZZZ', title: 'Deployment' }] } },
    mailbox: { mailbox: [{ id: '32', text: 'Old' }, { id: '9223372036854775807', text: 'Ready' }] }
  });
});

test('typed mailbox exchange uses the authenticated user and preserves an empty reply', async () => {
  const context = { userId: 'reader', async request(method, path, body) {
    assert.equal(method, 'POST');
    assert.equal(path, '/api/mailbox/exchange-user');
    assert.deepEqual(body, { user_id: 'reader', agent: 'reader-agent', msg: 'Ready' });
    return null;
  }, async *changes() {} } satisfies GraphqlContext;
  const result = await graphql({ schema, contextValue: context, source: `mutation {
    graphCommand(input: { exchangeMailbox: { agent: "reader-agent", message: "Ready" } }) {
      exchangeMailbox { text }
    }
  }` });
  assert.equal(result.errors, undefined);
  assert.deepEqual(JSON.parse(JSON.stringify(result.data)), { graphCommand: { exchangeMailbox: { text: '' } } });
});
