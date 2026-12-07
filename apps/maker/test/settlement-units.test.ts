import { test } from 'node:test';
import assert from 'node:assert/strict';
import { schnorr } from '@noble/curves/secp256k1.js';
import { allocate, BTC, encodeQuote, minRateFor, SELL_ASSET, SELL_BTC, swapCovenant, type Coin, type Quote, type SwapTerms } from '@striker/core';
import { priceOffer } from '../src/price.js';

test('maker quantity includes Striker fees and excludes carrier dust in both teaching fixtures', () => {
  const asset = 'ab'.repeat(32) + '0000';
  const pubkey = (n: number) => schnorr.getPublicKey(new Uint8Array(32).fill(n));
  const script = Uint8Array.from([0x51, 0x20, ...pubkey(3)]);
  const chain = { server: pubkey(1), emulatorKey: pubkey(2), hrp: 'tark' };
  for (const ask of [true, false]) {
    const priced = priceOffer({ action: ask ? 'buy-btc-exact-out' : 'sell-btc-exact-in', quantitySats: 10000n,
      usdcRaw: ask ? 10006000n : 9994000n, gasUsdcRaw: 2000n, adverseUsdcRaw: 10000n, marginUsdcRaw: 20000n });
    const q: Quote = { side: ask ? SELL_BTC : SELL_ASSET, rateNum: ask ? 100380n : 1n,
      rateDen: ask ? 1n : 99620n, floor: 0n, minFill: 1n, expiry: 2000000000n };
    const t: SwapTerms = { sell: ask ? asset : BTC, buy: ask ? BTC : asset, receive: script, refund: script,
      // The bid's fee rounds from 30.093 to 31 sats; 1 bp accommodates that rounding.
      feeScript: script, rate: minRateFor(q, 30n, ask ? 0n : 1n), feeBps: 30n, deadline: 2000000000n,
      refundPubkey: pubkey(3), dust: 330n, exitDelay: 1536n };
    const coin = { txid: 'cd'.repeat(32), vout: 0, value: ask ? 330 : 10361,
      ...(ask ? { assets: [{ assetId: asset, amount: String(priced.minRevenueDemoRaw) }] } : {}) } as Coin;
    // allocate only consumes economic terms; no signature is created or published.
    const out = allocate({ swap: swapCovenant(chain, t), coin }, { quote: q, message: encodeQuote(q), signature: new Uint8Array(64) }, asset);
    assert.equal(out.makerSats, ask ? -10000n : 10000n);
    assert.equal(out.makerAsset, ask ? 1003800000n : -996200000n);
    assert.equal(out.fee, ask ? 30n : 31n);
    assert.equal(out.receive.amount, ask ? 10300n : 330n);
    if (!ask) {
      const zeroSlip = swapCovenant(chain, { ...t, rate: minRateFor(q, 30n, 0n) });
      assert.throws(() => allocate({ swap: zeroSlip, coin }, { quote: q, message: encodeQuote(q), signature: new Uint8Array(64) }, asset), /min_rate/);
    }
  }
});
