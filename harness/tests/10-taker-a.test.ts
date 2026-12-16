// Taker A (Ark Labs' own Intents client, over Nostr RFQ) against the system under test.
// Run: npm run regtest -- start; (cd harness/actors/taker-a && npm ci); npm run harness
import assert from 'node:assert/strict';
import { after, before, test } from 'node:test';
import { type TakerA, takerA } from '../actors/taker-a.js';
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

const UNIT = 100_000_000n; // asset base units per whole USD (8 decimals)
/** 100 000 USD/BTC: 1 000 sats per USD, i.e. 1/100 000 sats per base unit. */
const PRICE = { num: 1n, den: 100_000n };
const FEE = 500n;
const maker = (over: Partial<MakerSpec> = {}): MakerSpec => ({
  rate: PRICE,
  offerSats: 100_000n,
  offerUnits: 1_000n * UNIT,
  ...over,
});
/** Sats a maker must get for `units` at its own rate, rounded up. */
const owed = (units: bigint, rate = PRICE) => (units * rate.num + rate.den - 1n) / rate.den;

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
  const s = await launch(env, usd, makers, { feeSats: FEE, feeAddress });
  running.push(s);
  return s;
}

/** Waits for a Taker A trade to finish and checks what the client got, from arkd's indexer. */
async function settled(t: TakerA, want: bigint) {
  const quote = await t.next('quote');
  assert.equal(quote.quote.contract_version, 'asset-swap-directed-nonce-v2');
  assert.equal(quote.quote.to_amount, want.toString());
  const done = await t.next('settled', undefined, 180_000);
  assert.equal(done.status.state, 'settled', `rfq ended ${JSON.stringify(done.status)}`);
  const fillTxid: string = done.status.profile?.fill_txid;
  assert.ok(fillTxid, 'settled status names the fill transaction');
  const payout = await waitFor(async () => {
    const h = await holdings(env, t.address, usd.assetId);
    return h.asset >= want ? h : undefined;
  }, 'client payout');
  assert.equal(payout.asset, want, 'the client receives exactly the asset it asked for');
  assert.ok(payout.coins.some(c => c.txid === fillTxid), 'the payout comes from the reported fill');
  return { fillTxid, fromAmount: BigInt(quote.quote.from_amount) };
}

test('Taker A alone: quote over Nostr, deposit, settled by arkd', { timeout: 300_000 }, async () => {
  const s = await sut([maker()]);
  const offer = s.makers[0]!.offerAddress;
  // `ready` can come before the indexer lists the resting offer.
  const before = await waitFor(async () => {
    const h = await holdings(env, offer, usd.assetId);
    return h.asset > 0n ? h : undefined;
  }, 'the resting offer');
  const want = 50n * UNIT;

  const t = await takerA(env, {
    solverPubkey: s.solverPubkey,
    wantAsset: usd.assetId,
    amount: want,
    maxFromAmount: owed(want) + 2_000n,
  });
  try {
    const { fromAmount } = await settled(t, want);
    assert.ok(fromAmount <= owed(want) + 2_000n, 'the client paid no more than it accepted');

    // The maker sold exactly `want` and got at least its own price for it.
    const after = await waitFor(async () => {
      const h = await holdings(env, offer, usd.assetId);
      return h.asset < before.asset ? h : undefined;
    }, 'maker change');
    assert.equal(before.asset - after.asset, want, 'maker sold exactly what the client bought');
    assert.ok(
      after.sats - before.sats >= owed(want),
      `maker got ${after.sats - before.sats} sats, its price is ${owed(want)}`,
    );
  } finally {
    await t.stop();
  }
});

test('two Taker A at once against one maker settle in one transaction', {
  timeout: 300_000,
}, async () => {
  const s = await sut([maker()]);
  const want = 20n * UNIT;
  const order = {
    solverPubkey: s.solverPubkey,
    wantAsset: usd.assetId,
    amount: want,
    maxFromAmount: owed(want) + 2_000n,
  };
  // Funding times differ between the two clients; release both RFQs together so the deposits
  // land in one round window.
  const [a, b] = await Promise.all([
    takerA(env, order, 'taker A1', { gate: true }),
    takerA(env, order, 'taker A2', { gate: true }),
  ]);
  a.go();
  b.go();
  try {
    const [fa, fb] = await Promise.all([settled(a, want), settled(b, want)]);
    assert.equal(fa.fillTxid, fb.fillTxid, 'both deposits filled in one transaction');
  } finally {
    await Promise.all([a.stop(), b.stop()]);
  }
});

test(
  'two makers: Taker A is quoted the better price',
  { timeout: 300_000 },
  async () => {
    const cheap = { num: 95n, den: 10_000_000n }; // 95 000 USD/BTC: fewer sats per unit
    const s = await sut([maker(), maker({ rate: cheap })]);
    const want = 10n * UNIT;
    const t = await takerA(env, {
      solverPubkey: s.solverPubkey,
      wantAsset: usd.assetId,
      amount: want,
      maxFromAmount: owed(want) + 2_000n,
    });
    try {
      const { fromAmount } = await settled(t, want);
      assert.ok(
        fromAmount < owed(want) + FEE,
        `quoted ${fromAmount} sats; the cheaper maker asks ${owed(want, cheap)}`,
      );
    } finally {
      await t.stop();
    }
  },
);

test('Taker A buys its carrier: the quote echoes it and the payout holds the dust', {
  timeout: 300_000,
}, async () => {
  const s = await sut([maker()]);
  const want = 10n * UNIT;
  const t = await takerA(env, {
    solverPubkey: s.solverPubkey,
    wantAsset: usd.assetId,
    amount: want,
    maxFromAmount: owed(want) + 2_000n,
    carrier: 'purchase',
  });
  try {
    // The client's own echo checks passed (client.mjs `withCarrier`).
    const { echo } = await t.next('carrier');
    assert.equal(echo.mode, 'purchase');
    assert.equal(BigInt(echo.physicalSats), env.dust);
    const { fillTxid, fromAmount } = await settled(t, want);
    assert.ok(fromAmount >= owed(want) + env.dust, 'the carrier is priced into the deposit');
    const payout = (await holdings(env, t.address, usd.assetId)).coins.find(c => c.txid === fillTxid);
    assert.equal(BigInt(payout!.value), env.dust, 'the asset output carries exactly the dust');
  } finally {
    await t.stop();
  }
});

test('Taker A asking for a Taxi carrier is refused', { timeout: 120_000 }, async () => {
  const s = await sut([maker()]);
  const t = await takerA(env, {
    solverPubkey: s.solverPubkey,
    wantAsset: usd.assetId,
    amount: UNIT,
    maxFromAmount: owed(UNIT) + 2_000n,
    carrier: { quoteId: 'taxi-quote-1', taxiUrl: 'https://taxi.invalid', taxiKey: '11'.repeat(32) },
  });
  try {
    const e = await t.next('error');
    assert.equal(e.name, 'SwapRefusal', e.message);
    assert.equal(e.reason, 'unsupported_payload');
  } finally {
    await t.stop();
  }
});
