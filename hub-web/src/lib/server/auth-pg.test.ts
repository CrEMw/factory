// Better Auth on a real Postgres as role hub_web: sign-in, session, JWT keys and MCP client registration
// write and read the auth schema, while hub tables are closed to the role. tools/test-graph-pg.sh provides the database
// (HUB_TEST_AUTH_DB_URI: role hub_web with a password, migrations applied); without the variable the test is skipped
// (pnpm run test).
import { createServer } from 'node:http';
import type { AddressInfo } from 'node:net';
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { betterAuth } from 'better-auth';
import { memoryAdapter } from 'better-auth/adapters/memory';
import { exportJWK, generateKeyPair, SignJWT, type JWTPayload } from 'jose';
import pg from 'pg';
import { authOptions } from '#lib/server/auth-config';

/** Fake OIDC provider with real signed ID tokens for discovery and callback tests. */
async function fakeIdp() {
  const { publicKey, privateKey } = await generateKeyPair('RS256');
  const jwk = { ...(await exportJWK(publicKey)), kid: 'k1', alg: 'RS256' };
  let tokenReply: Record<string, string> | undefined;
  const server = createServer((req, res) => {
    const base = `http://127.0.0.1:${(server.address() as AddressInfo).port}`;
    const body =
      req.url === '/.well-known/openid-configuration'
        ? {
            issuer: base,
            authorization_endpoint: `${base}/authorize`,
            token_endpoint: `${base}/token`,
            userinfo_endpoint: `${base}/userinfo`,
            jwks_uri: `${base}/jwks`,
            id_token_signing_alg_values_supported: ['RS256']
          }
        : req.url === '/jwks'
          ? { keys: [jwk] }
          : req.url === '/token' ? tokenReply : null;
    res.writeHead(body ? 200 : 404, { 'content-type': 'application/json' }).end(body ? JSON.stringify(body) : '');
  });
  await new Promise<void>((ok) => server.listen(0, '127.0.0.1', ok));
  const issuer = `http://127.0.0.1:${(server.address() as AddressInfo).port}`;
  return {
    issuer,
    close: () => server.close(),
    lastIdToken: () => tokenReply!.id_token,
    async issue(claims: JWTPayload, nonce: string, signed = true) {
      const idToken = await new SignJWT({ ...claims, nonce })
        .setProtectedHeader({ alg: 'RS256', kid: 'k1' })
        .setIssuer(issuer).setAudience('hub-test').setSubject('pairwise-subject').setIssuedAt().setExpirationTime('5m')
        .sign(signed ? privateKey : (await generateKeyPair('RS256')).privateKey);
      tokenReply = { token_type: 'Bearer', access_token: 'fixture-access-token', id_token: idToken };
    }
  };
}

const uri = process.env.HUB_TEST_AUTH_DB_URI;
const BASE = 'http://localhost:8001';
const EMAIL = `dev15k-${process.pid}@test`;

