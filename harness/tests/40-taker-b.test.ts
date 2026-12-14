// Taker B (our TypeScript taker SDK over the Striker API, docs/api.md) against the system under
// test, alone and together with Taker A. Outcomes are checked on arkd's indexer. Runs against the
// Rust Striker (crates/striker) unless STRIKER_SUT says otherwise; the spike serves no API.
// The SDK's refusals of a malicious Striker: offline in sdk/ts/test/check.test.ts, end to end in
// 60-malicious-striker.test.ts.
import assert from 'node:assert/strict';
import { after, before, test } from 'node:test';
import { BTC } from '../../sdk/ts/src/index.js';
import { takerA } from '../actors/taker-a.js';
import { takerB } from '../actors/taker-b.js';
import {
  connect,
  disposeWallets,
  type Env,
  freshSecret,
  harnessWallet,
  holdings,
  issueAsset,
  waitFor,
} from '../env.js';
import { launch, type MakerSpec, type Sut } from '../sut.js';

const UNIT = 100_000_000n;
/** Maker price, 100 000 USD/BTC: sats per asset base unit. */
const PRICE = { num: 1n, den: 100_000n };
/** Taker B's limit: at least 99 000 base units per sat, fee and dust included (~1 % slippage). */
const LIMIT = { num: '99000', den: '1' };
const SELL = 50_000n;
const maker = (over: Partial<MakerSpec> = {}): MakerSpec => ({
  rate: PRICE,
  offerSats: 100_000n,
  offerUnits: 1_000n * UNIT,
  ...over,
});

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

async function sut(makers: MakerSpec[]) {
  const s = await launch(env, usd, makers, { feeSats: 500n, feeAddress });
  running.push(s);
  assert.ok(s.api, 'the SUT reports no Striker API (`ready.api`)');
  return { ...s, api: s.api };
}

/** Taker B sells `SELL` sats for the asset and checks the result on the indexer. */
async function buyUsd(api: string, label = 'taker B', funded?: Awaited<ReturnType<typeof takerB>>) {
  const b = funded ?? await takerB(env, SELL + 20_000n);
  const r = await b.trade(api, {
    market: { base: BTC, quote: usd.assetId },
    sell: BTC,
    amount: { exact: 'in', value: SELL },
    limit: LIMIT,
  });
  const h = await waitFor(async () => {
    const x = await holdings(env, b.address, usd.assetId);
    return x.asset > 0n ? x : undefined;
  }, `${label} payout`);
  assert.equal(h.asset, r.received, 'the SDK reports what landed on the indexer');
  assert.ok(r.received * BigInt(LIMIT.den) >= r.sold * BigInt(LIMIT.num), 'filled within the limit');
  assert.ok(h.coins.some(c => c.txid === r.arkTxid), 'the payout comes from the reported transaction');
  return r;
}

test(
  'Taker B alone: order over the API, the SDK checks and signs, arkd settles',
  { timeout: 300_000 },
  async () => {
    const s = await sut([maker()]);
    const offer = s.makers[0]!.offerAddress;
    // `ready` can come before the indexer lists the resting offer.
    const before = await waitFor(async () => {
      const h = await holdings(env, offer, usd.assetId);
      return h.asset > 0n ? h : undefined;
    }, 'the resting offer');
    const r = await buyUsd(s.api);
    const after = await waitFor(async () => {
      const h = await holdings(env, offer, usd.assetId);
      return h.asset < before.asset ? h : undefined;
    }, 'maker change');
    assert.equal(before.asset - after.asset, r.received, 'maker sold exactly what the taker bought');
    const owed = (r.received * PRICE.num + PRICE.den - 1n) / PRICE.den;
    assert.ok(after.sats - before.sats >= owed, `maker got ${after.sats - before.sats} sats, its price is ${owed}`);
  },
);

test('Taker A and Taker B at once against one maker settle in one transaction', {
  timeout: 300_000,
}, async () => {
  const s = await sut([maker()]);
  const want = 20n * UNIT;
  const a = await takerA(
    env,
    {
      solverPubkey: s.solverPubkey,
      wantAsset: usd.assetId,
      amount: want,
      maxFromAmount: (want * PRICE.num) / PRICE.den + 2_000n,
    },
    'taker A',
    { gate: true },
  );
  try {
    // Both funded first; Taker B orders as soon as Taker A's deposit is out, so the deposit and
    // the order meet in one round window whatever the funding times.
    const b = await takerB(env, SELL + 20_000n);
    a.go();
    await a.next('funded', undefined, 60_000);
    const [rb, done] = await Promise.all([buyUsd(s.api, 'taker B', b), a.next('settled', undefined, 180_000)]);
    assert.equal(done.status.state, 'settled');
    assert.equal(done.status.profile?.fill_txid, rb.arkTxid, 'both takers settled in one transaction');
  } finally {
    await a.stop();
  }
});

test('two makers: Taker B fills at the better price', { timeout: 300_000 }, async () => {
  const cheap = { num: 95n, den: 10_000_000n }; // 95 000 USD/BTC: more units per sat for the taker
  const s = await sut([maker(), maker({ rate: cheap })]);
  const [dear, best] = s.makers.map(m => m.offerAddress) as [string, string];
  const before = await holdings(env, dear, usd.assetId);
  const r = await buyUsd(s.api);
  assert.ok(r.received * cheap.num > (r.sold - 2_000n) * cheap.den, `received ${r.received} for ${r.sold}`);
  const bestAfter = await holdings(env, best, usd.assetId);
  assert.ok(bestAfter.asset < 1_000n * UNIT, 'the cheaper maker sold');
  assert.equal((await holdings(env, dear, usd.assetId)).asset, before.asset, 'the dearer maker did not');
});

test(
  'a taker that never signs is dropped; the round settles without it',
  { timeout: 300_000 },
  async () => {
    const s = await sut([maker()]);
    // A silent taker: places a valid order, then ignores the signing request.
    const silent = await takerB(env, SELL + 20_000n);
    const client = silent.client(s.api);
    const { signOrder } = await import('../../sdk/ts/src/index.js');
    const coins = await silent.coins();
    await client.placeOrder(signOrder({
      market: { base: BTC, quote: usd.assetId },
      sell: BTC,
      amount: { exact: 'in', value: SELL.toString() },
      limit: LIMIT,
      minFill: SELL.toString(),
      coins: coins.map(c => ({
        txid: c.coin.txid,
        vout: c.coin.vout,
        tapTree: Buffer.from(c.tapTree).toString('hex'),
        leaf: Buffer.from(c.leaf[1].subarray(0, -1)).toString('hex'),
      })),
      payout: silent.address,
      change: silent.address,
      ttlMs: 30_000,
      key: Buffer.from(await silent.identity.xOnlyPublicKey()).toString('hex'),
      nonce: Buffer.from(freshSecret().slice(0, 16)).toString('hex'),
    }, silent.secret));
    const r = await buyUsd(s.api);
    assert.match(r.arkTxid, /^[0-9a-f]{64}$/);
    assert.equal((await holdings(env, silent.address, usd.assetId)).asset, 0n, 'the silent taker got nothing');
  },
);
