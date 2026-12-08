import { handleGraphqlHttp } from '#lib/server/graphql-transport';
import type { RequestHandler } from './$types';

export const POST: RequestHandler = ({ request, locals, url }) =>
  handleGraphqlHttp(request, { userId: locals.user?.id, origin: url.origin });
