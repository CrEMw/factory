// oidc entrance: an external OpenID Connect provider via the Better Auth genericOAuth plugin. The browser goes to the provider
// and returns to /api/auth/callback/oidc (the redirect address registered at the provider); the identity comes from a verified
// ID token (issuer and keys from discovery).
// Settings: AUTH_OIDC_ISSUER (https), AUTH_OIDC_CLIENT_ID, AUTH_OIDC_CLIENT_SECRET or AUTH_OIDC_CLIENT_SECRET_FILE,
// AUTH_OIDC_SCOPES (space or comma separated, openid profile email by default), AUTH_OIDC_NAME (name on pages).
// Without issuer, client and secret the entrance is off. A user is created on first sign-in, as with other entrances:
// the provider policy decides whom to admit. Better Auth links the OIDC account to an existing hub user by email if the
// provider verified it (email_verified). So only a single-owner provider the hub trusts fits: any of its users signs in
// to the hub, and with their email signs in as the existing user with that email. An optional Entra pin instead
// admits a single tenant and user object ID, with a local email mapping.
import { readFileSync } from 'node:fs';
import { genericOAuth } from 'better-auth/plugins';
import { decodeJwt } from 'jose';
import { z } from 'zod';
import { envValue, type Env } from '#lib/server/identity/index';

export const OIDC_PROVIDER_ID = 'oidc';

const entraUserSchema = z.object({
  tenantId: z.guid(),
  userId: z.guid(),
  email: z.email()
});
type EntraUser = z.infer<typeof entraUserSchema>;
export type OidcSettings = {
  issuer: string; clientId: string; clientSecret: string; scopes: string[]; name: string; entraUser?: EntraUser;
};

function pinnedEntraUser(env: Env): EntraUser | undefined {
  const tenantId = envValue(env, 'AUTH_OIDC_ENTRA_TENANT_ID');
  const userId = envValue(env, 'AUTH_OIDC_ENTRA_USER_ID');
  const email = envValue(env, 'AUTH_OIDC_ENTRA_USER_EMAIL');
  if (!tenantId && !userId && !email) return undefined;
  const parsed = entraUserSchema.safeParse({
    tenantId: tenantId?.toLowerCase(),
    userId: userId?.toLowerCase(),
    email: email?.toLowerCase()
  });
  if (!parsed.success) throw new Error('AUTH_OIDC_ENTRA_TENANT_ID, AUTH_OIDC_ENTRA_USER_ID and AUTH_OIDC_ENTRA_USER_EMAIL require two GUIDs and a valid email');
  return parsed.data;
}

export function oidcSettings(env: Env): OidcSettings | undefined {
  const entraUser = pinnedEntraUser(env);
  const issuer = envValue(env, 'AUTH_OIDC_ISSUER')?.replace(/\/+$/, '');
  const clientId = envValue(env, 'AUTH_OIDC_CLIENT_ID');
  const file = envValue(env, 'AUTH_OIDC_CLIENT_SECRET_FILE');
  const clientSecret = envValue(env, 'AUTH_OIDC_CLIENT_SECRET') ?? (file ? readFileSync(file, 'utf8').trim() : undefined);
  if (entraUser) {
    if (!clientId || !clientSecret) throw new Error('An AUTH_OIDC_ENTRA user pin requires AUTH_OIDC_CLIENT_ID and a client secret');
    if (issuer?.toLowerCase() !== `https://login.microsoftonline.com/${entraUser.tenantId}/v2.0`) {
      throw new Error('An AUTH_OIDC_ENTRA user pin requires the matching tenant-specific AUTH_OIDC_ISSUER');
    }
  }
  if (!issuer || !clientId || !clientSecret) return undefined;
  if (new URL(issuer).protocol !== 'https:') throw new Error('AUTH_OIDC_ISSUER must be an https URL');
  const scopes = (envValue(env, 'AUTH_OIDC_SCOPES') ?? 'openid profile email').split(/[\s,]+/).filter(Boolean);
  if (entraUser && (!scopes.includes('openid') || !scopes.includes('profile'))) {
    throw new Error('An AUTH_OIDC_ENTRA user pin requires openid and profile in AUTH_OIDC_SCOPES');
  }
  return { issuer, clientId, clientSecret, scopes, name: envValue(env, 'AUTH_OIDC_NAME') ?? 'OIDC', ...(entraUser && { entraUser }) };
}

function entraUserInfo(idToken: string | undefined, user: EntraUser) {
  if (!idToken) return null;
  // requireIdTokenVerification makes Generic OAuth verify the ID token against discovery before asking for user info.
  const { tid, oid, sub, name } = decodeJwt(idToken);
  if (typeof tid !== 'string' || tid.toLowerCase() !== user.tenantId
      || typeof oid !== 'string' || oid.toLowerCase() !== user.userId
      || typeof sub !== 'string' || !sub) return null;
  // This account mapping is set locally for the verified object, independently of the token's email.
  return { id: sub, sub, email: user.email, emailVerified: true, name: typeof name === 'string' ? name : user.email };
}

export function oidcPlugin(s: OidcSettings) {
  const entraUser = s.entraUser;
  return genericOAuth({
    config: [
      {
        providerId: OIDC_PROVIDER_ID,
        name: s.name,
        discoveryUrl: `${s.issuer}/.well-known/openid-configuration`,
        // Without issuer and keys from discovery the provider is not registered: identity only from a verified ID token.
        requireIdTokenVerification: true,
        clientId: s.clientId,
        clientSecret: s.clientSecret,
        scopes: s.scopes,
        pkce: true,
        ...(entraUser && { getUserInfo: async ({ idToken }) => entraUserInfo(idToken, entraUser) })
      }
    ]
  });
}
