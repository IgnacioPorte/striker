import type { HedgeAction, Valuation } from './ports.js';

const U63 = (1n << 63n) - 1n;
export function raw(value: bigint, name: string, positive = false): bigint {
  if (value < (positive ? 1n : 0n) || value > U63) throw new RangeError(`${name}: positive/nonnegative u63 required`);
  return value;
}
export const ceilDiv = (a: bigint, b: bigint) => (a + b - 1n) / b;

function actionCheck(action: HedgeAction) {
  if (action !== 'buy-btc-exact-out' && action !== 'sell-btc-exact-in') throw new Error('unsupported hedge action');
}

export function assertFresh(observedAtMs: number, nowMs: number, maxAgeMs: number) {
  if (![observedAtMs, nowMs, maxAgeMs].every(Number.isSafeInteger) || maxAgeMs < 1) throw new Error('invalid read clock');
  if (observedAtMs > nowMs) throw new Error('future read or clock regression');
  if (nowMs - observedAtMs > maxAgeMs) throw new Error('stale quote read');
}

export function valueGas(gasWei: bigint, valuation: Valuation, nowMs: number): bigint {
  raw(gasWei, 'gas');
  raw(valuation.usdcRawPerEth, 'valuation', true);
  raw(valuation.conservativeCeiling, 'valuation ceiling', true);
  if (valuation.source !== 'manual' || !Number.isSafeInteger(nowMs) ||
      !Number.isSafeInteger(valuation.observedAtMs) || !Number.isSafeInteger(valuation.validUntilMs) ||
      valuation.observedAtMs > nowMs || nowMs >= valuation.validUntilMs ||
      valuation.validUntilMs - valuation.observedAtMs > 3600000) throw new Error('expired or invalid manual valuation');
  if (valuation.conservativeCeiling < valuation.usdcRawPerEth) throw new Error('valuation ceiling below mark');
  return raw(ceilDiv(gasWei * valuation.conservativeCeiling, 10n ** 18n), 'valued gas');
}

export function hedgeBound(action: HedgeAction, usdcRaw: bigint, slippageBps: bigint): bigint {
  actionCheck(action); raw(usdcRaw, 'USDC amount', true);
  if (slippageBps < 0n || slippageBps >= 10000n) throw new Error('slippage bps out of range');
  return raw(action === 'buy-btc-exact-out'
    ? ceilDiv(usdcRaw * (10000n + slippageBps), 10000n)
    : usdcRaw * (10000n - slippageBps) / 10000n, 'hedge limit', true);
}

export interface PriceInput {
  action: HedgeAction;
  quantitySats: bigint;
  usdcRaw: bigint;
  gasUsdcRaw: bigint;
  adverseUsdcRaw: bigint;
  marginUsdcRaw: bigint;
}
export function priceOffer(input: PriceInput) {
  const { action, quantitySats, usdcRaw, gasUsdcRaw, adverseUsdcRaw, marginUsdcRaw } = input;
  actionCheck(action);
  raw(quantitySats, 'quantity', true); raw(usdcRaw, 'USDC amount', true);
  raw(gasUsdcRaw, 'gas'); raw(adverseUsdcRaw, 'adverse allowance'); raw(marginUsdcRaw, 'margin');
  // Pool fee and impact are already embedded in usdcRaw. Demo USD is paper-valued at 100 raw/USDC raw.
  if (action === 'buy-btc-exact-out') return {
    makerSide: 'sell-btc' as const, hedgeAction: action, quantitySats,
    hedgeLimitUsdcRaw: raw(usdcRaw + adverseUsdcRaw, 'hedge limit', true),
    minRevenueDemoRaw: raw((usdcRaw + adverseUsdcRaw + gasUsdcRaw + marginUsdcRaw) * 100n, 'ask revenue', true),
  };
  const payout = usdcRaw - adverseUsdcRaw - gasUsdcRaw - marginUsdcRaw;
  if (payout <= 0n) throw new Error('nonpositive bid payout after costs');
  return { makerSide: 'buy-btc' as const, hedgeAction: action, quantitySats,
    hedgeLimitUsdcRaw: raw(usdcRaw - adverseUsdcRaw, 'hedge limit', true),
    maxPayoutDemoRaw: raw(payout * 100n, 'bid payout', true) };
}
