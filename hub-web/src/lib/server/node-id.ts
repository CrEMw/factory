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
const rfc4648 = 'ABCDEFGHIJKLMNOPQRSTUVWXYZ234567';
const crockfordId = /^[0-9A-HJKMNP-TV-Z]+$/;
const uuid = /^[0-9a-f]{8}-(?:[0-9a-f]{4}-){3}[0-9a-f]{12}$/i;
const maxBigintId = (1n << 63n) - 1n;
const maxUuidId = (1n << 128n) - 1n;
const readOnlyEdgeId = /^0[0-9A-HJKMNP-TV-Z]{20}$/;

function decimalId(id: string): bigint | undefined {
  if (!/^[1-9][0-9]{0,18}$/.test(id)) return undefined;
  const number = BigInt(id);
  if (number <= maxBigintId) return number;
}

function encodeCrockford(number: bigint): string {
  let encoded = '';
  do {
    encoded = crockford[Number(number & 31n)] + encoded;
    number >>= 5n;
  } while (number);
  return encoded;
}

function readBase32(id: string, alphabet: string): bigint {
  let number = 0n;
  for (const digit of id) number = (number << 5n) | BigInt(alphabet.indexOf(digit));
  return number;
}

function isRfcId(id: string, width: number, padding: number): boolean {
  return id.length === width && /^[A-Z2-7]+$/.test(id) &&
    (rfc4648.indexOf(id[id.length - 1]) & ((1 << padding) - 1)) === 0;
}

function rfcBigintId(id: string): bigint | undefined {
  if (!isRfcId(id, 13, 1)) return undefined;
  const number = readBase32(id, rfc4648) >> 1n;
  if (number > 0n && number <= maxBigintId) return number;
}

function normalizeCrockford(id: string, scoped: boolean): string | undefined {
  if (!/^[0-9A-Za-z]+(?:-[0-9A-Za-z]+)*$/.test(id)) return undefined;
  const spelling = id.replaceAll('-', '').toUpperCase();
  // Case, grouping and lookalike aliases must not reinterpret a legacy spelling.
  if (scoped ? isRfcId(spelling, 26, 2) : rfcBigintId(spelling) !== undefined) return undefined;
  const normalized = spelling.replaceAll('O', '0').replace(/[IL]/g, '1');
  if (crockfordId.test(normalized)) return normalized;
}

function encodeBigint(number: bigint): string {
  const encoded = encodeCrockford(number);
  return /^[0-9]{2,}$/.test(encoded) ? `0${encoded}` : encoded;
}

function encodeUuid(number: bigint): string {
  const encoded = encodeCrockford(number);
  return isRfcId(encoded, 26, 2) ? `0${encoded}` : encoded;
}

function encodeGraphId(id: unknown): string {
  if (typeof id === 'string') {
    if (uuid.test(id)) return encodeUuid(BigInt(`0x${id.replaceAll('-', '')}`));
    const number = decimalId(id);
    if (number !== undefined) return encodeBigint(number);
  }
  throw new GraphQLError('Hub returned an invalid node ID');
}

export function encodeNodeId(id: unknown): string {
  return encodeGraphId(id).toLowerCase();
}

function decodeBigint(id: string): bigint | undefined {
  const legacy = decimalId(id) ?? rfcBigintId(id);
  if (legacy !== undefined) return legacy;
  const normalized = normalizeCrockford(id, false);
  if (normalized && normalized.length <= 14) {
    const number = readBase32(normalized, crockford);
    if (number > 0n && number <= maxBigintId && encodeBigint(number) === normalized) return number;
  }
}

export function decodeNodeLookupId(id: unknown, scoped: boolean): string {
  if (scoped && typeof id === 'string') {
    const historical = decodeBigint(id);
    if (historical !== undefined) return historical.toString();
  }
  return decodeNodeId(id, scoped);
}

export function decodeNodeId(id: unknown, scoped: boolean): string {
  if (typeof id !== 'string') throw new GraphQLError('Invalid node ID');
  if (!scoped) {
    const number = decodeBigint(id);
    if (number === undefined) throw new GraphQLError('Invalid node ID');
    return number.toString();
  }
  if (uuid.test(id)) return id.toLowerCase();

  let number: bigint;
  if (isRfcId(id, 26, 2)) {
    number = readBase32(id, rfc4648) >> 2n;
  } else {
    const normalized = normalizeCrockford(id, true);
    if (!normalized || normalized.length > 27) throw new GraphQLError('Invalid node ID');
    number = readBase32(normalized, crockford);
    if (number > maxUuidId || encodeUuid(number) !== normalized) throw new GraphQLError('Invalid node ID');
  }
  const hex = number.toString(16).padStart(32, '0');
  return [hex.slice(0, 8), hex.slice(8, 12), hex.slice(12, 16), hex.slice(16, 20), hex.slice(20)].join('-');
}

export function encodeEdgeId(id: unknown): string {
  if (typeof id === 'string' && id.startsWith('[') && id.endsWith(']')) {
    const digest = createHash('sha256').update(id).digest('hex').slice(0, 24);
    return `0${encodeCrockford(BigInt(`0x${digest}`)).padStart(20, '0')}`;
  }
  return encodeGraphId(id);
}

export function parseEdgeId(id: unknown): string | undefined {
  if (typeof id === 'string') return decodeBigint(id)?.toString();
}

export function decodeEdgeId(id: unknown, scoped = false): string {
  if (typeof id === 'string' && readOnlyEdgeId.test(id.toUpperCase())) throw new GraphQLError('Read-only edge IDs cannot be unlinked');
  if (scoped) return decodeNodeId(id, true);
  const key = parseEdgeId(id);
  if (key === undefined) throw new GraphQLError('Invalid edge ID');
  return key;
}
