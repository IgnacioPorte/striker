// Order authentication (docs/api.md §4): BIP340 by the order's key over
// SHA256(tag ‖ canonical JSON). Canonical JSON: object keys sorted, no whitespace, strings and
// integers only, so every implementation hashes the same bytes.
import { schnorr } from '@noble/curves/secp256k1.js';
import { sha256 } from '@noble/hashes/sha2.js';
import type { Order, OrderBody } from './types.js';

export const ORDER_TAG = 'striker/order/v1';
export const CANCEL_TAG = 'striker/cancel/v1';

const utf8 = (s: string) => new TextEncoder().encode(s);
const hex = (b: Uint8Array) => Buffer.from(b).toString('hex');
const unhex = (s: string) => Uint8Array.from(Buffer.from(s, 'hex'));

export function canonicalJson(v: unknown): string {
  if (v === null || typeof v === 'string' || typeof v === 'boolean') return JSON.stringify(v);
  if (typeof v === 'number') {
    if (!Number.isSafeInteger(v)) throw new Error(`canonical JSON allows safe integers only, got ${v}`);
    return String(v);
  }
  if (Array.isArray(v)) return `[${v.map(canonicalJson).join(',')}]`;
  if (typeof v === 'object') {
    const entries = Object.entries(v as Record<string, unknown>).filter(([, x]) => x !== undefined)
      .sort(([a], [b]) => (a < b ? -1 : a > b ? 1 : 0));
    return `{${entries.map(([k, x]) => `${JSON.stringify(k)}:${canonicalJson(x)}`).join(',')}}`;
  }
  throw new Error(`canonical JSON cannot encode ${typeof v}`);
}

const tagged = (tag: string, body: Uint8Array) => {
  const t = utf8(tag);
  const out = new Uint8Array(t.length + body.length);
  out.set(t);
  out.set(body, t.length);
  return sha256(out);
};

export const orderDigest = (body: OrderBody) => tagged(ORDER_TAG, utf8(canonicalJson(body)));
export const cancelDigest = (orderId: string) => tagged(CANCEL_TAG, utf8(orderId));

export function signOrder(body: OrderBody, secret: Uint8Array): Order {
  if (hex(schnorr.getPublicKey(secret)) !== body.key) throw new Error('order key is not the signing key');
  return { ...body, signature: hex(schnorr.sign(orderDigest(body), secret)) };
}

export function verifyOrder(order: Order): boolean {
  const { signature, ...body } = order;
  return schnorr.verify(unhex(signature), orderDigest(body), unhex(order.key));
}

export const signCancel = (orderId: string, secret: Uint8Array) => hex(schnorr.sign(cancelDigest(orderId), secret));
