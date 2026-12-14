// Striker renews resting offers by itself (DESIGN.md §8; crates/striker/src/renew), black-box:
// the SUT is launched with a renew window of a week, so its makers' offer coins (regtest coins
// expire about a day out) are in their window as soon as they rest. Outcomes on arkd's indexer.
//
// A renewal above the offer's `maxFee` is refused before anything is registered. regtest's fee
// program charges nothing for a coin this close to expiry and the shared stack's program is not
// ours to change, so that refusal is tested offline (`renew::driver` unit tests).
import { ArkAddress, type VirtualCoin } from '@arkade-os/sdk';
import assert from 'node:assert/strict';
import { after, before, test } from 'node:test';
import { BTC, StrikerClient } from '../../sdk/ts/src/index.js';
import { takerB } from '../actors/taker-b.js';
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
  waitFor,
} from '../env.js';
import { launch, type Sut } from '../sut.js';

const UNIT = 100_000_000n;
const PRICE = { num: 1n, den: 100_000n };
const LIMIT = { num: '99000', den: '1' };
const SELL = 50_000n;
const OFFER_UNITS = 1_000n * UNIT;
/** A week: every regtest coin is inside it at once. */
const WINDOW = 7n * 86_400n;

let env: Env;
let usd: Awaited<ReturnType<typeof issueAsset>>;
let feeAddress: string;
const running: Sut[] = [];

before(async () => {
  env = await connect();
  usd = await issueAsset(env);
  feeAddress = (await harnessWallet(env, freshSecret())).address;
});
after(async () => {
  await Promise.all(running.splice(0).map(s => s.stop()));
  await disposeWallets();
});

async function renewingSut() {
  const s = await launch(env, usd, [{ rate: PRICE, offerSats: 100_000n, offerUnits: OFFER_UNITS }], {
    feeSats: 500n,
    feeAddress,
    renew: { windowSecs: WINDOW },
  });
  running.push(s);
  assert.ok(s.api, 'the SUT reports no Striker API');
  const maker = s.makers[0]!;
  assert.equal(maker.renewWindow, String(WINDOW), 'the offer pins the window Striker renews within');
  return { sut: s, api: s.api, maker };
}

/** Every coin ever at the offer's address, spent or not. */
async function history(address: string): Promise<VirtualCoin[]> {
  const { vtxos } = await env.indexer.getVtxos({ scripts: [hex(ArkAddress.decode(address).pkScript)] });
  return vtxos;
}

const outpoint = (c: { txid: string; vout: number }) => `${c.txid}:${c.vout}`;

/** The offer's coin in Striker's book, or undefined while the offer is out of it. */
async function bookCoin(api: string) {
  const book = await new StrikerClient(api).book(BTC, usd.assetId);
  return book.offers[0]?.coin;
}

/** Taker B sells `SELL` sats for the asset; resolves with the trade once it settled. */
async function buy(api: string, ttlMs = 10_000) {
  const b = await takerB(env, SELL + 20_000n);
  const r = await b.trade(api, {
    market: { base: BTC, quote: usd.assetId },
    sell: BTC,
    amount: { exact: 'in', value: SELL },
    limit: LIMIT,
    ttlMs,
  });
  await waitFor(async () => (await holdings(env, b.address, usd.assetId)).asset > 0n || undefined, 'taker payout');
  return r;
}

/** The coin the maker funded the offer with: the oldest at its address (a renewal may already be
 * under way). */
async function funded(address: string) {
  const coins = (await history(address)).filter(c => assetOf(c, usd.assetId) === OFFER_UNITS);
  const first = coins.sort((a, b) => a.createdAt.getTime() - b.createdAt.getTime())[0];
  assert.ok(first, 'the funded offer coin');
  return first;
}

/** Waits until the offer's coin `first` was renewed: spent, and a batch coin with the same assets
 * rests at the address. Returns the renewed coin. */
async function renewal(address: string, first: VirtualCoin) {
  return waitFor(
    async () => {
      const spendable = await coinsAt(env, address);
      if (spendable.some(c => outpoint(c) === outpoint(first))) return undefined;
      return spendable.find(c => !c.isPreconfirmed && assetOf(c, usd.assetId) === OFFER_UNITS);
    },
    'the renewed coin',
    120_000,
  );
}

test('Striker renews a resting offer by itself; the renewed coin stays fillable', { timeout: 300_000 }, async t => {
  const { sut, api, maker } = await renewingSut();
  const first = await funded(maker.offerAddress);

  const renewed = await renewal(maker.offerAddress, first);
  t.diagnostic(`renewed ${outpoint(first)} -> ${outpoint(renewed)}`);
  assert.equal(renewed.script, first.script, 'same script');
  assert.equal(assetOf(renewed, usd.assetId), OFFER_UNITS, 'same assets');
  // regtest's fee program charges nothing this close to expiry: the renewal pays arkd 0.
  assert.equal(BigInt(renewed.value), BigInt(first.value), 'value less a fee of 0');
  assert.ok(
    first.expiresAt && renewed.expiresAt && renewed.expiresAt > first.expiresAt,
    'expiry moved out',
  );
  // Striker's book shows the renewed coin, with the same quote.
  await waitFor(
    async () => (await bookCoin(api))?.txid === renewed.txid || undefined,
    'the book shows the renewed coin',
  );

  // Taker B fills against the renewed coin.
  const r = await buy(api);
  const spent = (await history(maker.offerAddress)).find(c => outpoint(c) === outpoint(renewed));
  assert.equal(spent?.arkTxId, r.arkTxid, 'the fill spends the renewed coin');
  for (const line of sut.logs().filter(l => l.includes('renew'))) t.diagnostic(line);
});

test('An order placed while the offer renews fills after the renewal, on the renewed coin', {
  timeout: 300_000,
}, async t => {
  const { api, maker } = await renewingSut();
  const first = await funded(maker.offerAddress);

  // The renewal takes the offer out of the book until its batch ends (arkd: one every 10 s).
  await waitFor(async () => (await bookCoin(api)) === undefined || undefined, 'the offer leaves the book', 60_000);
  const placed = Date.now();
  // The order outlives the batch; Striker holds it until the offer is back.
  const trade = buy(api, 120_000);
  const renewed = await renewal(maker.offerAddress, first);
  const r = await trade;
  t.diagnostic(`order filled ${Date.now() - placed} ms after it was placed, on ${outpoint(renewed)}`);
  const coins_ = await history(maker.offerAddress);
  assert.notEqual(coins_.find(c => outpoint(c) === outpoint(first))?.arkTxId, r.arkTxid, 'not on the old coin');
  assert.equal(coins_.find(c => outpoint(c) === outpoint(renewed))?.arkTxId, r.arkTxid, 'on the renewed coin');
});
