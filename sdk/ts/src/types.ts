// Wire types of the Striker API v1 (docs/api.md). Amounts and rates are decimal strings.

/** `"btc"` or an Arkade asset id (hex: txid ‖ group index u16 LE). */
export type AssetRef = string;
export const BTC: AssetRef = 'btc';

export interface Rate {
  num: string;
  den: string;
}

export interface Info {
  version: string;
  network: string;
  operator: { pubkey: string; url: string };
  striker: { pubkey: string; cosigner: string; renewWindow: string };
  fee: { bps: number; sats: string; address: string };
  round: { windowMs: number; signTimeoutMs: number };
  markets: { base: AssetRef; quote: AssetRef; minOrder: string }[];
}

export interface BookQuote {
  side: 'sellBtc' | 'buyBtc';
  rate: Rate;
  floor: string;
  minFill: string;
  expiry: string;
  message: string;
  signature: string;
}
export interface BookOffer {
  maker: string;
  epoch: string;
  asset: string;
  renew: { striker: string; window: string; maxFee: string };
  coin: { txid: string; vout: number; sats: string; units: string };
  quotes: BookQuote[];
}
export interface Book {
  offers: BookOffer[];
}

/** A coin offered to an order, as sent: outpoint, taproot tree and the leaf it is spent through. */
export interface OrderCoin {
  txid: string;
  vout: number;
  tapTree: string;
  leaf: string;
}

/** The order as signed (everything but `signature`). */
export interface OrderBody {
  market: { base: AssetRef; quote: AssetRef };
  sell: AssetRef;
  amount: { exact: 'in' | 'out'; value: string };
  limit: Rate;
  minFill: string;
  coins: OrderCoin[];
  payout: string;
  change: string;
  ttlMs: number;
  key: string;
  nonce: string;
}
export interface Order extends OrderBody {
  signature: string;
}

// ------------------------------------------------------------------ WebSocket messages

export interface SignRequest {
  type: 'sign';
  roundId: string;
  orderId: string;
  arkTx: string;
  checkpoints: Record<string, string>;
  fill: { sold: string; received: string; fee: string; makers: string[] };
  deadline: number;
}
export type ServerMessage =
  | SignRequest
  | Event
  | { type: 'book'; offers: BookOffer[] }
  | { type: 'settled'; orderId: string; arkTxid: string }
  | { type: 'rebuilt'; roundId: string }
  | { type: 'expired'; orderId: string }
  | { type: 'error'; orderId?: string; error: { code: string; message: string } };

/** An outpoint. */
export interface CoinRef {
  txid: string;
  vout: number;
}

export type TradeState = 'matched' | 'submitted' | 'settled' | 'failed';

/** One offer's trade in one round (docs/api.md §6.1), on the topics `trades` and `offer:<offerId>`. */
export interface TradeEvent {
  type: 'trade';
  cursor: number;
  /** Unix milliseconds. */
  time: number;
  tradeId: string;
  /** The offer's script, hex. */
  offerId: string;
  side: 'buyBtc' | 'sellBtc';
  assetId: string;
  state: TradeState;
  /** Sats into the offer and asset units out of it. */
  sats: string;
  units: string;
  quote: { quoteId: string; rate: Rate; expiry: string };
  /** What the offer holds once the trade settles. */
  remaining: { sats: string; units: string };
  /** From `submitted`. */
  txid?: string;
  oldCoin?: CoinRef;
  newCoin?: CoinRef;
  /** `failed` only: a stable code, and details for humans. */
  reason?: string;
  message?: string;
}

/** Striker renewed an offer's coin (docs/api.md §6.1), on the topic `offer:<offerId>`. */
export interface RenewalEvent {
  type: 'renewal';
  cursor: number;
  time: number;
  offerId: string;
  oldCoin: CoinRef;
  newCoin: CoinRef;
  fee: string;
  /** The batch's commitment transaction. */
  txid: string;
}

export type Event = TradeEvent | RenewalEvent;

export type ClientMessage =
  | { type: 'subscribe'; topics: string[]; since?: number }
  | { type: 'signature'; roundId: string; orderId: string; arkTx: string; checkpoints: Record<string, string> }
  | { type: 'refuse'; roundId: string; orderId: string; reason: string };
