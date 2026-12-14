// A malicious Striker cannot make Taker B sign a payout that shortchanges it. The SUT's test-only
// `malicious` flag (harness/sut.ts) makes Striker build its first round so that the taker is
// underpaid, redirected or dropped, in a transaction arkd would settle if signed. For each mode the
// SDK must refuse to sign, the taker's coin must stay unspent at its own address (on arkd's
// indexer), and a later honest round on the same Striker must fill the same taker. A control per
// mode shows the attack is real: a taker that signs without checking is shortchanged by arkd.
import { Transaction } from '@arkade-os/sdk';
import assert from 'node:assert/strict';
import { after, before, test } from 'node:test';
import {
  BTC,
  checkFill,
  type ClientMessage,
  FillRefused,
  type OrderBody,
  type ServerMessage,
  signFill,
  signOrder,
  StrikerError,
  type TradeResult,
} from '../../sdk/ts/src/index.js';
import { type TakerB, takerB } from '../actors/taker-b.js';
import {
  coinsAt,
  connect,
  disposeWallets,
  type Env,
  freshSecret,
  harnessWallet,
  holdings,
  issueAsset,
  waitFor,
} from '../env.js';
import { launch, type Malicious, type Sut } from '../sut.js';

const UNIT = 100_000_000n;
/** Maker price, 100 000 USD/BTC: sats per asset base unit. */
const PRICE = { num: 1n, den: 100_000n };
/** Striker's fee: above dust, so the `redirect` mode can pay the payout's dust from it. */
const FEE = 1_000n;
/** Taker B's limit: at least 97 000 base units per sat, fee included (~3 % slippage). */
const LIMIT = { num: '97000', den: '1' };
const SELL = 50_000n;

let env: Env;
let usd: Awaited<ReturnType<typeof issueAsset>>;
let feeAddress: string;
const running: Sut[] = [];

before(async () => {
  env = await connect();
  usd = await issueAsset(env);
  feeAddress = (await harnessWallet(env, freshSecret())).address;
  assert.ok(env.dust < FEE, `arkd's dust ${env.dust} must be below the fee ${FEE}`);
});
after(async () => {
  await Promise.all(running.splice(0).map(s => s.stop()));
  await disposeWallets();
});

const order = (onRefused?: (reason: string, orderId: string) => void) => ({
  market: { base: BTC, quote: usd.assetId },
  sell: BTC,
  amount: { exact: 'in' as const, value: SELL },
  limit: LIMIT,
  ...(onRefused ? { onRefused: (reason: string, m: { orderId: string }) => onRefused(reason, m.orderId) } : {}),
});

/** Trades once its coins are free again: Striker unlocks them when it drops the refused order. */
async function tradeWhenFree(b: TakerB, api: string): Promise<TradeResult> {
  const deadline = Date.now() + 60_000;
  for (;;) {
    try {
      return await b.trade(api, order());
    } catch (e) {
      if (!(e instanceof StrikerError && e.code === 'coin_locked') || Date.now() > deadline) throw e;
      await new Promise(r => setTimeout(r, 500));
    }
  }
}

async function maliciousSut(mode: Malicious) {
  const s = await launch(env, usd, [{ rate: PRICE, offerSats: 100_000n, offerUnits: 1_000n * UNIT }], {
    feeSats: FEE,
    feeAddress,
    malicious: mode,
    label: `SUT ${mode}`,
  });
  running.push(s);
  const api = s.api;
  assert.ok(api, 'the SUT reports no Striker API (`ready.api`)');
  return { ...s, api };
}

type Socket = { send(m: ClientMessage): void; close(): void };
const b64 = (b: Uint8Array) => Buffer.from(b).toString('base64');
const hexOf = (b: Uint8Array) => Buffer.from(b).toString('hex');

/**
 * A careless taker: places the same order as the SDK would, but signs whatever Striker sends
 * (only the order's own inputs and checkpoints are located, as the SDK does). Resolves with the
 * settled transaction id.
 */
