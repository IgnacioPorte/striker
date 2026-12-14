// Striker's public event log over its WebSocket (docs/api.md §6.1), black-box: subscribers on the
// topics `trades` and `offer:<offerId>` see each fill go matched → submitted → settled, a round
// whose taker does not sign go matched → failed, and a renewal as a `renewal` event; one that
// reconnects with `since` (also after a restart) receives what it missed exactly once. Amounts
// and coins are checked against the book and arkd's indexer.
import { ArkAddress } from '@arkade-os/sdk';
import { sha256 } from '@noble/hashes/sha2.js';
import assert from 'node:assert/strict';
import { after, before, test } from 'node:test';
import {
  type BookOffer,
  BTC,
  type Event,
  type OrderBody,
  type RenewalEvent,
  type ServerMessage,
  signOrder,
  StrikerClient,
  type TradeEvent,
} from '../../sdk/ts/src/index.js';
import { type TakerB, takerB } from '../actors/taker-b.js';
import {
  assetOf,
  coinsAt,
  connect,
  disposeWallets,
  type Env,
  freshSecret,
  harnessWallet,
  hex,
  holdings,
  issueAsset,
  sleep,
  unhex,
  waitFor,
} from '../env.js';
import { launch, type MakerSpec, type Sut } from '../sut.js';

const UNIT = 100_000_000n;
const PRICE = { num: 1n, den: 100_000n };
const LIMIT = { num: '99000', den: '1' };
const SELL = 50_000n;
const FEE = 500n;
const maker: MakerSpec = { rate: PRICE, offerSats: 100_000n, offerUnits: 1_000n * UNIT };

let env: Env;
let usd: Awaited<ReturnType<typeof issueAsset>>;
let feeAddress: string;
const running: Sut[] = [];
const sockets: { close(): void }[] = [];

before(async () => {
  env = await connect();
  usd = await issueAsset(env);
  feeAddress = (await harnessWallet(env, freshSecret())).address;
});
after(async () => {
  sockets.splice(0).forEach(s => s.close());
  await Promise.all(running.splice(0).map(s => s.stop()));
  await disposeWallets();
});

async function sut(opts: { renew?: { windowSecs: bigint }; strikerSecretHex?: string } = {}) {
  const s = await launch(env, usd, [maker], { feeSats: FEE, feeAddress, ...opts });
  running.push(s);
  assert.ok(s.api, 'the SUT serves the Striker API');
  return { ...s, api: s.api, offerId: offerId(s.makers[0]!.offerAddress) };
}

/** The offer's id: its script, hex. */
const offerId = (address: string) => hex(ArkAddress.decode(address).pkScript);

type Subscriber = Awaited<ReturnType<typeof subscribe>>;

/** A WebSocket subscribed to `topics` (replaying from `since`), collecting the events it gets. */
async function subscribe(api: string, topics: string[], since?: number) {
  const events: Event[] = [];
  const errors: ServerMessage[] = [];
  const ws = await new StrikerClient(api).connect(m => {
    if (m.type === 'trade' || m.type === 'renewal') events.push(m);
    else if (m.type === 'error') errors.push(m);
  });
  ws.send({ type: 'subscribe', topics, ...(since === undefined ? {} : { since }) });
  const s = {
    events,
    errors,
    close: () => ws.close(),
    trades: () => events.filter((e): e is TradeEvent => e.type === 'trade'),
    renewals: () => events.filter((e): e is RenewalEvent => e.type === 'renewal'),
    /** Waits until `n` trade events of `state` arrived. */
    until: (state: TradeEvent['state'], n = 1, ms = 60_000) =>
      waitFor(
        async () => (s.trades().filter(t => t.state === state).length >= n) || undefined,
        `${n} ${state} trade event(s)`,
        ms,
      ),
  };
  sockets.push(s);
  // The subscription is in place once the server answered something; give it a moment.
  await sleep(300);
  return s;
}

async function book(api: string): Promise<BookOffer[]> {
  return (await new StrikerClient(api).book(BTC, usd.assetId)).offers;
}

