// hub-web caller headers: node --test, no build (pnpm run test).
import { mock, test } from 'node:test';
import assert from 'node:assert/strict';
import { mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { getOptionalJson, hubFetch, hubHeaders, PREVIOUS_SECRET_MS, SECRET_TTL_MS } from '#lib/server/hub';
import { actions as documentActions, load as loadDocument } from '../../routes/d/[...path]/+page.server.ts';
import { actions as ticketActions } from '../../routes/t/[code]/+page.server.ts';

test('hubHeaders: no file, file, reread after cache; hubFetch retries with the previous secret on 401', async () => {
  mock.timers.enable({ apis: ['Date'], now: 1_000_000 });
  const dir = mkdtempSync(join(tmpdir(), 'hub-web-caller-'));
  const file = join(dir, 'secret');
  process.env.HUB_CALLER_SECRET_FILE = file;
  process.env.HUB_HTTP = 'http://hub.test';
  const warn = mock.method(console, 'warn', () => {});
  try {
    // No file: only the name, no Authorization.
    assert.deepEqual(hubHeaders({ 'content-type': 'application/json' }), {
      'content-type': 'application/json',
      'x-hub-caller': 'hub-web'
    });
    assert.equal(warn.mock.callCount(), 1);

    // File appears: the cached answer until the cache expires, then the secret is in the header.
    writeFileSync(file, 'old-secret\n');
    assert.equal(hubHeaders().authorization, undefined, 'cached for 30 s');
    mock.timers.tick(SECRET_TTL_MS);
    assert.deepEqual(hubHeaders(), { 'x-hub-caller': 'hub-web', authorization: 'Bearer old-secret' });

    // Rotation: new secret after the cache; a hub with the old one answers 401 to it, the retry uses the previous.
    writeFileSync(file, 'new-secret');
    mock.timers.tick(SECRET_TTL_MS);
    assert.equal(hubHeaders().authorization, 'Bearer new-secret');
    const seen: (string | undefined)[] = [];
    const oldHub = (async (_url: string, init: { headers: Record<string, string> }) => {
      seen.push(init.headers.authorization);
      return new Response(null, { status: init.headers.authorization === 'Bearer old-secret' ? 200 : 401 });
    }) as unknown as typeof fetch;
    assert.equal((await hubFetch(oldHub, '/api/tickets')).status, 200);
    assert.deepEqual(seen, ['Bearer new-secret', 'Bearer old-secret']);

    // The previous secret is forgotten after 15 minutes: 401 is returned without a retry.
    mock.timers.tick(PREVIOUS_SECRET_MS);
    seen.length = 0;
    assert.equal((await hubFetch(oldHub, '/api/tickets')).status, 401);
    assert.deepEqual(seen, ['Bearer new-secret']);

    // File removed: the header is without a secret again.
    rmSync(file);
    mock.timers.tick(SECRET_TTL_MS);
    assert.equal(hubHeaders().authorization, undefined);
  } finally {
    warn.mock.restore();
    mock.timers.reset();
    rmSync(dir, { recursive: true, force: true });
  }
});

test('getOptionalJson: route missing, hub failure and network error do not throw; data passes through', async () => {
  process.env.HUB_HTTP = 'http://hub.test';
  delete process.env.HUB_CALLER_SECRET_FILE;
  const warn = mock.method(console, 'warn', () => {});
  const logged = mock.method(console, 'error', () => {});
  const answer = (res: Response | Error) =>
    (async () => {
      if (res instanceof Error) throw res;
      return res;
    }) as unknown as typeof fetch;
  try {
    assert.equal(await getOptionalJson(answer(new Response('', { status: 404 })), '/l'), 'missing');
    assert.equal(await getOptionalJson(answer(new Response('lock timeout', { status: 500 })), '/l'), 'failed');
    assert.equal(await getOptionalJson(answer(new Error('connect refused')), '/l'), 'failed');
    assert.equal(await getOptionalJson(answer(new Response('not json', { status: 200 })), '/l'), 'failed');
    assert.deepEqual(await getOptionalJson(answer(new Response('{"links":[]}', { status: 200 })), '/l'), { links: [] });
    assert.equal(logged.mock.callCount(), 3, 'every failure is logged');
  } finally {
    logged.mock.restore();
    warn.mock.restore();
  }
});

test('browser loads expose exact Crockford edge IDs and accept old document payloads', async () => {
  process.env.HUB_HTTP = 'http://hub.test';
  const exact = '9223372036854775807';
  const id = '7ZZZZZZZZZZZZ';
  const paths = new Map([
    ['/api/documents/guide/read%20me.md?repo=acme%2Fhub', `{"body":"# Guide","documents":[{"edge_id":${exact},"path":"other.md"}]}`],
    ['/api/documents/old.md', '{"body":"# Old"}'],
    ['/api/graph?project=acme', `{"edges":[{"id":${exact},"src":"one","dst":"two"}]}`],
    ['/api/tickets/one/links', `{"links":[{"id":${exact},"key":"two"}],"documents":[]}`]
  ]);
  const fetch: typeof globalThis.fetch = async (input) => {
    const url = new URL(String(input));
    const response = paths.get(url.pathname + url.search);
    assert.ok(response);
    return new Response(response);
  };
  const document = (path: string, search = '') => loadDocument({
    fetch, params: { path }, url: new URL(`http://web.test/d/${path}${search}`), locals: {}
  } as unknown as Parameters<typeof loadDocument>[0]);
  assert.deepEqual((await document('guide/read me.md', '?repo=acme%2Fhub'))?.document.documents,
    [{ edge_id: id, path: 'other.md' }]);
  assert.equal((await document('old.md'))?.document.documents, undefined);
  assert.deepEqual(await getOptionalJson(fetch, '/api/graph?project=acme'),
    { edges: [{ id, src: 'one', dst: 'two' }] });
  assert.deepEqual(await getOptionalJson(fetch, '/api/tickets/one/links'),
    { links: [{ id, key: 'two' }], documents: [] });
});

test('page loads read as the signed-in person; without a session they send no actor', async () => {
  process.env.HUB_HTTP = 'http://hub.test';
  const seen: Record<string, string>[] = [];
  const fetch: typeof globalThis.fetch = async (_input, init) => {
    seen.push((init?.headers ?? {}) as Record<string, string>);
    return new Response('{"body":"# Doc"}');
  };
  const load = (locals: object) => loadDocument({
    fetch, params: { path: 'doc.md' }, url: new URL('http://web.test/d/doc.md'), locals
  } as unknown as Parameters<typeof loadDocument>[0]);
  await load({ user: { id: 'u1' }, sessionCreatedAt: 0 });
  await load({});
  assert.equal(seen[0]['x-hub-actor-kind'], 'human');
  assert.equal(seen[0]['x-hub-actor'], 'user:u1');
  assert.equal(seen[0]['x-hub-fresh'], undefined, 'an old session is not fresh');
  assert.equal(seen[1]['x-hub-actor-kind'], undefined);
  assert.equal(seen[1]['x-hub-actor'], undefined);
  assert.equal(seen[1]['x-hub-caller'], 'hub-web');
  assert.equal(await getOptionalJson(fetch, '/l', { kind: 'human', id: 'user:u2' }) !== 'failed', true);
  assert.equal(seen[2]['x-hub-actor'], 'user:u2');
});

test('document and ticket forms submit exact edge IDs and return 400 for invalid IDs', async () => {
  process.env.HUB_HTTP = 'http://hub.test';
  const exact = '9223372036854775807';
  const requests: unknown[][] = [];
  const fetch: typeof globalThis.fetch = async (input, init) => {
    requests.push([new URL(String(input)).pathname, init?.method, init?.body,
      new Headers(init?.headers).get('x-hub-actor')]);
    return Response.json({});
  };
  const event = (id: string, reason?: string) => {
    const form = new FormData();
    form.set('id', id);
    if (reason) form.set('reason', reason);
    return {
      request: new Request('http://web.test/', { method: 'POST', body: form }),
      fetch, locals: { user: { id: 'alice', name: 'Alice', email: 'alice@example.com' } }
    };
  };
  const document = (id: string) => event(id) as Parameters<typeof documentActions.confirm>[0];
  const ticket = (id: string, reason?: string) => event(id, reason) as Parameters<typeof ticketActions.confirm>[0];
  assert.deepEqual(await documentActions.confirm(document('7ZZZZZZZZZZZZ')), { linked: true });
  assert.deepEqual(await documentActions.reject(document('7zzzzzzzzzzzz')), { linked: true });
  assert.deepEqual(await ticketActions.confirm(ticket('7ZZZZZZZZZZZZ')), { linked: true });
  assert.deepEqual(await ticketActions.close(ticket('010', 'removed')), { linked: true });
  const invalid = await documentActions.confirm(document('01K1TA4VCV5351A3SHSFX'));
  assert.equal(invalid?.status, 400);
  assert.deepEqual(requests, [
    [`/api/edges/${exact}/confirm`, 'POST', '{}', 'user:alice'],
    [`/api/edges/${exact}/close`, 'POST', '{"reason":"rejected"}', 'user:alice'],
    [`/api/edges/${exact}/confirm`, 'POST', '{}', 'user:alice'],
    ['/api/edges/32/close', 'POST', '{"reason":"removed"}', 'user:alice']
  ]);
});
