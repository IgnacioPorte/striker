// Failure paths: what Striker does when a client, a taker or a maker does not play along. Taker A
// here is a bare RFQ client (actors/rfq.ts) so it can fund deposits late, short or with assets;
// Taker B is our SDK, or hand-driven where it misbehaves. Outcomes are checked on arkd's indexer.
import { ArkAddress, Transaction } from '@arkade-os/sdk';
import assert from 'node:assert/strict';
import { after, before, test } from 'node:test';
import { BUY_BTC, offerContract, signQuote } from '../../contracts/offer.js';
import { BTC, checkFill, type OrderBody, type ServerMessage, signFill, signOrder } from '../../sdk/ts/src/index.js';
import { type RfqClient, rfqClient, type RfqQuote, type RfqStatus } from '../actors/rfq.js';
import { type TakerB, takerB } from '../actors/taker-b.js';
import {
  assetOf,
  coinsAt,
  connect,
  disposeWallets,
  type Env,
  faucet,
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
import { buildTx, pkScriptOf, submit, type TxInput, walletInputs } from '../tx.js';

const UNIT = 100_000_000n;
/** 100 000 USD/BTC: 1/100 000 sats per base unit. */
const PRICE = { num: 1n, den: 100_000n };
/** 95 000 USD/BTC: fewer sats per unit, the better price for a taker. */
const CHEAP = { num: 95n, den: 10_000_000n };
const LIMIT = { num: '90000', den: '1' };
const SELL = 50_000n;
const owed = (units: bigint, rate = PRICE) => (units * rate.num + rate.den - 1n) / rate.den;
const maker = (over: Partial<MakerSpec> = {}): MakerSpec => ({
  rate: PRICE,
  offerSats: 100_000n,
  offerUnits: 1_000n * UNIT,
  ...over,
});
const nowSecs = () => Date.now() / 1000;
const untilSecs = (t: number) => sleep(Math.max(0, t * 1000 - Date.now()));

let env: Env;
let usd: Awaited<ReturnType<typeof issueAsset>>;
let feeAddress: string;
const running: Sut[] = [];
const clients: RfqClient[] = [];

before(async () => {
  env = await connect();
  usd = await issueAsset(env);
  feeAddress = (await harnessWallet(env, freshSecret())).address;
});
after(async () => {
  clients.splice(0).forEach(c => c.close());
  await Promise.all(running.splice(0).map(s => s.stop()));
  await disposeWallets();
});

async function sut(makers: MakerSpec[]) {
  const s = await launch(env, usd, makers, { feeSats: 500n, feeAddress });
  running.push(s);
  assert.ok(s.api, 'the SUT reports no Striker API (`ready.api`)');
  return { ...s, api: s.api };
}

/** A funded plain wallet that pays deposits. */
async function wallet(sats = 0n) {
  const w = await harnessWallet(env, freshSecret());
  if (sats > 0n) {
    faucet(w.address, sats);
    await waitFor(async () => (await holdings(env, w.address, '')).sats >= sats || undefined, 'wallet funding');
  }
  return w;
}

/** A bare RFQ client whose payout goes to a fresh wallet of its own. */
async function rfq(s: Sut) {
  const c = rfqClient(env, s.solverPubkey);
  clients.push(c);
  const w = await wallet();
  const keys = {
    receiver: hex(ArkAddress.decode(w.address).pkScript.subarray(2)),
    user: hex(await w.identity.xOnlyPublicKey()),
  };
  return {
    ...c,
    address: w.address,
    request: (units: bigint) => c.request(usd.assetId, units, keys),
    async quote(units: bigint) {
      const r = await c.request(usd.assetId, units, keys);
      assert.equal(r.type, 'rfq_quote', `quoted, not ${JSON.stringify(r)}`);
      return r as RfqQuote;
    },
    /** Polls the status until it is terminal (`settled` or `failed`). */
    async final(rfqId: string, ms = 60_000) {
      return waitFor(
        async () => {
          const st = await c.status(rfqId);
          assert.equal(st.type, 'rfq_status', `status, not ${JSON.stringify(st)}`);
          const s = st as RfqStatus;
          return s.state === 'settled' || s.state === 'failed' ? s : undefined;
        },
        `rfq ${rfqId.slice(0, 8)} to end`,
        ms,
      );
    },
  };
}

/** The deposit's coin is still where the client put it, unspent: nothing was filled. */
async function untouched(q: RfqQuote, sats: bigint) {
  const coins = await coinsAt(env, q.profile.offer_address);
  assert.equal(coins.length, 1, 'the deposit coin is unspent');
  assert.equal(BigInt(coins[0]!.value), sats);
}

/** Taker B sells `SELL` sats for the asset through the SDK; checks the payout on the indexer. */
async function buyUsd(api: string, b?: TakerB) {
  b ??= await takerB(env, SELL + 20_000n);
  const r = await b.trade(api, {
    market: { base: BTC, quote: usd.assetId },
    sell: BTC,
    amount: { exact: 'in', value: SELL },
    limit: LIMIT,
  });
  const h = await waitFor(async () => {
    const x = await holdings(env, b.address, usd.assetId);
    return x.asset > 0n ? x : undefined;
  }, 'taker B payout');
  assert.equal(h.asset, r.received, 'the SDK reports what landed on the indexer');
  assert.ok(h.coins.some(c => c.txid === r.arkTxid), 'the payout comes from the reported transaction');
  return r;
}

/** An order body for all of `b`'s coins, as the SDK's `trade()` builds it. */
async function orderBody(b: TakerB, ttlMs = 30_000): Promise<OrderBody> {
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
    ttlMs,
    key: hex(await b.identity.xOnlyPublicKey()),
    nonce: hex(freshSecret().slice(0, 16)),
  };
}