/** Taker B sells `SELL` sats for the asset through the SDK; resolves once it settled. */
async function buy(api: string) {
  const b = await takerB(env, SELL + 20_000n);
  const r = await b.trade(api, {
    market: { base: BTC, quote: usd.assetId },
    sell: BTC,
    amount: { exact: 'in', value: SELL },
    limit: LIMIT,
    ttlMs: 30_000,
  });
  await waitFor(async () => (await holdings(env, b.address, usd.assetId)).asset > 0n || undefined, 'taker payout');
  return r;
}

async function orderBody(b: TakerB): Promise<OrderBody> {
  const coins = await b.coins();
  return {
    market: { base: BTC, quote: usd.assetId },
    sell: BTC,
    amount: { exact: 'in', value: SELL.toString() },
    limit: LIMIT,
    minFill: SELL.toString(),
    coins: coins.map(c => ({
      txid: c.coin.txid,
      vout: c.coin.vout,
      tapTree: hex(c.tapTree),
      leaf: hex(c.leaf[1].subarray(0, -1)),
    })),
    payout: b.address,
    change: b.address,
    ttlMs: 30_000,
    key: hex(await b.identity.xOnlyPublicKey()),
    nonce: hex(freshSecret().slice(0, 16)),
  };
}

/** Cursors strictly increase and none repeats. */
function assertCursors(events: Event[]) {
  for (let i = 1; i < events.length; i++) {
    assert.ok(events[i]!.cursor > events[i - 1]!.cursor, `cursor ${events[i]!.cursor} after ${events[i - 1]!.cursor}`);
  }
}

test('a fill is reported matched, submitted, settled under one tradeId, with its quote and what remains', {
  timeout: 300_000,
}, async () => {
  const s = await sut();
  const [offer] = await book(s.api);
  assert.ok(offer, 'the maker rests its offer');
  const quote = offer.quotes[0]!;
  // Both topics, one socket: each event arrives once.
  const all = await subscribe(s.api, ['trades', `offer:${s.offerId}`]);
  const mine = await subscribe(s.api, [`offer:${s.offerId}`]);

  const r = await buy(s.api);
  await all.until('settled');
  await mine.until('settled');
  await sleep(1_000);

  const trades = all.trades();
  assert.equal(trades.length, 3, JSON.stringify(trades));
  assert.deepEqual(trades.map(t => t.state), ['matched', 'submitted', 'settled']);
  assert.deepEqual(mine.trades(), trades, 'the offer topic carries the same events');
  assertCursors(trades);
  const tradeId = trades[0]!.tradeId;
  const sold = (SELL - FEE) * PRICE.den / PRICE.num;
  for (const t of trades) {
    assert.equal(t.tradeId, tradeId, 'one tradeId');
    assert.equal(t.offerId, s.offerId);
    assert.equal(t.side, 'buyBtc');
    assert.equal(t.assetId, usd.assetId);
    assert.equal(t.sats, String(SELL - FEE), 'the sats the offer receives');
    assert.equal(t.units, String(sold), 'the units it sells');
    assert.deepEqual(t.quote, {
      quoteId: hex(sha256(unhex(quote.message))),
      rate: quote.rate,
      expiry: quote.expiry,
    });
    assert.deepEqual(t.remaining, {
      sats: String(maker.offerSats + SELL - FEE),
      units: String(maker.offerUnits - sold),
    });
    assert.ok(t.time > 0);
  }
  const [matched, submitted, settled] = trades as [TradeEvent, TradeEvent, TradeEvent];
  assert.equal(matched.txid, undefined, 'no txid while matched');
  for (const t of [submitted, settled]) {
    assert.equal(t.txid, r.arkTxid, 'the fill transaction');
    assert.deepEqual(t.oldCoin, { txid: offer.coin.txid, vout: offer.coin.vout });
    assert.equal(t.newCoin?.txid, r.arkTxid);
  }
  // The new coin is the offer's coin on the indexer, holding what the event says remains.
  const coin = (await coinsAt(env, s.makers[0]!.offerAddress)).find(c =>
    c.txid === settled.newCoin!.txid && c.vout === settled.newCoin!.vout
  );
  assert.ok(coin, 'the new coin rests at the offer address');
  assert.equal(String(coin.value), settled.remaining.sats);
  assert.equal(String(assetOf(coin, usd.assetId)), settled.remaining.units);
});

