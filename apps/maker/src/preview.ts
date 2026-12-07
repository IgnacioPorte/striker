import type { ObserveConfig } from './config.js';
import type { HedgeAction, QuoteVenue } from './ports.js';
import { assertFresh, ceilDiv, hedgeBound, priceOffer, raw, valueGas } from './price.js';

/** One run, one pinned block, independent prices for discrete lots. Never extrapolate a signed rate. */
export async function previewLots(venue: QuoteVenue, config: ObserveConfig, clock = Date.now) {
  valueGas(0n, config.valuation, clock()); // Refuse an expired valuation before network work.
  const manifest = await venue.verify();
  if (config.maxFeePerGasWei < manifest.baseFeePerGas) throw new Error('gas fee budget below pinned block base fee');
  const totalWei = raw(config.gasUnits * config.maxFeePerGasWei + config.l1DataFeeWei + config.operatorFeeWei, 'total gas budget');
  const gasUsdcRaw = valueGas(totalWei, config.valuation, clock());
  if (gasUsdcRaw > config.maxGasUsdcRaw) throw new Error('gas budget exceeds USDC fee cap');
  const lots = [];
  for (const quantitySats of config.lotsSats) {
    for (const action of ['buy-btc-exact-out', 'sell-btc-exact-in'] satisfies HedgeAction[]) {
      const point = await venue.quote(action, quantitySats);
      if (point.action !== action || point.quantitySats !== quantitySats || point.blockNumber !== manifest.blockNumber ||
          point.blockHash.toLowerCase() !== manifest.blockHash.toLowerCase()) throw new Error('quote direction/quantity/block mismatch');
      assertFresh(point.readStartedAtMs, point.observedAtMs, config.maxReadAgeMs);
      assertFresh(point.observedAtMs, clock(), config.maxReadAgeMs);
      if (point.priceImpactBps < 0n || point.priceImpactBps > config.maxImpactBps) throw new Error('excessive quote price impact');
      // Quoter gas is a diagnostic lower bound, not a complete transaction estimate.
      if (point.quoterGasEstimate <= 0n || point.quoterGasEstimate + 100000n > config.gasUnits) throw new Error('gas budget lacks quoter plus 100000 unit execution overhead allowance');
      const bound = hedgeBound(action, point.usdcRaw, config.slippageBps);
      const adverseUsdcRaw = action === 'buy-btc-exact-out' ? bound - point.usdcRaw : point.usdcRaw - bound;
      const marginUsdcRaw = ceilDiv(point.usdcRaw * config.marginBps, 10000n);
      lots.push({ point, adverseUsdcRaw, marginUsdcRaw,
        terms: priceOffer({ action, quantitySats, usdcRaw: point.usdcRaw, gasUsdcRaw, adverseUsdcRaw, marginUsdcRaw }) });
    }
  }
  await venue.assertUnchanged();
  const completedAtMs = clock();
  valueGas(totalWei, config.valuation, completedAtMs);
  for (const lot of lots) assertFresh(lot.point.observedAtMs, completedAtMs, config.maxReadAgeMs);
  return {
    mode: 'observe' as const, historicalFork: true, capacity: 'discrete priced lots only; inventory not checked',
    policy: { lotsSats: config.lotsSats, maxReadAgeMs: config.maxReadAgeMs, slippageBps: config.slippageBps,
      marginBps: config.marginBps, maxImpactBps: config.maxImpactBps, maxGasUsdcRaw: config.maxGasUsdcRaw },
    manifest, completedAtMs, valuation: config.valuation,
    gasBudget: { source: 'manual rehearsal budget, not measured Base fees', totalWei, usdcRaw: gasUsdcRaw,
      gasUnits: config.gasUnits, maxFeePerGasWei: config.maxFeePerGasWei, l1DataFeeWei: config.l1DataFeeWei, operatorFeeWei: config.operatorFeeWei },
    lots,
  };
}
