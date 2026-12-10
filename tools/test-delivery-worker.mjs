import assert from 'node:assert/strict';
import { generateKeyPairSync, verify } from 'node:crypto';
import { test } from 'node:test';
import { runDeliverySync } from './delivery-worker.mjs';

const { privateKey, publicKey } = generateKeyPairSync('rsa', { modulusLength: 2048 });
const now = new Date('2026-08-08T12:00:00Z');
const cloud = '00000000-0000-4000-8000-000000000001';
const task = 'a0aa0000-0000-4000-8000-000000000001';
const secret = 'example-internal-test-secret-more-than-32';
const config = {
  project: 'widgets', repositories: ['Acme/widgets', 'Acme/ops'], github_app_id: 7, github_installation_id: 22,
  jira_sites: { 'acme.atlassian.net': { cloud_id: cloud, projects: ['WORK'] } },
};
const input = { config, privateKey, jiraClientId: 'example-id', jiraClientSecret: 'example-secret', secret, now,
  waitForGitHub: async () => {} };

test('one pass restricts the App token, verifies Jira evidence and sends a complete graph', async () => {
  const seen = [];
  const pr = (number, fields = {}) => ({
    number, title: '', body: null, head: { ref: 'branch' }, updated_at: '2026-08-08T06:00:00Z', merged_at: null, ...fields,
  });
  const result = await runDeliverySync({ ...input, fetchImpl: async (url, options) => {
    assert.equal(options.redirect, 'error');
    const { method, headers } = options;
    seen.push([method, url.href]);
    if (url.pathname === '/app/installations/22/access_tokens') {
      assert.equal(method, 'POST');
      assert.deepEqual(JSON.parse(options.body), { repositories: ['widgets', 'ops'], permissions: { pull_requests: 'read' } });
      const [alg, claims, signature] = headers.authorization.slice('Bearer '.length).split('.');
      assert.equal(JSON.parse(Buffer.from(alg, 'base64url')).alg, 'RS256');
      assert.equal(JSON.parse(Buffer.from(claims, 'base64url')).iss, '7');
      assert.equal(verify('RSA-SHA256', Buffer.from(`${alg}.${claims}`), publicKey, Buffer.from(signature, 'base64url')), true);
      return Response.json({ token: 'ghs-example-installation' });
    }
    if (url.hostname === 'api.github.com') {
      assert.equal(headers.authorization, 'Bearer ghs-example-installation');
      if (url.pathname.endsWith('/pulls')) {
        if (url.pathname.includes('/ops/')) return Response.json([]);
        if (url.searchParams.get('state') === 'open' && url.searchParams.get('page') === '2') return Response.json([pr(10)]);
        if (url.searchParams.get('state') === 'open') return Response.json([
          pr(17, { title: 'Link WORK-1', body: 'https://acme.atlassian.net/browse/WORK-2\nhttps://unrelated.atlassian.net/browse/WORK-5',
            head: { ref: 'replit/task-23-description' } }),
        ], { headers: { Link: '<https://example.com/next>; rel="next"' } });
        return Response.json([pr(16, { merged_at: '2026-08-07T06:00:00Z' }), pr(15),
          pr(14, { updated_at: '2026-03-08T06:00:00Z', merged_at: '2026-03-08T06:00:00Z' })]);
      }
      if (url.pathname === '/repos/Acme/widgets/pulls/17/commits') return Response.json([
        { commit: { message: `Resolve WORK-3\n\nReplit-Task-Id: ${task.toUpperCase()}\nReplit-Merge-Attempt: MergeTask:a0aa0000-0000-4000-8000-000000000003:1` } },
      ]);
      if (url.pathname.endsWith('/issues/17/comments')) return Response.json([
        { user: { type: 'User' }, body: `See WORK-4 and https://replit.com/team/app/tasks/${task}` },
        { user: { type: 'Bot' }, body: 'WORK-6 Replit task #78' },
      ]);
      return Response.json([]);
    }
    if (url.hostname === 'auth.atlassian.com') {
      assert.equal(method, 'POST');
      assert.deepEqual(Object.fromEntries(new URLSearchParams(options.body)),
        { client_id: input.jiraClientId, client_secret: input.jiraClientSecret, grant_type: 'client_credentials' });
      return Response.json({ access_token: 'example-jira-token' });
    }
    if (url.hostname === 'api.atlassian.com') {
      assert.equal(url.pathname, `/ex/jira/${cloud}/rest/api/3/issue/bulkfetch`);
      assert.equal(headers.authorization, 'Bearer example-jira-token');
      const request = JSON.parse(options.body);
      assert.deepEqual(request.issueIdsOrKeys, ['WORK-1', 'WORK-2', 'WORK-3', 'WORK-4']);
      return Response.json({ issues: ['WORK-1', 'WORK-2', 'WORK-4'].map(key => ({ key })) });
    }
    assert.equal(url.href, 'http://hub-service:8000/api/delivery-graph/import');
    assert.equal(method, 'POST');
    assert.equal(headers.authorization, `Bearer ${secret}`);
    assert.equal(headers['x-hub-caller'], 'hub-delivery');
    assert.deepEqual(JSON.parse(options.body), { project: 'widgets', repositories: [
      { name: 'Acme/widgets', pull_requests: [
        { number: 10, issues: [], replit_tasks: [] },
        { number: 16, issues: [], replit_tasks: [] },
        { number: 17, issues: ['WORK-1', 'WORK-2', 'WORK-4'].map(key => `https://acme.atlassian.net/browse/${key}`),
          replit_tasks: ['23', task] },
      ] }, { name: 'Acme/ops', pull_requests: [] },
    ] });
    return new Response(null, { status: 204 });
  } });
  assert.deepEqual(result, { repositories: 2, pull_requests: 3, jira_links: 3, replit_links: 2, unverified_jira_keys: 1 });
  assert.equal(seen.some(([, url]) => /pulls\/1[45]\/commits/.test(url)), false);
  assert.deepEqual(seen.at(-1), ['POST', 'http://hub-service:8000/api/delivery-graph/import']);
});

