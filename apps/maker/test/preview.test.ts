import { test } from 'node:test';
import assert from 'node:assert/strict';
import { previewLots } from '../src/preview.js';
import { loadObserveConfig, FORK } from '../src/config.js';
import type { QuotePoint, QuoteVenue, VenueManifest } from '../src/ports.js';

const now = Date.parse('2026-12-02T20:30:00Z');
const config = () => loadObserveConfig({ MAKER_LOTS_SATS: '10000', MAKER_ETH_USDC_RAW_PER_ETH: '3000000000',
  MAKER_ETH_USDC_CEILING_RAW_PER_ETH: '3000000000', MAKER_VALUATION_OBSERVED_AT: '2026-12-02T20:00:00Z', MAKER_VALUATION_VALID_UNTIL: '2026-12-02T21:00:00Z' });
// Engine-facing fake port only; real RPC behavior is exercised in venue.fork.ts.
function venue(patch: Partial<QuotePoint> = {}): QuoteVenue {
  return { verify: async () => ({ blockNumber: FORK.blockNumber, blockHash: FORK.blockHash,
    baseFeePerGas: 100n } as VenueManifest), assertUnchanged: async () => {},
  quote: async (action, quantitySats) => ({ action, quantitySats, usdcRaw: action === 'buy-btc-exact-out' ? 10006000n : 9994000n,
    quoterGasEstimate: 100000n, priceImpactBps: 1n, initializedTicksCrossed: 1, blockNumber: FORK.blockNumber, blockHash: FORK.blockHash,
    readStartedAtMs: now, observedAtMs: now, ...patch }) };
}
test('preview maps each maker lot to both hedge directions and exposes conservative manual cost budgets', async () => {
  const out = await previewLots(venue(), config(), () => now);
  assert.equal(out.lots.length, 2);
  assert.equal(out.lots[0]!.terms.makerSide, 'sell-btc');
  assert.equal(out.lots[0]!.terms.hedgeLimitUsdcRaw, 10016006n);
  assert.equal(out.lots[0]!.marginUsdcRaw, 20012n); // 20 bp of 10,006,000 raw USDC.
  assert.equal(out.lots[1]!.terms.makerSide, 'buy-btc');
  assert.equal(out.gasBudget.totalWei, 36000000000000n);
  assert.equal(out.gasBudget.usdcRaw, 108000n);
});
test('direction/quantity/block mismatch, stale reads, excessive impact and insufficient gas refuse the entire preview', async () => {
  for (const patch of [
    { action: 'sell-btc-exact-in' as const }, { quantitySats: 1n }, { blockNumber: 1n }, { blockHash: '0x00' },
    { observedAtMs: now - 2001 }, { readStartedAtMs: now - 2001 }, { observedAtMs: now + 1 },
    { priceImpactBps: 101n }, { quoterGasEstimate: 350001n },
  ]) await assert.rejects(previewLots(venue(patch), config(), () => now));
  await assert.rejects(previewLots(venue(), { ...config(), maxGasUsdcRaw: 1n }, () => now), /gas/);
  await assert.rejects(previewLots(venue(), config(), () => now + 1800000), /valuation/);
  await assert.rejects(previewLots({ ...venue(), quote: async () => { throw new Error('quoter unavailable'); } }, config(), () => now), /unavailable/);
});

test('one stale quote at batch completion refuses the whole preview', async () => {
  const policy = config();
  let time = now;
  const fake = venue();
  await assert.rejects(previewLots({
    ...fake,
    quote: async (action, quantitySats) => {
      if (action === 'sell-btc-exact-in') time += 1;
      return { ...await fake.quote(action, quantitySats), readStartedAtMs: time, observedAtMs: time };
    },
    assertUnchanged: async () => { time += policy.maxReadAgeMs; },
  }, policy, () => time), /stale/);
});
