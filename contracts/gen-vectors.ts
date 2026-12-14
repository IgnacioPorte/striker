// Writes contracts/vectors/offer.json: fixed inputs → every byte the offer contract derives.
// Each loader (TypeScript here, Rust later) must reproduce it exactly.
//   node --import tsx contracts/gen-vectors.ts
import { schnorr, secp256k1 } from '@noble/curves/secp256k1.js';
import { mkdirSync, writeFileSync } from 'node:fs';
import {
  BUY_BTC,
  encodeQuote,
  type OfferContract,
  offerContract,
  type OfferTerms,
  type Quote,
  quoteDigest,
  quoteTagHash,
  SELL_BTC,
} from './offer.js';

const hex = (b: Uint8Array) => Buffer.from(b).toString('hex');
const key = (n: number) => new Uint8Array(32).fill(n);

/** Everything the contract derives from its constructor values, without a quote. */
function instanceVectors(terms: OfferTerms, c: OfferContract, operatorKey: Uint8Array) {
  return {
    quoteTagHash: { sellBtc: hex(quoteTagHash(terms, SELL_BTC)), buyBtc: hex(quoteTagHash(terms, BUY_BTC)) },
    arkadeScripts: { sellBtc: hex(c.arkade.sellBtc!), buyBtc: hex(c.arkade.buyBtc!), renew: hex(c.renew) },
    leaves: Object.entries(c.leafScripts).map(([name, script]) => ({ name, script: hex(script) })),
    pkScript: hex(c.tree.pkScript),
    address: c.address('tark', operatorKey),
  };
}

/** One quote: its encoding, digest, signature (aux bytes zero) and the fill witness for its side. */
function quoteVectors(terms: OfferTerms, c: OfferContract, quote: Quote, makerSecret: Uint8Array) {
  const message = encodeQuote(quote), digest = quoteDigest(terms, quote.side, message);
  // Fixed aux bytes make the BIP340 signature deterministic, so it can be pinned too.
  const signature = schnorr.sign(digest, makerSecret, new Uint8Array(32));
  return {
    fields: Object.fromEntries(Object.entries(quote).map(([k, v]) => [k, v.toString()])),
    makerSecret: hex(makerSecret),
    encoded: hex(message),
    digest: hex(digest),
    signatureAuxZero: hex(signature),
    fillWitness: c.fillWitness(quote.side, message, signature).map(hex),
  };
}

export function offerVectors() {
  const operator = { key: schnorr.getPublicKey(key(0x0a)), exitDelaySeconds: 1536n };
  const makerSecret = key(0x0b);
  const terms = {
    maker: schnorr.getPublicKey(makerSecret),
    epoch: 7n,
    asset: hex(key(0x0c)) + '0100',
    striker: secp256k1.getPublicKey(key(0x0d), true),
    renewWindow: 43_200n,
    maxFee: 0n,
  };
  const c = offerContract(terms, operator);
  const buyBtc: Quote = {
    side: BUY_BTC,
    rateNum: 1n,
    rateDen: 100_000n,
    floor: 0n,
    minFill: 100_000_000n,
    expiry: 1_800_000_000n,
  };
  const sellBtc: Quote = {
    side: SELL_BTC,
    rateNum: 100_000n,
    rateDen: 1n,
    floor: 10_000n,
    minFill: 1_000n,
    expiry: 1_800_000_000n,
  };
  // Group index 0x8000 is the first that needs three bytes as a script number (its top bit would
  // read as a sign in two), so the `.gidx` push must be minimal-encoded the same by both loaders.
  const high = { ...terms, asset: hex(key(0x0c)) + '0080' };
  // A renewal that may pay arkd's fee: `maxFee` is pushed into the renew script (OP_0 when zero).
  const feeCapped = { ...terms, maxFee: 1_000n };
  return {
    description:
      'Offer contract (contracts/offer.ark → offer.json) instantiated with fixed inputs. Keys are x-only hex except striker (compressed); leaves are in tree order. `highGroupIndex` is the same instance with only the asset changed, `nonZeroMaxFee` with only maxFee changed.',
    inputs: {
      operatorKey: hex(operator.key),
      exitDelaySeconds: operator.exitDelaySeconds.toString(),
      maker: hex(terms.maker),
      epoch: terms.epoch.toString(),
      asset: terms.asset,
      striker: hex(terms.striker),
      renewWindow: terms.renewWindow.toString(),
      maxFee: terms.maxFee.toString(),
    },
    ...instanceVectors(terms, c, operator.key),
    quote: quoteVectors(terms, c, buyBtc, makerSecret),
    quoteSellBtc: quoteVectors(terms, c, sellBtc, makerSecret),
    highGroupIndex: {
      asset: high.asset,
      ...instanceVectors(high, offerContract(high, operator), operator.key),
    },
    nonZeroMaxFee: {
      maxFee: feeCapped.maxFee.toString(),
      ...instanceVectors(feeCapped, offerContract(feeCapped, operator), operator.key),
    },
  };
}

if (import.meta.url === `file://${process.argv[1]}`) {
  mkdirSync(new URL('./vectors/', import.meta.url), { recursive: true });
  writeFileSync(new URL('./vectors/offer.json', import.meta.url), JSON.stringify(offerVectors(), null, 2) + '\n');
  console.log('wrote contracts/vectors/offer.json');
}