test('fails a pass without a Hub write after an incomplete source response', async () => {
  const seen = [];
  await assert.rejects(runDeliverySync({ ...input, fetchImpl: async (url) => {
    seen.push(url.hostname);
    if (url.pathname.endsWith('/access_tokens')) return Response.json({ token: 'example-token' });
    if (url.hostname === 'api.github.com') return new Response(null, { status: 503 });
    throw new Error('unexpected network request');
  } }), /GitHub pull requests.*HTTP 503/);
  assert.equal(seen.includes('hub-service'), false);
});

test('rejects Jira retriable item errors before publishing any evidence', async () => {
  await assert.rejects(runDeliverySync({ ...input, fetchImpl: async (url) => {
    if (url.pathname.endsWith('/access_tokens')) return Response.json({ token: 'example-token' });
    if (url.hostname === 'api.github.com') {
      if (url.pathname === '/repos/Acme/widgets/pulls' && url.searchParams.get('state') === 'open') {
        return Response.json([{ number: 1, title: 'Link WORK-1', body: null, head: { ref: 'branch' },
          updated_at: now.toISOString(), merged_at: null }]);
      }
      return Response.json([]);
    }
    if (url.hostname === 'auth.atlassian.com') return Response.json({ access_token: 'example-token' });
    if (url.hostname === 'api.atlassian.com') return Response.json({ issues: [], issueErrors: [
      { id: '10000', errorMessage: 'A retriable upstream error' },
    ] });
    throw new Error('unexpected network request');
  } }), /Jira issues returned retryable errors/);
});

test('rejects invalid repository and Hub destinations before minting credentials', async () => {
  const fetchImpl = async () => { throw new Error('unexpected network request'); };
  await assert.rejects(runDeliverySync({ ...input, config: { ...config, repositories: ['Acme/widgets', 'Other/ops'] }, fetchImpl }), /configuration/);
  await assert.rejects(runDeliverySync({ ...input, hubHttp: 'http://acme@example.com:8000/path', fetchImpl }), /Hub origin/);
});

test('a pass without a project leaves repository membership to the graph', async () => {
  const { project: _, ...unassigned } = config;
  let body;
  await runDeliverySync({ ...input, config: { ...unassigned, repositories: ['Acme/ops'] }, fetchImpl: async (url, options) => {
    if (url.pathname.endsWith('/access_tokens')) return Response.json({ token: 'example-token' });
    if (url.hostname === 'api.github.com') return Response.json([]);
    body = JSON.parse(options.body);
    return new Response(null, { status: 204 });
  } });
  assert.deepEqual(body, { repositories: [{ name: 'Acme/ops', pull_requests: [] }] });
  const fetchImpl = async () => { throw new Error('unexpected network request'); };
  await assert.rejects(runDeliverySync({ ...input, config: { ...config, project: 'Widgets' }, fetchImpl }), /configuration/);
});