test(
  'an RFQ beyond the available liquidity is refused; a live quote reserves its units',
  { timeout: 300_000 },
  async () => {
    const s = await sut([maker({ offerUnits: 100n * UNIT })]);
    const c = await rfq(s);
    const more = await c.request(101n * UNIT);
    assert.equal(more.type, 'rfq_refusal');
    assert.equal(more.type === 'rfq_refusal' && more.reason, 'amount_out_of_range');

    const q = await c.quote(60n * UNIT);
    const again = await c.request(60n * UNIT);
    assert.equal(again.type === 'rfq_refusal' && again.reason, 'amount_out_of_range', '40 USD left, not 60');
    await c.quote(40n * UNIT);

    // Control: the bare client's deposit, funded as quoted, is filled.
    const payer = await wallet(200_000n);
    await payer.wallet.send({ address: q.profile.offer_address, amount: Number(q.from_amount) });
    const done = await c.final(q.rfq_id, 120_000);
    assert.equal(done.state, 'settled', JSON.stringify(done));
    const got = await waitFor(async () => {
      const h = await holdings(env, c.address, usd.assetId);
      return h.asset > 0n ? h : undefined;
    }, 'client payout');
    assert.equal(got.asset, 60n * UNIT);
  },
);

test(
  'a deposit funded after valid_until is never filled, and its reservation is released',
  { timeout: 300_000 },
  async () => {
    const s = await sut([maker({ offerUnits: 100n * UNIT })]);
    const c = await rfq(s);
    const payer = await wallet(200_000n);
    const q = await c.quote(60n * UNIT);
    await untilSecs(q.valid_until + 2);
    await payer.wallet.send({ address: q.profile.offer_address, amount: Number(q.from_amount) });
    const done = await c.final(q.rfq_id);
    assert.equal(done.state, 'failed');
    assert.match(done.profile.failure_reason ?? '', /funded after valid_until/);
    await sleep(5_000); // a round or two
    await untouched(q, BigInt(q.from_amount));
    // The units it reserved are free again.
    await c.quote(60n * UNIT);
  },
);

test(
  'a deposit below the quote, or carrying assets, is never filled; Striker keeps serving',
  { timeout: 300_000 },
  async () => {
    const s = await sut([maker()]);
    const c = await rfq(s);
    const payer = await wallet(200_000n);

    const short = await c.quote(20n * UNIT);
    const shortSats = BigInt(short.from_amount) - 1n;
    await payer.wallet.send({ address: short.profile.offer_address, amount: Number(shortSats) });
    const s1 = await c.final(short.rfq_id);
    assert.equal(s1.state, 'failed');
    assert.match(s1.profile.failure_reason ?? '', /below the quoted/);

    const laden = await c.quote(20n * UNIT);
    await usd.send(laden.profile.offer_address, 1n, Number(laden.from_amount));
    const s2 = await c.final(laden.rfq_id);
    assert.equal(s2.state, 'failed');
    assert.match(s2.profile.failure_reason ?? '', /carries assets/);

    await sleep(5_000);
    await untouched(short, shortSats);
    await untouched(laden, BigInt(laden.from_amount));

    const ok = await c.quote(20n * UNIT);
    await payer.wallet.send({ address: ok.profile.offer_address, amount: Number(ok.from_amount) });
    assert.equal((await c.final(ok.rfq_id, 120_000)).state, 'settled');
  },
);

