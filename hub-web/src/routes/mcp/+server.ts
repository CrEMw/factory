import { requireMcpAuth } from '@better-auth/mcp';
import { auth } from '#lib/server/auth';
import { mcpHandler } from '#lib/server/mcp';
import type { RequestHandler } from './$types';

// MCP over stateless Streamable HTTP: POST only. The token is a Better Auth JWT bound to this address
// (audience). Without a token the client gets 401 with WWW-Authenticate and finds the authorization server
// via /.well-known/oauth-protected-resource/mcp.
let protectedHandler: ((req: Request) => Promise<Response>) | undefined;

function handler() {
  const keysOrigin = process.env.NODE_ENV === 'development'
    ? auth.options.baseURL
    : `http://127.0.0.1:${process.env.PORT ?? '8001'}`;
  protectedHandler ??= requireMcpAuth(
    auth,
    // sub (the user) reaches the tools via authInfo: mailbox writes on their behalf.
    (req, claims) =>
      mcpHandler.fetch(req, {
        authInfo: { token: '', clientId: String(claims.azp ?? claims.client_id ?? ''), scopes: [], extra: { sub: claims.sub } }
      }),
    {
    resource: `${auth.options.baseURL}/mcp`,
    // Vite serves Better Auth on the configured origin. Production fetches keys within the pod.
    jwksUrl: `${keysOrigin}/api/auth/jwks`
  });
  return protectedHandler;
}

export const POST: RequestHandler = ({ request }) => handler()(request);

const notAllowed: RequestHandler = () => new Response(null, { status: 405, headers: { allow: 'POST' } });
export const GET = notAllowed;
export const DELETE = notAllowed;