test('pinned Entra callback links the allowed identity to the existing hub user even if its token email is different', async () => {
  const idp = await fakeIdp();
  const tenantId = 'aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa';
  const userId = 'bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb';
  const email = 'alice@example.org';
  const date = new Date();
  const tables = {
    user: [{ id: 'existing-edge-user', email, emailVerified: true, name: 'Alice', createdAt: date, updatedAt: date }],
    account: [] as { userId: string; accountId: string }[],
    session: [],
    verification: [],
    oauthResource: []
  };
  const opts = authOptions({
    baseURL: BASE,
    secret: 'test-only-not-a-secret-0000000000000000000000000',
    databaseUrl: 'postgresql://unused@localhost/unused',
    identity: {
      extraOrigins: [],
      oidc: {
        issuer: idp.issuer, clientId: 'hub-test', clientSecret: 's', scopes: ['openid', 'profile'], name: 'Test IdP',
        entraUser: { tenantId, userId, email }
      }
    }
  });
  const auth = betterAuth({ ...opts, database: memoryAdapter(tables) });
  async function callback(claims: JWTPayload, signed = true) {
    const start = await auth.handler(new Request(`${BASE}/api/auth/sign-in/social`, {
      method: 'POST',
      headers: { origin: BASE, 'content-type': 'application/json' },
      body: JSON.stringify({ provider: 'oidc', callbackURL: '/people', disableRedirect: true })
    }));
    assert.equal(start.status, 200);
    const to = new URL((await start.json()).url);
    const state = to.searchParams.get('state');
    const nonce = to.searchParams.get('nonce');
    assert.ok(state && nonce);
    await idp.issue(claims, nonce, signed);
    const cookie = start.headers.getSetCookie().map((entry) => entry.split(';')[0]).join('; ');
    return auth.handler(new Request(`${BASE}/api/auth/callback/oidc?${new URLSearchParams({ state, code: 'fixture-code' })}`, {
      headers: { cookie }
    }));
  }
  try {
    const allowed = await callback({ tid: tenantId, oid: userId, email: 'changed@example.org' });
    assert.equal(new URL(allowed.headers.get('location')!, BASE).pathname, '/people');
    assert.ok(allowed.headers.getSetCookie().some((cookie) => cookie.includes('session_token=')));
    assert.equal(tables.user.length, 1);
    assert.equal(tables.account.length, 1);
    assert.equal(tables.account[0].userId, 'existing-edge-user');
    assert.equal(tables.account[0].accountId, 'pairwise-subject');

    for (const [claims, signed] of [
      [{ tid: tenantId, oid: 'cccccccc-cccc-4ccc-8ccc-cccccccccccc', email, email_verified: true }, true],
      [{ tid: userId, oid: userId, email, email_verified: true }, true],
      [{ tid: tenantId, email, email_verified: true }, true],
      [{ tid: tenantId, oid: userId, email, email_verified: true }, false]
    ] as const) {
      const denied = await callback(claims, signed);
      assert.equal(denied.headers.getSetCookie().some((cookie) => cookie.includes('session_token=')), false);
      assert.ok(new URL(denied.headers.get('location')!, BASE).searchParams.has('error'));
    }
    // A client-posted ID token of the allowed user does not sign in: only the redirect does.
    await idp.issue({ tid: tenantId, oid: userId }, 'client-nonce');
    for (const path of ['sign-in/social', 'link-social']) {
      const posted = await auth.handler(new Request(`${BASE}/api/auth/${path}`, {
        method: 'POST',
        headers: { origin: BASE, 'content-type': 'application/json' },
        body: JSON.stringify({ provider: 'oidc', idToken: { token: idp.lastIdToken(), nonce: 'client-nonce' } })
      }));
      assert.equal(posted.status, 400);
      assert.equal(posted.headers.getSetCookie().some((cookie) => cookie.includes('session_token=')), false);
    }
    assert.equal(tables.session.length, 1);
    assert.equal(tables.user.length, 1);
    assert.equal(tables.account.length, 1);
  } finally {
    idp.close();
    await opts.database.end();
  }
});