test(
  'an overpaid deposit is filled, and the excess goes back to the client with its payout',
  { timeout: 300_000 },
  async () => {
    const s = await sut([maker()]);
    const c = await rfq(s);
    const payer = await wallet(200_000n);
    const q = await c.quote(20n * UNIT);
    const excess = 7_000n;
    await payer.wallet.send({ address: q.profile.offer_address, amount: Number(BigInt(q.from_amount) + excess) });
    const done = await c.final(q.rfq_id, 120_000);
    assert.equal(done.state, 'settled', JSON.stringify(done));
    const got = await waitFor(async () => {
      const h = await holdings(env, c.address, usd.assetId);
      return h.asset > 0n ? h : undefined;
    }, 'client payout');
    assert.equal(got.asset, 20n * UNIT);
    assert.equal(got.sats, BigInt(q.carrier_sats) + excess, 'carrier plus the excess, not kept as fee');
  },
);

test(
  "a maker's quote that lapses before the fill: the funded deposit fails cleanly, unfilled",
  { timeout: 300_000 },
  async () => {
    // The maker's signed quote stands 150 s. Striker quotes an RFQ only while that quote outlives
    // the RFQ's valid_until by its settlement margin (60 s), and fills a deposit only while it
    // outlives the round by that margin. A taker that never signs holds the round for the signing
    // timeout, so a deposit funded in time meets a maker quote that no longer outlives the round.
    const s = await sut([maker({ quoteTtlSecs: 150n })]);
    const book = await (await fetch(`${s.api}/v1/book?base=btc&quote=${usd.assetId}`)).json();
    const expiry = Number(book.offers[0].quotes[0].expiry);
    const c = await rfq(s);
    const payer = await wallet(200_000n);
    const silent = await takerB(env, SELL + 20_000n);
    const body = await orderBody(silent);

    await untilSecs(expiry - 93); // valid_until = expiry - 63: quotable, the margin holds
    const q = await c.quote(20n * UNIT);
    assert.ok(q.valid_until <= expiry - 61, `quoted with valid_until ${q.valid_until}, maker expiry ${expiry}`);
    // The silent order opens a round at least 2 s later and holds it 5 s: the deposit, funded
    // meanwhile, is planned again only at expiry - 59.8 or later, past the margin.
    await untilSecs(expiry - 67 + 0.2);
    await silent.client(s.api).placeOrder(signOrder(body, silent.secret));
    await payer.wallet.send({ address: q.profile.offer_address, amount: Number(q.from_amount) });
    assert.ok(nowSecs() < q.valid_until, 'the deposit was funded before valid_until');

    const done = await c.final(q.rfq_id);
    assert.equal(done.state, 'failed', JSON.stringify(done));
    assert.match(done.profile.failure_reason ?? '', /maker quote expired/);
    await sleep(3_000);
    await untouched(q, BigInt(q.from_amount));
  },
);

test(
  'a taker that double-spends its coin after signing is dropped; the round settles without it',
  { timeout: 300_000 },
  async () => {
    const s = await sut([maker()]);
    const [honest, cheat, sink] = await Promise.all([
      takerB(env, SELL + 20_000n),
      takerB(env, SELL + 20_000n),
      wallet(),
    ]);
    const honestCoins = (await honest.coins()).map(c => `${c.coin.txid}:${c.coin.vout}`);
    const cheatCoins = await cheat.coins();
    const body = await orderBody(cheat);
    const own = [pkScriptOf(cheat.address)];

    // The cheat signs its round only after spending its coin elsewhere: arkd refuses the round.
    let orderId = '';
    let withHonest = false;
    let ended!: (m: ServerMessage) => void;
    const end = new Promise<ServerMessage>(r => ended = r);
    const pending: ServerMessage[] = [];
    let signed = false;
    const client = cheat.client(s.api);
    const ws = await client.connect(m => orderId ? void on(m) : pending.push(m));
    async function on(m: ServerMessage) {
      if ('orderId' in m && m.orderId !== orderId) return;
      if (m.type === 'sign' && !signed) {
        signed = true;
        const arkTx = Transaction.fromPSBT(Buffer.from(m.arkTx, 'base64'));
        const inputs = Array.from(
          { length: arkTx.inputsLength },
          (_, i) => arkTx.getInput(i),
        );
        // Inputs spend checkpoints; the honest taker is in the round if it has as many inputs
        // as its coins plus the maker and the cheat.
        withHonest = inputs.length >= 2 + honestCoins.length;
        const checked = checkFill(arkTx, body, cheatCoins, env.info.checkpointTapscript, own);
        await cheat.wallet.send({ address: sink.address, amount: 1_000 });
        const spent = `${cheatCoins[0]!.coin.txid}:${cheatCoins[0]!.coin.vout}`;
        await waitFor(
          async () => (await coinsAt(env, cheat.address)).every(c => `${c.txid}:${c.vout}` !== spent) || undefined,
          'the cheat coin spent',
        );
        const sig = await signFill(arkTx, checked, cheat.identity);
        ws.send({
          type: 'signature',
          roundId: m.roundId,
          orderId,
          arkTx: Buffer.from(sig.arkTx.toPSBT()).toString('base64'),
          checkpoints: Object.fromEntries(
            Object.entries(sig.checkpoints).map(([i, t]) => [i, Buffer.from(t.toPSBT()).toString('base64')]),
          ),
        });
      } else if (m.type === 'error' || m.type === 'settled' || m.type === 'expired') {
        ended(m);
      }
    }
    try {
      orderId = await client.placeOrder(signOrder(body, cheat.secret));
      ws.send({ type: 'subscribe', topics: [`order:${orderId}`] });
      pending.splice(0).forEach(m => void on(m));
      const r = await buyUsd(s.api, honest);
      const m = await end;
      assert.equal(m.type, 'error', JSON.stringify(m));
      assert.equal(m.type === 'error' && m.error.code, 'coin_spent');
      assert.ok(signed, 'the cheat was asked to sign');
      assert.ok(withHonest, 'the cheat and the honest taker were in one round');
      assert.equal((await holdings(env, cheat.address, usd.assetId)).asset, 0n, 'the cheat got nothing');
      assert.match(r.arkTxid, /^[0-9a-f]{64}$/);
    } finally {
      ws.close();
    }
    // Later rounds still settle.
    await buyUsd(s.api);
  },
);

