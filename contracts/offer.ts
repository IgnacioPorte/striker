// The offer contract (offer.ark) for TypeScript: its constructor values, the maker's quote
// encoding and signature, and the fill witness. Byte formats here are protocol; the Rust side
// implements the same and golden vectors pin both.
import { asset } from '@arkade-os/sdk';
import { schnorr } from '@noble/curves/secp256k1.js';
import { sha256 } from '@noble/hashes/sha2.js';
import { readFileSync } from 'node:fs';
import { type Artifact, type Instance, instantiate, type Operator } from './loader.js';

export const OFFER_ARTIFACT: Artifact = JSON.parse(readFileSync(new URL('./offer.json', import.meta.url), 'utf8'));

/** Which balance the maker sells; each side is its own spend path and its own quote tag. */
export const SELL_BTC = 0, BUY_BTC = 1;
export type Side = typeof SELL_BTC | typeof BUY_BTC;
export const FILL_FN = ['sellBtc', 'buyBtc'] as const;

export const QUOTE_TAG = 'striker/quote/v2';
export const QUOTE_LENGTH = 40;
const MAX_U63 = (1n << 63n) - 1n;
/** Bitcoin's supply cap in sats: the largest `maxFee`, far below 2^63 so `out.value + maxFee`
 * cannot overflow arkd's 64-bit script numbers. */
export const MAX_FEE = 2_100_000_000_000_000n;

export interface Quote {
  side: Side;
  rateNum: bigint;
  rateDen: bigint;
  floor: bigint;
  minFill: bigint;
  expiry: bigint;
}
/** What a quote signature is bound to: one maker key, one epoch, one asset (and the side). */
export interface QuoteTerms {
  maker: Uint8Array;
  epoch: bigint;
  asset: string;
}
/** Who may renew the offer, from when, and at what cost: Striker's tree-signer key (33-byte
 * compressed; its x-only form signs the renew leaf, its hex is the batch's only allowed cosigner),
 * the number of seconds before the coin's expiry from which renewal opens, and the most sats a
 * renewal may take from the coin as arkd's intent fee (the maker's choice, per offer). */
export interface RenewTerms {
  striker: Uint8Array;
  renewWindow: bigint;
  maxFee: bigint;
}
export interface OfferTerms extends QuoteTerms, RenewTerms {}

const concat = (...parts: Uint8Array[]) => {
  const out = new Uint8Array(parts.reduce((n, p) => n + p.length, 0));
  let o = 0;
  for (const p of parts) {
    out.set(p, o);
    o += p.length;
  }
  return out;
};
export function u64(v: bigint): Uint8Array {
  if (v < 0n || v > MAX_U63) throw new RangeError(`u63 out of range: ${v}`);
  const b = new Uint8Array(8);
  new DataView(b.buffer).setBigUint64(0, v, true);
  return b;
}

/** SHA256("striker/quote/v2" ‖ maker(32) ‖ epoch(u64 LE) ‖ asset id(34) ‖ side(1)). */
export function quoteTagHash(t: QuoteTerms, side: Side): Uint8Array {
  if (t.maker.length !== 32) throw new Error('maker key must be x-only (32 bytes)');
  const id = asset.AssetId.fromString(t.asset).serialize();
  return sha256(concat(new TextEncoder().encode(QUOTE_TAG), t.maker, u64(t.epoch), id, Uint8Array.of(side)));
}

/** rate_num ‖ rate_den ‖ floor ‖ min_fill ‖ expiry, each u64 LE < 2^63. */
export function encodeQuote(q: Quote): Uint8Array {
  if (q.rateNum <= 0n || q.rateDen <= 0n || q.minFill <= 0n) throw new RangeError('rate and min_fill must be positive');
  return concat(u64(q.rateNum), u64(q.rateDen), u64(q.floor), u64(q.minFill), u64(q.expiry));
}
/** BIP340 tagged hash SHA256(tag ‖ tag ‖ quote), with tag = quoteTagHash. */
export const quoteDigest = (t: QuoteTerms, side: Side, message: Uint8Array) => {
  const tag = quoteTagHash(t, side);
  return sha256(concat(tag, tag, message));
};
export function signQuote(t: QuoteTerms, q: Quote, secret: Uint8Array) {
  const message = encodeQuote(q);
  return { message, signature: schnorr.sign(quoteDigest(t, q.side, message), secret) };
}

export interface OfferContract extends Instance, OfferTerms {
  /** Arkade Script of the fill function for each side. */
  fill: [Uint8Array, Uint8Array];
  /** Arkade Script of the renew function. */
  renew: Uint8Array;
  /** The cosigner the renew function pins: hex of Striker's compressed tree-signer key. */
  cosigner: string;
  /** Tapleaf name of each spend path. */
  leaves: { fill: [string, string]; renew: string; owner: string; exit: string };
  /** Arkade witness for a fill (bottom to top). */
  fillWitness(side: Side, quote: Uint8Array, signature: Uint8Array): Uint8Array[];
}

export function offerContract(t: OfferTerms, operator: Operator): OfferContract {
  if (t.striker.length !== 33) throw new Error('striker key must be compressed (33 bytes)');
  if (t.renewWindow <= 0n) throw new RangeError('renew window must be positive');
  if (t.maxFee < 0n || t.maxFee > MAX_FEE) throw new RangeError(`max fee out of range: ${t.maxFee}`);
  const cosigner = Buffer.from(t.striker).toString('hex');
  const inst = instantiate(OFFER_ARTIFACT, {
    maker: t.maker,
    asset: t.asset,
    tagSellBtc: quoteTagHash(t, SELL_BTC),
    tagBuyBtc: quoteTagHash(t, BUY_BTC),
    striker: t.striker.slice(1),
    cosigner: new TextEncoder().encode(cosigner),
    renewWindow: t.renewWindow,
    maxFee: t.maxFee,
  }, operator);
  return {
    ...inst,
    ...t,
    fill: [inst.arkade.sellBtc!, inst.arkade.buyBtc!],
    renew: inst.arkade.renew!,
    cosigner,
    leaves: { fill: ['sellBtc', 'buyBtc'], renew: 'renew', owner: 'owner', exit: 'exit' },
    fillWitness: (side, quote, signature) => inst.witness(FILL_FN[side], { quoteSig: signature, quote }),
  };
}
