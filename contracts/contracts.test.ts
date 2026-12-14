// Offline checks on the shared contract definitions: the checked-in artifact is compiled from the
// checked-in source, and the TypeScript loader reproduces the golden vectors byte for byte.
import { schnorr, secp256k1 } from '@noble/curves/secp256k1.js';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import { offerVectors } from './gen-vectors.js';
import { MAX_FEE, OFFER_ARTIFACT, offerContract } from './offer.js';

const read = (p: string) => readFileSync(new URL(p, import.meta.url), 'utf8');

test('offer.json is compiled from offer.ark as checked in (arkadec 0.2.0)', () => {
  const a = OFFER_ARTIFACT as any;
  assert.equal(a.compiler?.name, 'arkadec');
  assert.equal(a.compiler?.version, '0.2.0', 'recompile with the pinned arkadec: see contracts/README.md');
  const bundled = Object.values(a.source?.files ?? {}) as string[];
  assert.equal(bundled.length, 1);
  assert.equal(
    bundled[0],
    read('./offer.ark'),
    'offer.ark changed since offer.json was compiled: run npm run contracts',
  );
});

test('the TypeScript loader reproduces vectors/offer.json', () => {
  assert.deepEqual(offerVectors(), JSON.parse(read('./vectors/offer.json')));
});

test('the vectors cover a sellBtc quote and an asset group index at the script-number sign boundary', () => {
  const v = JSON.parse(read('./vectors/offer.json'));
  assert.equal(v.quote.fields.side, '1', 'quote: the maker sells the asset');
  assert.equal(v.quoteSellBtc.fields.side, '0', 'quoteSellBtc: the maker sells sats');
  assert.notDeepEqual(v.quoteSellBtc.fillWitness, v.quote.fillWitness);
  // gidx 0x8000 (u16 LE `0080`) is a 3-byte script number: push 03, then 00 80 00.
  assert.match(v.highGroupIndex.asset, /0080$/);
  assert.ok(v.highGroupIndex.arkadeScripts.buyBtc.startsWith('03008000'), 'gidx pushed as 3-byte script number');
  assert.notEqual(v.highGroupIndex.address, v.address);
});

test('the vectors cover a non-zero maxFee: only the renew script and the address change', () => {
  const v = JSON.parse(read('./vectors/offer.json'));
  assert.equal(v.inputs.maxFee, '0');
  assert.notEqual(v.nonZeroMaxFee.maxFee, '0');
  assert.notEqual(v.nonZeroMaxFee.arkadeScripts.renew, v.arkadeScripts.renew);
  assert.equal(v.nonZeroMaxFee.arkadeScripts.sellBtc, v.arkadeScripts.sellBtc);
  assert.equal(v.nonZeroMaxFee.arkadeScripts.buyBtc, v.arkadeScripts.buyBtc);
  assert.notEqual(v.nonZeroMaxFee.address, v.address);
});

test("maxFee is range-checked: 0 to Bitcoin's supply in sats", () => {
  const key = (n: number) => new Uint8Array(32).fill(n);
  const terms = (maxFee: bigint) => ({
    maker: schnorr.getPublicKey(key(1)),
    epoch: 0n,
    asset: '0c'.repeat(32) + '0100',
    striker: secp256k1.getPublicKey(key(3), true),
    renewWindow: 1n,
    maxFee,
  });
  const operator = { key: schnorr.getPublicKey(key(4)), exitDelaySeconds: 1536n };
  for (const bad of [-1n, MAX_FEE + 1n]) assert.throws(() => offerContract(terms(bad), operator), RangeError);
  offerContract(terms(MAX_FEE), operator);
});