test('a round whose taker does not sign is reported matched, failed', { timeout: 300_000 }, async () => {
  const s = await sut();
  const sub = await subscribe(s.api, ['trades']);
  const silent = await takerB(env, SELL + 20_000n);
  // Placed and never signed: Striker drops it at the signing deadline (5 s).
  await silent.client(s.api).placeOrder(signOrder(await orderBody(silent), silent.secret));

  await sub.until('failed');
  await sleep(1_000);
  const trades = sub.trades();
  assert.deepEqual(trades.map(t => t.state), ['matched', 'failed'], JSON.stringify(trades));
  assert.equal(trades[0]!.tradeId, trades[1]!.tradeId);
  assert.equal(trades[1]!.reason, 'taker_did_not_sign');
  assert.equal(trades[1]!.txid, undefined, 'never submitted');
  // The offer did not move.
  const [offer] = await book(s.api);
  assert.ok(offer);
  assert.equal(offer.coin.units, String(maker.offerUnits));
});

test('a renewal is reported as a renewal event with its fee, and no trade', { timeout: 300_000 }, async () => {
  // A week's renew window: the offer coin is in it at once (see 35-striker-renews).
  const s = await sut({ renew: { windowSecs: 7n * 86_400n } });
  const funded = (await coinsAt(env, s.makers[0]!.offerAddress)).find(c =>
    assetOf(c, usd.assetId) === maker.offerUnits
  );
  // From the start of the log: the renewal may have begun before the socket opened.
  const sub = await subscribe(s.api, ['trades', `offer:${s.offerId}`], 0);
  const renewal = await waitFor(async () => sub.renewals()[0], 'a renewal event', 150_000);
  await sleep(2_000);

  assert.equal(renewal.offerId, s.offerId);
  // regtest's fee program charges nothing this close to expiry.
  assert.equal(renewal.fee, '0');
  assert.match(renewal.txid, /^[0-9a-f]{64}$/, 'the commitment txid');
  if (funded) assert.deepEqual(renewal.oldCoin, { txid: funded.txid, vout: funded.vout });
  const renewed = (await coinsAt(env, s.makers[0]!.offerAddress)).find(c =>
    c.txid === renewal.newCoin.txid && c.vout === renewal.newCoin.vout
  );
  assert.ok(renewed, 'the new coin rests at the offer address');
  assert.equal(assetOf(renewed, usd.assetId), maker.offerUnits, 'same assets');
  assert.deepEqual(sub.trades(), [], 'a renewal is not a trade');
});

test('a subscriber that reconnects with `since` receives the events it missed exactly once, also after a restart', {
  timeout: 400_000,
}, async () => {
  const strikerSecretHex = hex(freshSecret());
  const s = await sut({ strikerSecretHex });
  const first = await subscribe(s.api, ['trades']);
  await buy(s.api);
  await first.until('settled');
  first.close();
  const seen = first.trades();
  assert.equal(seen.length, 3);
  const since = seen[seen.length - 1]!.cursor;

  // Missed while disconnected.
  await buy(s.api);
  const again = await subscribe(s.api, ['trades', `offer:${s.offerId}`], since);
  await again.until('settled');
  await sleep(1_500);
  const missed = again.trades();
  assert.deepEqual(missed.map(t => t.state), ['matched', 'submitted', 'settled'], JSON.stringify(missed));
  assert.ok(missed.every(t => t.cursor > since), 'nothing it saw before');
  assert.equal(new Set(missed.map(t => t.tradeId)).size, 1);
  assertCursors(missed);
  again.close();

  // Striker restarts on the same database: the log, and its cursors, are still there.
  await s.stop({ keepDatabase: true });
  running.splice(running.indexOf(s), 1);
  const second = await launch(env, usd, [], {
    feeSats: FEE,
    feeAddress,
    strikerSecretHex,
    databaseUrl: s.config.databaseUrl,
    label: 'SUT-2',
  });
  running.push(second);
  assert.ok(second.api);
  const replay = await subscribe(second.api, ['trades'], 0);
  await waitFor(async () => replay.trades().length >= 6 || undefined, 'the whole log replayed');
  await sleep(1_000);
  assert.deepEqual(replay.trades(), [...seen, ...missed], 'the same events, cursors and all, once each');
  const tail = await subscribe(second.api, ['trades'], since);
  await waitFor(async () => tail.trades().length >= 3 || undefined, 'the tail replayed');
  await sleep(1_000);
  assert.deepEqual(tail.trades(), missed);
});