test('Better Auth as hub_web: the auth schema works, public.tickets is closed', { skip: !uri && 'no HUB_TEST_AUTH_DB_URI' }, async () => {
  const opts = authOptions({
    baseURL: BASE,
    secret: 'test-only-not-a-secret-0000000000000000000000000',
    databaseUrl: uri!,
    identity: { dev: { login: EMAIL }, extraOrigins: [] }
  });
  const auth = betterAuth(opts);
  const db = new pg.Pool({ connectionString: uri, max: 1 });
  const req = (path: string, init: RequestInit = {}) =>
    auth.handler(new Request(`${BASE}/api/auth${path}`, { ...init, headers: { origin: BASE, ...init.headers } }));
  let clientId: string | undefined;
  try {
    const { rows: [who] } = await db.query('select current_user as u');
    assert.equal(who.u, 'hub_web');

    // Step 2.8: sign-in by the identity from the entrance in front of the hub via /sign-in/edge, its only path.
    const signIn = await req('/sign-in/edge', { method: 'POST', headers: { 'content-type': 'application/json' }, body: '{}' });
    assert.equal(signIn.status, 200, await signIn.clone().text());
    const cookie = signIn.headers.getSetCookie().map((c) => c.split(';')[0]).join('; ');
    assert.ok(cookie.includes('session_token'), cookie);

    const session = await req('/get-session', { headers: { cookie } });
    assert.equal(session.status, 200);
    assert.equal((await session.json())?.user?.email, EMAIL);

    const jwks = await req('/jwks');
    assert.equal(jwks.status, 200);
    assert.ok((await jwks.json()).keys.length >= 1);

    const reg = await req('/oauth2/register', {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ client_name: 'test 15k', redirect_uris: ['http://localhost:3999/callback'], token_endpoint_auth_method: 'none' })
    });
    const client = await reg.json();
    assert.ok(reg.status === 200 || reg.status === 201, JSON.stringify(client));
    clientId = client.client_id;
    assert.ok(clientId);

    await assert.rejects(
      db.query("insert into public.tickets(project, code, summary) values ('demo', 'x15k', 'x')"),
      (e: { code?: string }) => e.code === '42501'
    );
    await assert.rejects(db.query('select count(*) from public.tickets'), (e: { code?: string }) => e.code === '42501');

    // Step 2.8: the oidc provider (genericOAuth) takes addresses from discovery and sends the browser to the provider
    // with PKCE; the sign-in state is written to the auth schema under the same role.
    const idp = await fakeIdp();
    const oidcStarted = new Date(Date.now() - 1000);
    const oidcOpts = authOptions({
      baseURL: BASE,
      secret: 'test-only-not-a-secret-0000000000000000000000000',
      databaseUrl: uri!,
      identity: { oidc: { issuer: idp.issuer, clientId: 'hub-test', clientSecret: 's', scopes: ['openid', 'email'], name: 'Test IdP' } }
    });
    try {
      const oidcAuth = betterAuth(oidcOpts);
      const start = await oidcAuth.handler(
        new Request(`${BASE}/api/auth/sign-in/social`, {
          method: 'POST',
          headers: { origin: BASE, 'content-type': 'application/json' },
          body: JSON.stringify({ provider: 'oidc', callbackURL: '/', disableRedirect: true })
        })
      );
      const body = await start.json();
      assert.equal(start.status, 200, JSON.stringify(body));
      const to = new URL(body.url);
      assert.equal(`${to.origin}${to.pathname}`, `${idp.issuer}/authorize`);
      assert.equal(to.searchParams.get('client_id'), 'hub-test');
      assert.equal(to.searchParams.get('redirect_uri'), `${BASE}/api/auth/callback/oidc`);
      assert.equal(to.searchParams.get('code_challenge_method'), 'S256');
      // Without a hub-web session the header sign-in refuses: oidc does not enable dev.
      const edge = await oidcAuth.handler(
        new Request(`${BASE}/api/auth/sign-in/edge`, { method: 'POST', headers: { origin: BASE, 'content-type': 'application/json' }, body: '{}' })
      );
      assert.equal(edge.status, 401);
    } finally {
      idp.close();
      await oidcOpts.database.end();
      // The state of the started OIDC sign-in (state and code_verifier) is cleaned up right away.
      await db.query('delete from auth.verification where "createdAt" >= $1', [oidcStarted]);
    }
  } finally {
    // Cleanup under the same role: sessions go with the user (on delete cascade).
    if (clientId) await db.query('delete from auth."oauthClient" where "clientId" = $1', [clientId]);
    await db.query('delete from auth."user" where email = $1', [EMAIL]);
    await db.end();
    await opts.database.end();
  }
});
