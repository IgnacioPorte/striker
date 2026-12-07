import { test } from 'node:test';
import assert from 'node:assert/strict';
import { priceOffer, hedgeBound, valueGas, assertFresh } from '../src/price.js';

// Hand-derived teaching fixture from the reviewed maker plan. Pool fee is already in these quotes.
test('selling 10000 maker sats requires buying exactly 10000 cbBTC units, with all costs', () => {
  assert.deepEqual(priceOffer({ action: 'buy-btc-exact-out', quantitySats: 10000n, usdcRaw: 10006000n,
    gasUsdcRaw: 2000n, adverseUsdcRaw: 10000n, marginUsdcRaw: 20000n }), {
    makerSide: 'sell-btc', hedgeAction: 'buy-btc-exact-out', quantitySats: 10000n,
    hedgeLimitUsdcRaw: 10016000n, minRevenueDemoRaw: 1003800000n,
  });
});

test('buying maker BTC pays at most the exact-input hedge proceeds less costs', () => {
  assert.deepEqual(priceOffer({ action: 'sell-btc-exact-in', quantitySats: 10000n, usdcRaw: 9994000n,
    gasUsdcRaw: 2000n, adverseUsdcRaw: 10000n, marginUsdcRaw: 20000n }), {
    makerSide: 'buy-btc', hedgeAction: 'sell-btc-exact-in', quantitySats: 10000n,
    hedgeLimitUsdcRaw: 9984000n, maxPayoutDemoRaw: 996200000n,
  });
});

test('hedge protection rounds input ceilings up and output floors down, without doubling pool fees', () => {
  assert.equal(hedgeBound('buy-btc-exact-out', 10001n, 1n), 10003n);
  assert.equal(hedgeBound('sell-btc-exact-in', 10001n, 1n), 9999n);
  assert.equal(hedgeBound('sell-btc-exact-in', 10001n, 0n), 10001n);
  for (const bps of [-1n, 10000n]) assert.throws(() => hedgeBound('sell-btc-exact-in', 10001n, bps));
});

test('fee valuation rounds fractional raw USDC up and enforces valuation age and ceiling', () => {
  const valuation = { source: 'manual' as const, usdcRawPerEth: 3000000000n, conservativeCeiling: 3100000000n,
    observedAtMs: 1000, validUntilMs: 5000 };
  assert.equal(valueGas(1n, valuation, 2000), 1n);
  assert.equal(valueGas(1000000000000n, valuation, 2000), 3100n);
  assert.throws(() => valueGas(1n, valuation, 5000), /valuation/);
  assert.throws(() => valueGas(1n, valuation, 999), /valuation/);
  assert.throws(() => valueGas(1n, { ...valuation, conservativeCeiling: 1n }, 2000), /ceiling/);
});

test('nonpositive bid, unsafe bounds, wrong direction and stale or future reads refuse pricing', () => {
  const input = { action: 'sell-btc-exact-in' as const, quantitySats: 10000n, usdcRaw: 30000n,
    gasUsdcRaw: 10000n, adverseUsdcRaw: 10000n, marginUsdcRaw: 10000n };
  assert.throws(() => priceOffer(input), /payout/);
  assert.throws(() => priceOffer({ ...input, action: 'reversed' as never }), /action/);
  assert.throws(() => priceOffer({ ...input, quantitySats: 0n }), /quantity/);
  assert.throws(() => priceOffer({ ...input, gasUsdcRaw: -1n }), /gas/);
  assert.throws(() => priceOffer({ ...input, action: 'buy-btc-exact-out', usdcRaw: (1n << 63n) - 1n }), /u63/);
  assert.doesNotThrow(() => assertFresh(1000, 3000, 2000));
  assert.throws(() => assertFresh(1000, 3001, 2000), /stale/);
  assert.throws(() => assertFresh(1001, 1000, 2000), /future/);
});
