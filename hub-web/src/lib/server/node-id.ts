import { GraphQLError } from 'graphql';

const alphabet = 'ABCDEFGHIJKLMNOPQRSTUVWXYZ234567';
const uuid = /^[0-9a-f]{8}-(?:[0-9a-f]{4}-){3}[0-9a-f]{12}$/i;
const maxBigintId = (1n << 63n) - 1n;

function legacyId(id: string): bigint | undefined {
  if (!/^[1-9][0-9]{0,18}$/.test(id)) return undefined;
  const number = BigInt(id);
  if (number <= maxBigintId) return number;
}

export function encodeNodeId(id: unknown): string {
  if (typeof id !== 'string') throw new GraphQLError('Hub returned an invalid node ID');
  const scoped = uuid.test(id);
  const number = scoped ? BigInt(`0x${id.replaceAll('-', '')}`) : legacyId(id);
  if (number === undefined) throw new GraphQLError('Hub returned an invalid node ID');

  // RFC 4648 supplies zero bits on the right of a partial final group.
  let groups = number << (scoped ? 2n : 1n);
  let encoded = '';
  for (let i = 0; i < (scoped ? 26 : 13); i += 1) {
    encoded = alphabet[Number(groups & 31n)] + encoded;
    groups >>= 5n;
  }
  return encoded;
}

export function decodeNodeId(id: unknown, scoped: boolean): string {
  if (typeof id !== 'string') throw new GraphQLError('Invalid node ID');
  if (scoped ? uuid.test(id) : legacyId(id) !== undefined) return id.toLowerCase();
  if (id.length !== (scoped ? 26 : 13) || !/^[A-Z2-7]+$/.test(id)) throw new GraphQLError('Invalid node ID');

  let groups = 0n;
  for (const digit of id) groups = (groups << 5n) | BigInt(alphabet.indexOf(digit));
  const padding = scoped ? 2n : 1n;
  if (groups & ((1n << padding) - 1n)) throw new GraphQLError('Invalid node ID');
  const number = groups >> padding;
  if (!scoped) {
    if (number === 0n || number > maxBigintId) throw new GraphQLError('Invalid node ID');
    return number.toString();
  }
  const hex = number.toString(16).padStart(32, '0');
  return [hex.slice(0, 8), hex.slice(8, 12), hex.slice(12, 16), hex.slice(16, 20), hex.slice(20)].join('-');
}
