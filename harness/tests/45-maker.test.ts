// The standalone maker (`striker-maker`, crates/maker) against the Rust Striker: it rests its
// offer through the API (docs/api.md §3.1), resumes it from its SQLite store after a restart, and
// re-prices while running. Outcomes are checked on arkd's indexer.
import assert from 'node:assert/strict';
import { mkdtempSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { after, before, test } from 'node:test';
import { BTC } from '../../sdk/ts/src/index.js';
import { type MakerOffer, type MakerProcess, startMaker, writeMakerConfig } from '../actors/maker.js';
import { takerB } from '../actors/taker-b.js';
import {
  connect,
  disposeWallets,
  type Env,
  freshSecret,
  fund,
  harnessWallet,
  hex,
  holdings,
  issueAsset,
  waitFor,
} from '../env.js';
import { launch, type Sut } from '../sut.js';

const UNIT = 100_000_000n;
/** 100 000 USD/BTC: sats per asset base unit. */
const PRICE = { num: 1n, den: 100_000n };
/** 95 000 USD/BTC: more units per sat for the taker. */
const CHEAP = { num: 95n, den: 10_000_000n };
const LIMIT = { num: '99000', den: '1' };
const SELL = 50_000n;
const FEE = 500n;

let env: Env;
let usd: Awaited<ReturnType<typeof issueAsset>>;
let feeAddress: string;
const running: (Sut | MakerProcess)[] = [];
const dirs: string[] = [];

before(async () => {
  env = await connect();
  usd = await issueAsset(env);
  feeAddress = (await harnessWallet(env, freshSecret())).address;
});
after(async () => {
  await Promise.all(running.splice(0).map(p => p.stop()));
  for (const d of dirs) rmSync(d, { recursive: true, force: true });
  await disposeWallets();
});

/** A Striker with an empty book (no makers of its own) under the given key. */
async function striker(secretHex: string) {
  const s = await launch(env, usd, [], { feeSats: FEE, feeAddress, strikerSecretHex: secretHex });
  running.push(s);
  assert.ok(s.api, 'the SUT reports no Striker API (`ready.api`)');
  return { ...s, api: s.api };
}

function maker(configPath: string, label: string) {
  const m = startMaker(configPath, label);
  running.push(m);
  return m;
}

/** Taker B buys with `SELL` sats; the offer at `offerAddress` must pay it at `price`. */
async function fillAt(api: string, offerAddress: string, price: { num: bigint; den: bigint }) {
  const before = await holdings(env, offerAddress, usd.assetId);
  const b = await takerB(env, SELL + 20_000n);
  const r = await b.trade(api, {
    market: { base: BTC, quote: usd.assetId },
    sell: BTC,
    amount: { exact: 'in', value: SELL },
    limit: LIMIT,
  });
  const got = await waitFor(async () => {
    const x = await holdings(env, b.address, usd.assetId);
    return x.asset > 0n ? x : undefined;
  }, 'taker B payout');
  assert.equal(got.asset, r.received, 'the SDK reports what landed on the indexer');
  const afterFill = await waitFor(async () => {
    const h = await holdings(env, offerAddress, usd.assetId);
    return h.asset < before.asset ? h : undefined;
  }, 'maker change');
  assert.equal(before.asset - afterFill.asset, r.received, 'the offer sold exactly what the taker bought');
  const paid = afterFill.sats - before.sats;
  const owed = (r.received * price.num + price.den - 1n) / price.den;
  assert.ok(paid >= owed, `maker got ${paid} sats, its price is ${owed}`);
  return { ...r, paid };
}

test(
  'a restarted maker resumes its resting offer from its store; a new price is re-signed and filled',
  { timeout: 600_000 },
  async () => {
    const dir = mkdtempSync(join(tmpdir(), 'striker-maker-'));
    dirs.push(dir);
    const files = { dir, secret: freshSecret() };
    const strikerKey = hex(freshSecret());
    const offer: MakerOffer = { assetId: usd.assetId, rate: PRICE, sats: 100_000n, units: 1_000n * UNIT };

    // First run: the maker funds its offer and rests it with Striker.
    let s = await striker(strikerKey);
    const config = writeMakerConfig(env, files, s.api, offer);
    let m = maker(config, 'maker (first run)');
    const wallet = await m.next('wallet', undefined, 60_000);
    await fund(env, wallet.address, offer.sats + 20_000n, { issuer: usd, units: offer.units });
    const first = await m.next('resting', undefined, 120_000);
    assert.equal(first.resumed, false);
    await fillAt(s.api, first.offerAddress, PRICE);

    // Both stop. A new Striker (same key, empty book); the maker starts again on the same store,
    // with an empty wallet: it must resume the offer, not fund a new one.
    await m.stop();
    await s.stop();
    s = await striker(strikerKey);
    writeMakerConfig(env, files, s.api, offer);
    m = maker(config, 'maker (restarted)');
    const again = await m.next('resting', undefined, 60_000);
    assert.equal(again.resumed, true, 'resumed the offer');
    assert.equal(again.offerAddress, first.offerAddress, 'the same offer covenant');
    assert.equal(again.epoch, first.epoch);
    assert.equal(again.expiry, first.expiry, 'the stored quote, not a new one');
    await fillAt(s.api, again.offerAddress, PRICE);

    // A new price in the config file: re-signed, accepted by Striker, and filled at.
    writeMakerConfig(env, files, s.api, { ...offer, rate: CHEAP });
    const q = await m.next('quote', e => e.rate?.num === String(CHEAP.num), 30_000);
    assert.ok(BigInt(q.expiry) > BigInt(again.expiry), 'a re-signed quote expires later');
    const r = await fillAt(s.api, again.offerAddress, CHEAP);
    assert.ok(
      r.received * PRICE.num > (SELL - FEE) * PRICE.den,
      `received ${r.received}: more than the old price gives`,
    );
  },
);
