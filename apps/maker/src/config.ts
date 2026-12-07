import { raw } from './price.js';
import type { Valuation } from './ports.js';

export const FORK = Object.freeze({
  blockNumber: 65258086n,
  blockHash: '0x07e13498ed8a6d5e2ab204b2e7311af097e4967fe5b26c24997b509894064253',
  originChainId: 8453, chainId: 31337,
});

export interface ObserveConfig {
  readonly rpcUrl: string;
  readonly lotsSats: readonly bigint[];
  readonly slippageBps: bigint;
  readonly marginBps: bigint;
  readonly maxImpactBps: bigint;
  readonly maxReadAgeMs: number;
  readonly gasUnits: bigint;
  readonly maxFeePerGasWei: bigint;
  readonly l1DataFeeWei: bigint;
  readonly operatorFeeWei: bigint;
  readonly maxGasUsdcRaw: bigint;
  readonly valuation: Readonly<Valuation>;
}

/** No DNS names, credentials or remote fallback at the executable boundary. */
export function localRpcUrl(value: string): string {
  const u = new URL(value);
  if (u.protocol !== 'http:' || !['127.0.0.1', '[::1]'].includes(u.hostname) ||
      u.username || u.password || u.search || u.hash || u.pathname !== '/') {
    throw new Error('MAKER_RPC_URL must be a credential-free loopback HTTP URL (127.0.0.1 or [::1])');
  }
  return u.href;
}

export function loadObserveConfig(env: NodeJS.ProcessEnv = process.env): ObserveConfig {
  if ((env.MAKER_MODE ?? 'observe') !== 'observe') throw new Error('only observe mode is allowed by this entry point');
  const pinned: Record<string, string> = {
    BASE_FORK_BLOCK: String(FORK.blockNumber), BASE_FORK_BLOCK_HASH: FORK.blockHash,
    BASE_ORIGIN_CHAIN_ID: '8453', LOCAL_FORK_CHAIN_ID: '31337', MAKER_DEMO_DECIMALS: '8',
  };
  for (const [key, value] of Object.entries(pinned)) if (env[key] !== undefined && env[key] !== value) throw new Error(`${key} differs from pinned fixture`);
  const integer = (key: string, fallback?: string, positive = false) => {
    const s = env[key] ?? fallback;
    if (!s || !/^(0|[1-9][0-9]*)$/.test(s)) throw new Error(`${key}: integer raw units required`);
    return raw(BigInt(s), key, positive);
  };
  const bps = (key: string, fallback: string) => {
    const n = integer(key, fallback);
    if (n >= 10000n) throw new Error(`${key}: bps must be less than 10000`);
    return n;
  };
  const lotStrings = (env.MAKER_LOTS_SATS ?? '10000,20000').split(',');
  if (lotStrings.length > 8 || new Set(lotStrings).size !== lotStrings.length) throw new Error('provide 1-8 distinct maker lots');
  const lotsSats = lotStrings.map(s => {
    if (!/^[1-9][0-9]*$/.test(s)) throw new Error('maker lots require positive integer sats');
    return raw(BigInt(s), 'maker lot', true);
  }).sort((a, b) => a < b ? -1 : a > b ? 1 : 0);
  const maxReadAgeMs = Number(integer('MAKER_MAX_READ_AGE_MS', '2000', true));
  if (!Number.isSafeInteger(maxReadAgeMs) || maxReadAgeMs > 60000) throw new Error('MAKER_MAX_READ_AGE_MS must be 1-60000');
  const time = (key: string) => {
    const value = env[key];
    if (!value || !/^\d{4}-\d{2}-\d{2}T.*Z$/.test(value) || !Number.isSafeInteger(Date.parse(value))) throw new Error(`manual valuation requires valid UTC ${key}`);
    return Date.parse(value);
  };
  const valuation = Object.freeze({ source: 'manual' as const,
    usdcRawPerEth: integer('MAKER_ETH_USDC_RAW_PER_ETH', undefined, true),
    conservativeCeiling: integer('MAKER_ETH_USDC_CEILING_RAW_PER_ETH', undefined, true),
    observedAtMs: time('MAKER_VALUATION_OBSERVED_AT'), validUntilMs: time('MAKER_VALUATION_VALID_UNTIL'),
  });
  return Object.freeze({
    rpcUrl: localRpcUrl(env.MAKER_RPC_URL ?? 'http://127.0.0.1:18547'), lotsSats: Object.freeze(lotsSats),
    slippageBps: bps('MAKER_SLIPPAGE_BPS', '10'), marginBps: bps('MAKER_MARGIN_BPS', '20'),
    maxImpactBps: bps('MAKER_MAX_IMPACT_BPS', '100'), maxReadAgeMs,
    // Explicit manual rehearsal budgets, not measured Base transaction fees.
    gasUnits: integer('MAKER_GAS_UNITS', '350000', true),
    maxFeePerGasWei: integer('MAKER_MAX_FEE_PER_GAS_WEI', '100000000', true),
    l1DataFeeWei: integer('MAKER_L1_DATA_FEE_WEI', '1000000000000'),
    operatorFeeWei: integer('MAKER_OPERATOR_FEE_WEI', '0'),
    maxGasUsdcRaw: integer('MAKER_MAX_GAS_USDC_RAW', '200000', true), valuation,
  });
}
