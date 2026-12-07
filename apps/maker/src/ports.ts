// Normalized observe-only boundary. No venue SDK, covenant, signer or transaction types.
export type HedgeAction = 'buy-btc-exact-out' | 'sell-btc-exact-in';
export interface Valuation {
  source: 'manual';
  usdcRawPerEth: bigint;
  conservativeCeiling: bigint;
  observedAtMs: number;
  validUntilMs: number;
}
export interface QuotePoint {
  action: HedgeAction;
  quantitySats: bigint; // 1 sat = 1 cbBTC raw unit, after verified 8-decimal metadata.
  usdcRaw: bigint; // 6 decimals; never Arkade demo units.
  quoterGasEstimate: bigint;
  priceImpactBps: bigint;
  initializedTicksCrossed: number;
  blockNumber: bigint;
  blockHash: string;
  readStartedAtMs: number;
  observedAtMs: number;
}
export interface VenueManifest {
  executionChainId: number;
  originChainId: number;
  blockNumber: bigint;
  blockHash: string;
  blockTimestamp: bigint;
  baseFeePerGas: bigint;
  contracts: Record<string, { address: string; codeHash: string }>;
  tokenImplementations: Record<string, { address: string; codeHash: string }>;
  tokenMetadata: { cbbtcDecimals: number; usdcDecimals: number; demoDecimals: number };
  poolTokens: { token0: string; token1: string; fee: number };
  liquidity: bigint;
  sqrtPriceX96: bigint;
  tickSpacing: number;
}
export interface QuoteVenue {
  verify(): Promise<VenueManifest>;
  quote(action: HedgeAction, quantitySats: bigint): Promise<QuotePoint>;
  assertUnchanged(): Promise<void>;
}
