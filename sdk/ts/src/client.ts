// HTTP + WebSocket client for the Striker API v1 (docs/api.md), and `trade()`: one order from
// placement to settlement, checking the settlement before signing it.
import { ArkAddress, SingleKey, Transaction } from '@arkade-os/sdk';
import { schnorr } from '@noble/curves/secp256k1.js';
import { randomBytes } from '@noble/hashes/utils.js';
import { checkFill, FillRefused, signFill, type TakerCoin } from './check.js';
import { signCancel, signOrder } from './order.js';
import type { Book, ClientMessage, Info, Order, OrderBody, Rate, ServerMessage, SignRequest } from './types.js';

const hex = (b: Uint8Array) => Buffer.from(b).toString('hex');
const b64 = (b: Uint8Array) => Buffer.from(b).toString('base64');

export class StrikerError extends Error {
  constructor(readonly code: string, message: string, readonly status?: number) {
    super(`${code}: ${message}`);
    this.name = 'StrikerError';
  }
}

export class StrikerClient {
  readonly base: string;
  constructor(base: string) {
    this.base = base.replace(/\/+$/, '');
  }

  private async request<T>(
    method: string,
    path: string,
    body?: unknown,
    headers: Record<string, string> = {},
  ): Promise<T> {
    const res = await fetch(`${this.base}${path}`, {
      method,
      headers: { ...(body === undefined ? {} : { 'content-type': 'application/json' }), ...headers },
      ...(body === undefined ? {} : { body: JSON.stringify(body) }),
    });
    const text = await res.text();
    const json = text ? JSON.parse(text) : undefined;
    if (!res.ok) throw new StrikerError(json?.error?.code ?? 'http_error', json?.error?.message ?? text, res.status);
    return json as T;
  }

  info() {
    return this.request<Info>('GET', '/v1/info');
  }
  book(base: string, quote: string) {
    return this.request<Book>('GET', `/v1/book?base=${encodeURIComponent(base)}&quote=${encodeURIComponent(quote)}`);
  }
  async placeOrder(order: Order) {
    return (await this.request<{ orderId: string }>('POST', '/v1/orders', order)).orderId;
  }
  async cancel(orderId: string, secret: Uint8Array) {
    await this.request('DELETE', `/v1/orders/${encodeURIComponent(orderId)}`, undefined, {
      'Striker-Signature': signCancel(orderId, secret),
    });
  }

  /** Opens the WebSocket (`/v1/ws`); resolves once connected. */
  connect(onMessage: (m: ServerMessage) => void): Promise<{ send(m: ClientMessage): void; close(): void }> {
    const ws = new WebSocket(`${this.base.replace(/^http/, 'ws')}/v1/ws`);
    return new Promise((resolve, reject) => {
      ws.onopen = () => resolve({ send: m => ws.send(JSON.stringify(m)), close: () => ws.close() });
      ws.onerror = () => reject(new StrikerError('ws_error', `cannot connect to ${this.base}/v1/ws`));
      ws.onmessage = e => onMessage(JSON.parse(String(e.data)) as ServerMessage);
    });
  }
}

export interface TradeParams {
  api: string;
  /** The operator's checkpoint tapscript (hex), read from arkd's `/v1/info`, not from Striker. */
  checkpointTapscript: string;
  secret: Uint8Array;
  coins: TakerCoin[];
  market: { base: string; quote: string };
  sell: string;
  amount: { exact: 'in' | 'out'; value: bigint };
  limit: Rate;
  minFill?: bigint;
  payout: string;
  change: string;
  ttlMs?: number;
  /** Called for every settlement refused by the check (the order is then cancelled). */
  onRefused?: (reason: string, request: SignRequest) => void;
}

export interface TradeResult {
  orderId: string;
  arkTxid: string;
  sold: bigint;
  received: bigint;
}

/** Places one order and follows it to settlement; rejects on refusal, expiry or error. */
export async function trade(p: TradeParams): Promise<TradeResult> {
  const client = new StrikerClient(p.api);
  const identity = SingleKey.fromPrivateKey(p.secret);
  const body: OrderBody = {
    market: p.market,
    sell: p.sell,
    amount: { exact: p.amount.exact, value: p.amount.value.toString() },
    limit: p.limit,
    minFill: (p.minFill ?? p.amount.value).toString(),
    coins: p.coins.map(c => ({
      txid: c.coin.txid,
      vout: c.coin.vout,
      tapTree: hex(c.tapTree),
      leaf: hex(c.leaf[1].subarray(0, -1)),
    })),
    payout: p.payout,
    change: p.change,
    ttlMs: p.ttlMs ?? 10_000,
    key: hex(schnorr.getPublicKey(p.secret)),
    nonce: hex(randomBytes(16)),
  };
  const own = [ArkAddress.decode(p.payout).pkScript, ArkAddress.decode(p.change).pkScript];

  let orderId = '';
  let checked: { sold: bigint; received: bigint } | undefined;
  let settle!: (r: TradeResult) => void, fail!: (e: Error) => void;
  const done = new Promise<TradeResult>((res, rej) => {
    settle = res;
    fail = rej;
  });
  const pending: ServerMessage[] = [];

  const ws = await client.connect(m => (orderId ? handle(m) : pending.push(m)));
  async function handle(m: ServerMessage) {
    if ('orderId' in m && m.orderId !== orderId) return;
    try {
      if (m.type === 'sign') {
        const arkTx = Transaction.fromPSBT(Buffer.from(m.arkTx, 'base64'));
        let c;
        try {
          c = checkFill(arkTx, body, p.coins, p.checkpointTapscript, own);
        } catch (e) {
          if (!(e instanceof FillRefused)) throw e;
          p.onRefused?.(e.message, m);
          ws.send({ type: 'refuse', roundId: m.roundId, orderId, reason: e.message });
          return fail(e);
        }
        checked = c;
        const signed = await signFill(arkTx, c, identity);
        ws.send({
          type: 'signature',
          roundId: m.roundId,
          orderId,
          arkTx: b64(signed.arkTx.toPSBT()),
          checkpoints: Object.fromEntries(Object.entries(signed.checkpoints).map(([i, t]) => [i, b64(t.toPSBT())])),
        });
      } else if (m.type === 'settled') {
        if (!checked) return fail(new StrikerError('protocol', 'settled before any signed round'));
        settle({ orderId, arkTxid: m.arkTxid, ...checked });
      } else if (m.type === 'expired') {
        fail(new StrikerError('expired', `order ${orderId} expired unfilled`));
      } else if (m.type === 'error') {
        fail(new StrikerError(m.error.code, m.error.message));
      }
    } catch (e) {
      fail(e instanceof Error ? e : new Error(String(e)));
    }
  }

  try {
    orderId = await client.placeOrder(signOrder(body, p.secret));
    ws.send({ type: 'subscribe', topics: [`order:${orderId}`] });
    for (const m of pending.splice(0)) void handle(m);
    return await done;
  } finally {
    ws.close();
  }
}
