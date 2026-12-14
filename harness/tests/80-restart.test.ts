// Striker restarts mid-flow, with the same key and database (sut.ts `databaseUrl`): what it held
// comes back from its database, reconciled with arkd's indexer. The restarted SUT runs no maker,
// so the book it serves can only come from Striker's own store. Outcomes on the indexer.
import { ArkAddress } from '@arkade-os/sdk';
import assert from 'node:assert/strict';
import { after, before, test } from 'node:test';
import { type RfqClient, rfqClient, type RfqQuote, type RfqRefusal, type RfqStatus } from '../actors/rfq.js';
import {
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
  waitFor,
} from '../env.js';
import { launch, type MakerSpec, type Sut } from '../sut.js';

const UNIT = 100_000_000n;
const maker: MakerSpec = { rate: { num: 1n, den: 100_000n }, offerSats: 100_000n, offerUnits: 100n * UNIT };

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

/** A bare RFQ client of Striker's key, paid to a fresh wallet of its own. */
async function rfq(solverPubkey: string) {
  const c = rfqClient(env, solverPubkey);
  clients.push(c);
  const w = await harnessWallet(env, freshSecret());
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
    async final(rfqId: string, ms = 90_000) {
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

interface BookOffer {
  maker: string;
  coin: { txid: string; vout: number; sats: string; units: string };
  quotes: { signature: string }[];
}
async function book(api: string): Promise<BookOffer[]> {
  return (await (await fetch(`${api}/v1/book?base=btc&quote=${usd.assetId}`)).json()).offers;
}

/** Pays a deposit its quoted amount from the faucet and waits until the indexer shows it. */
async function fund(q: RfqQuote) {
  faucet(q.profile.offer_address, BigInt(q.from_amount));
  await waitFor(async () => (await coinsAt(env, q.profile.offer_address)).length > 0 || undefined, 'deposit');
}

test('a restarted Striker restores its offers and reservations and fills deposits funded before, during and after the stop', async () => {
  const strikerSecretHex = hex(freshSecret());
  const first = await launch(env, usd, [maker], { feeAddress, strikerSecretHex, label: 'SUT-1' });
  running.push(first);
  assert.ok(first.api, 'the SUT serves the Striker API');
  const [resting] = await book(first.api);
  assert.ok(resting, 'the maker rests its offer');

  // Clients and the faucet first: the quotes stand 30 s, the restart has to fit in.
  const [a, b, c, d, e] = await Promise.all([1, 2, 3, 4, 5].map(() => rfq(first.solverPubkey)));
  faucet((await harnessWallet(env, freshSecret())).address, 1_000n);

  // a: settled before the stop. e: funded, Striker stops as it sees the deposit (so the restart
  // finds it funded, or in a round, or settled: it must end settled either way). b: funded while
  // Striker is down. c: funded after the restart.
  const qa = await a!.quote(10n * UNIT);
  await fund(qa);
  const settledA = await a!.final(qa.rfq_id);
  assert.equal(settledA.state, 'settled');
  const qb = await b!.quote(20n * UNIT);
  const qc = await c!.quote(30n * UNIT);
  const qe = await e!.quote(5n * UNIT);
  await fund(qe);
  await waitFor(async () => {
    const st = await e!.status(qe.rfq_id);
    return st.type === 'rfq_status' && st.state !== 'quoted' || undefined;
  }, 'e funded');
  await first.stop({ keepDatabase: true });
  running.splice(running.indexOf(first), 1);
  await fund(qb);

  // Same key and database; no maker this time.
  const second = await launch(env, usd, [], {
    feeAddress,
    strikerSecretHex,
    databaseUrl: first.config.databaseUrl,
    label: 'SUT-2',
  });
  running.push(second);
  assert.equal(second.solverPubkey, first.solverPubkey);
  assert.ok(second.api);
  await fund(qc);

  // The offer is back with its signed quote, though no maker re-submitted it.
  const [back] = await book(second.api);
  assert.ok(back, 'the offer is back on the book');
  assert.equal(back.maker, resting.maker);
  assert.equal(back.quotes[0]!.signature, resting.quotes[0]!.signature);

  // Every deposit is filled at its quote, on the indexer; a's status is still served.
  assert.deepEqual(await a!.final(qa.rfq_id), settledA);
  for (const [client, q] of [[a!, qa], [e!, qe], [b!, qb], [c!, qc]] as const) {
    const st = await client.final(q.rfq_id);
    assert.equal(st.state, 'settled', `rfq ${q.rfq_id.slice(0, 8)}: ${st.profile.failure_reason}`);
    const h = await waitFor(async () => {
      const x = await holdings(env, client.address, usd.assetId);
      return x.asset > 0n ? x : undefined;
    }, 'client payout');
    assert.equal(h.asset, BigInt(q.to_amount));
    assert.ok(h.coins.some(coin => coin.txid === st.profile.fill_txid), 'paid by the reported transaction');
  }

  // The restored offer moved on to its change: 65 units sold, 35 left, all of them free again.
  const [after] = await book(second.api);
  assert.ok(after);
  assert.equal(BigInt(after.coin.units), 35n * UNIT);
  const tooMuch = await d!.request(35n * UNIT + 1n);
  assert.equal(tooMuch.type, 'rfq_refusal');
  assert.equal((tooMuch as RfqRefusal).reason, 'amount_out_of_range');
  assert.equal((await d!.request(35n * UNIT)).type, 'rfq_quote', 'the rest is quoted');
});

test('reservations survive a restart: a quote reserves its units for its whole life', async () => {
  const strikerSecretHex = hex(freshSecret());
  const first = await launch(env, usd, [maker], { feeAddress, strikerSecretHex, label: 'SUT-1' });
  running.push(first);
  const [a, b] = await Promise.all([1, 2].map(() => rfq(first.solverPubkey)));
  const qa = await a!.quote(90n * UNIT);
  await first.stop({ keepDatabase: true });
  running.splice(running.indexOf(first), 1);

  const second = await launch(env, usd, [], {
    feeAddress,
    strikerSecretHex,
    databaseUrl: first.config.databaseUrl,
    label: 'SUT-2',
  });
  running.push(second);
  // 90 of the offer's 100 units are reserved by a's live quote: b gets at most 10.
  const refused = await b!.request(10n * UNIT + 1n);
  assert.equal(refused.type, 'rfq_refusal', JSON.stringify(refused));
  assert.equal((refused as RfqRefusal).reason, 'amount_out_of_range');
  assert.equal((await b!.request(10n * UNIT)).type, 'rfq_quote');
  // a's quote is still live, and its status served to it.
  const st = await a!.status(qa.rfq_id);
  assert.equal(st.type, 'rfq_status', JSON.stringify(st));
  assert.equal((st as RfqStatus).state, 'quoted');
});
