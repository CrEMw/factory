import { createHash } from 'node:crypto';
import { GraphQLError, GraphQLID, GraphQLScalarType } from 'graphql';

export const GraphId = new GraphQLScalarType({
  ...GraphQLID.toConfig(),
  coerceInputValue(value) {
    if (typeof value === 'number' && Number.isInteger(value) && !Number.isSafeInteger(value)) {
      throw new GraphQLError('Send large IDs as strings');
    }
    return GraphQLID.coerceInputValue(value);
  }
});

const crockford = '0123456789ABCDEFGHJKMNPQRSTVWXYZ';
const maxId = (1n << 63n) - 1n;
const readOnlyEdgeId = /^0[0-9A-HJKMNP-TV-Z]{20}$/;

function encodeCrockford(number: bigint): string {
  let encoded = '';
  do {
    encoded = crockford[Number(number & 31n)] + encoded;
    number >>= 5n;
  } while (number);
  return encoded;
}

// A leading zero keeps an all-digit spelling from reading as a decimal number.
function encodeNumber(number: bigint): string {
  const encoded = encodeCrockford(number);
  return /^[0-9]{2,}$/.test(encoded) ? `0${encoded}` : encoded;
}

function encodeGraphId(id: unknown): string {
  if (typeof id === 'string' && /^[1-9][0-9]{0,18}$/.test(id) && BigInt(id) <= maxId) return encodeNumber(BigInt(id));
  throw new GraphQLError('Hub returned an invalid node ID');
}

export function encodeNodeId(id: unknown): string {
  return encodeGraphId(id).toLowerCase();
}

export function decodeNodeId(id: unknown): string {
  if (typeof id === 'string' && /^[0-9A-HJKMNP-TV-Z]{1,14}$/i.test(id)) {
    const key = id.toUpperCase();
    let number = 0n;
    for (const digit of key) number = (number << 5n) | BigInt(crockford.indexOf(digit));
    if (number > 0n && number <= maxId && encodeNumber(number) === key) return number.toString();
  }
  throw new GraphQLError('Invalid node ID');
}

export function encodeEdgeId(id: unknown): string {
  if (typeof id === 'string' && id.startsWith('[') && id.endsWith(']')) {
    const digest = createHash('sha256').update(id).digest('hex').slice(0, 24);
    return `0${encodeCrockford(BigInt(`0x${digest}`)).padStart(20, '0')}`;
  }
  return encodeGraphId(id);
}

export function parseEdgeId(id: unknown): string | undefined {
  try {
    return decodeNodeId(id);
  } catch {
    return undefined;
  }
}

export function decodeEdgeId(id: unknown): string {
  if (typeof id === 'string' && readOnlyEdgeId.test(id.toUpperCase())) throw new GraphQLError('Read-only edge IDs cannot be unlinked');
  return decodeNodeId(id);
}