test(
  "a maker's offer spent elsewhere leaves the book; takers fill at the other maker",
  { timeout: 300_000 },
  async () => {
    const s = await sut([maker(), maker({ rate: CHEAP })]);
    const [dear, cheap] = s.makers as [Sut['makers'][0], Sut['makers'][0]];
    // Anyone holding the cheap maker's quote fills its offer straight through arkd.
    const offer = offerContract(
      {
        maker: unhex(cheap.pubkey),
        epoch: BigInt(cheap.epoch),
        asset: usd.assetId,
        striker: unhex(cheap.striker),
        renewWindow: BigInt(cheap.renewWindow),
        maxFee: BigInt(cheap.maxFee),
      },
      { key: unhex(env.info.signerPubkey).slice(-32), exitDelaySeconds: BigInt(env.info.unilateralExitDelay) },
    );
    const sold = 10n * UNIT, paid = owed(sold, CHEAP);
    const signedQuote = signQuote(offer, {
      side: BUY_BTC,
      rateNum: CHEAP.num,
      rateDen: CHEAP.den,
      floor: 0n,
      minFill: 1n,
      expiry: BigInt(Math.floor(nowSecs())) + 600n,
    }, unhex(cheap.secretHex));
    const outsider = await wallet(100_000n);
    const [coin] = (await coinsAt(env, cheap.offerAddress)).filter(c => assetOf(c, usd.assetId) > 0n);
    assert.ok(coin, 'the cheap offer coin');
    const [mine] = await walletInputs(env, outsider);
    assert.ok(mine);
    const inputs: TxInput[] = [
      {
        coin,
        tapTree: offer.tree.encode(),
        tapLeafScript: offer.leaf('buyBtc'),
        script: offer.fill[BUY_BTC],
        witness: offer.fillWitness(BUY_BTC, signedQuote.message, signedQuote.signature),
      },
      mine,
    ];
    await submit(
      env,
      await buildTx(env, inputs, [
        {
          script: offer.tree.pkScript,
          amount: BigInt(coin.value) + paid,
          assets: [{ assetId: usd.assetId, amount: assetOf(coin, usd.assetId) - sold }],
        },
        {
          script: pkScriptOf(outsider.address),
          amount: BigInt(mine.coin.value) - paid,
          assets: [{ assetId: usd.assetId, amount: sold }],
        },
      ]),
    );

    const before = await holdings(env, dear.offerAddress, usd.assetId);
    const r = await buyUsd(s.api);
    const after = await waitFor(async () => {
      const h = await holdings(env, dear.offerAddress, usd.assetId);
      return h.asset < before.asset ? h : undefined;
    }, 'the dear maker sold');
    assert.equal(before.asset - after.asset, r.received, 'the dear maker filled the order');
    const book = await (await fetch(`${s.api}/v1/book?base=btc&quote=${usd.assetId}`)).json();
    assert.deepEqual(
      book.offers.map((o: { maker: string }) => o.maker),
      [dear.pubkey],
      'the spent offer left the book',
    );

    // Taker A is quoted from what is left, at the dear maker's price.
    const c = await rfq(s);
    const q = await c.quote(10n * UNIT);
    assert.ok(BigInt(q.from_amount) >= owed(10n * UNIT), `quoted ${q.from_amount} sats`);
  },
);