async function signBlindly(b: TakerB, api: string): Promise<string> {
  const coins = await b.coins();
  const body: OrderBody = {
    market: { base: BTC, quote: usd.assetId },
    sell: BTC,
    amount: { exact: 'in', value: SELL.toString() },
    limit: LIMIT,
    minFill: SELL.toString(),
    coins: coins.map(c => ({
      txid: c.coin.txid,
      vout: c.coin.vout,
      tapTree: hexOf(c.tapTree),
      leaf: hexOf(c.leaf[1].subarray(0, -1)),
    })),
    payout: b.address,
    change: b.address,
    ttlMs: 30_000,
    key: hexOf(await b.identity.xOnlyPublicKey()),
    nonce: hexOf(freshSecret().slice(0, 16)),
  };
  // Terms nothing fails: any amount of the coins, at any price.
  const total = coins.reduce((s, c) => s + BigInt(c.coin.value), 0n);
  const anything: OrderBody = {
    ...body,
    amount: { exact: 'in', value: total.toString() },
    minFill: '0',
    limit: {
      num: '0',
      den: '1',
    },
  };
  const own = [b.wallet.offchainTapscript.pkScript];
  const client = b.client(api);
  let orderId = '';
  return new Promise<string>((resolve, reject) => {
    const handle = async (m: ServerMessage, ws: Socket) => {
      if (!('orderId' in m) || m.orderId !== orderId) return;
      if (m.type === 'sign') {
        const arkTx = Transaction.fromPSBT(Buffer.from(m.arkTx, 'base64'));
        const checked = checkFill(arkTx, anything, coins, env.info.checkpointTapscript, own);
        const signed = await signFill(arkTx, checked, b.identity);
        ws.send({
          type: 'signature',
          roundId: m.roundId,
          orderId,
          arkTx: b64(signed.arkTx.toPSBT()),
          checkpoints: Object.fromEntries(Object.entries(signed.checkpoints).map(([i, t]) => [i, b64(t.toPSBT())])),
        });
      } else if (m.type === 'settled') {
        ws.close();
        resolve(m.arkTxid);
      } else if (m.type === 'error' || m.type === 'expired') {
        ws.close();
        reject(new Error(`blind taker: ${JSON.stringify(m)}`));
      }
    };
    const pending: ServerMessage[] = [];
    let ws: Socket | undefined;
    client.connect(m => (ws && orderId ? void handle(m, ws).catch(reject) : pending.push(m))).then(async w => {
      ws = w;
      orderId = await client.placeOrder(signOrder(body, b.secret));
      w.send({ type: 'subscribe', topics: [`order:${orderId}`] });
      for (const m of pending.splice(0)) void handle(m, ws!).catch(reject);
    }).catch(reject);
  });
}

const MODES: { mode: Malicious; what: string; refused: RegExp }[] = [
  { mode: 'underpay-asset', what: '10 % fewer asset units', refused: /below the limit/ },
  { mode: 'underpay-sats', what: 'the change 1 000 sats short', refused: /more than the order's/ },
  { mode: 'redirect', what: "the taker's payout sent to Striker", refused: /receives 0 .*below the limit/ },
  { mode: 'drop', what: 'no output for the taker', refused: /more than the order's/ },
];

for (const { mode, what, refused } of MODES) {
  test(`malicious Striker (${mode}): ${what}; the SDK refuses, the coin stays the taker's`, {
    timeout: 300_000,
  }, async () => {
    const s = await maliciousSut(mode);
    const api = s.api;
    const offer = s.makers[0]!.offerAddress;
    // `ready` can come before the indexer lists the resting offer.
    const offerBefore = await waitFor(async () => {
      const h = await holdings(env, offer, usd.assetId);
      return h.asset > 0n ? h : undefined;
    }, 'the resting offer');

    const b = await takerB(env, SELL + 20_000n);
    const coins = (await b.coins()).map(c => `${c.coin.txid}:${c.coin.vout}`);
    let refusedId = '';
    await assert.rejects(
      b.trade(api, order((_, id) => (refusedId = id))),
      (e: unknown) => e instanceof FillRefused && refused.test(e.message),
      `the SDK refuses to sign ${what}`,
    );
    assert.ok(refusedId, 'the refusal names the order');

    // Striker drops the unsigned order at its deadline; the coin was never spent and is still the
    // taker's, and the maker's offer is untouched.
    await waitFor(
      async () => s.logs().some(l => l.includes(`dropping ${refusedId}`)) || undefined,
      `Striker drops ${refusedId}`,
    );
    const left = (await coinsAt(env, b.address)).map(c => `${c.txid}:${c.vout}`);
    assert.deepEqual(left.sort(), [...coins].sort(), "the taker's coins are unspent at its own address");
    const offerNow = await holdings(env, offer, usd.assetId);
    assert.equal(offerNow.asset, offerBefore.asset, "the maker's offer did not move");
    assert.equal(offerNow.sats, offerBefore.sats);

    // The misbehaviour was one round: an honest round now fills the same taker with the same coin.
    const r = await tradeWhenFree(b, api);
    assert.ok(r.received * BigInt(LIMIT.den) >= r.sold * BigInt(LIMIT.num), 'filled within the limit');
    const h = await waitFor(async () => {
      const x = await holdings(env, b.address, usd.assetId);
      return x.asset > 0n ? x : undefined;
    }, 'honest payout');
    assert.equal(h.asset, r.received, 'the SDK reports what landed on the indexer');
    assert.ok(h.coins.some(c => c.txid === r.arkTxid), 'the payout comes from the reported transaction');
  });
}

for (const { mode, what } of MODES) {
  test(`control (${mode}): a taker that signs without checking is shortchanged by arkd`, {
    timeout: 300_000,
  }, async () => {
    const s = await maliciousSut(mode);
    const b = await takerB(env, SELL + 20_000n);
    const spent = (await b.coins()).map(c => `${c.coin.txid}:${c.coin.vout}`);
    const start = (await holdings(env, b.address, usd.assetId)).sats;
    const txid = await signBlindly(b, s.api);
    const h = await waitFor(async () => {
      const x = await holdings(env, b.address, usd.assetId);
      return x.coins.some(c => spent.includes(`${c.txid}:${c.vout}`)) ? undefined : x;
    }, "the blind taker's coins spent");
    const sold = start - h.sats;
    assert.ok(
      h.asset * BigInt(LIMIT.den) < sold * BigInt(LIMIT.num),
      `${what} settled in ${txid}: the taker got ${h.asset} units for ${sold} sats, below its limit`,
    );
  });
}
