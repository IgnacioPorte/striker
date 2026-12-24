// Ordinary standalone maker. The taker and our independent indexer always bypass the test relays.
import { ArkAddress } from '@arkade-os/sdk';
import { BTC, type RenewalEvent, StrikerClient, type TradeEvent } from '@satora/striker-sdk';
import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import { once } from 'node:events';
import { mkdtempSync, rmSync } from 'node:fs';
import { createServer, request } from 'node:http';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { DatabaseSync } from 'node:sqlite';
import { test, type TestContext } from 'node:test';
import { type MakerTiming, startMaker, writeMakerConfig } from '../actors/maker.js';
import { takerB } from '../actors/taker-b.js';
import {
  assetOf,
  coinsAt,
  connect,
  disposeWallets,
  freshSecret,
  fund,
  harnessWallet,
  hex,
  issueAsset,
  sleep,
  waitFor,
} from '../env.js';
import { holdFinalize } from '../finalize.js';
import { jsonProcess } from '../process.js';
import { launch } from '../sut.js';

async function settledReports(client: StrikerClient, offerAddress: string, count: number) {
  const settled: TradeEvent[] = [];
  const ws = await client.connect(msg => {
    if (msg.type === 'trade' && msg.state === 'settled') settled.push(msg);
  });
  try {
    ws.send({ type: 'subscribe', topics: [`offer:${hex(ArkAddress.decode(offerAddress).pkScript)}`], since: 0 });
    return await waitFor(async () => settled.length === count ? settled : undefined, 'settled trade reports');
  } finally {
    ws.close();
  }
}

/** Keep the maker away from the real feed and book. A fixed set of synthetic reports can
 * be pushed on its own test socket. Forward only info and (optionally unacknowledged) rests. */
async function relay(t: TestContext, api: string) {
  let send: ((trade: TradeEvent) => void) | undefined;
  let posts = 0;
  let drop = false;
  const target = new URL(api);
  assert.equal(target.hostname, '127.0.0.1');
  const server = createServer((req, res) => {
    if (req.method === 'POST') posts++;
    if (req.url?.startsWith('/v1/book')) return res.writeHead(503).end();
    const upstream = request(target, { method: req.method, path: req.url, headers: req.headers }, reply => {
      if (drop && req.method === 'POST') {
        reply.resume();
        res.destroy();
        return;
      }
      res.writeHead(reply.statusCode!, reply.headers);
      reply.pipe(res);
    });
    upstream.on('error', () => res.destroy());
    req.pipe(upstream);
  });
  server.on('upgrade', (req, socket) => {
    const key = req.headers['sec-websocket-key'];
    assert.ok(key);
    const accept = createHash('sha1').update(key + '258EAFA5-E914-47DA-95CA-C5AB0DC85B11').digest('base64');
    socket.write(
      'HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n'
        + `Sec-WebSocket-Accept: ${accept}\r\n\r\n`,
    );
    // A single unmasked text frame per fixture, sent after the client's subscribe frame.
    socket.once('data', () => {
      send = event => {
        const body = Buffer.from(JSON.stringify(event));
        assert.ok(body.length >= 126 && body.length < 65536);
        socket.write(Buffer.concat([Buffer.from([0x81, 126, body.length >> 8, body.length & 255]), body]));
      };
    });
    socket.on('error', () => socket.destroy());
    socket.on('end', () => socket.destroy());
  });
  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  t.after(() => {
    server.close();
  });
  const addr = server.address();
  assert.ok(addr && typeof addr !== 'string');
  return {
    url: `http://127.0.0.1:${addr.port}`,
    posts: () => posts,
    dropReply() {
      drop = true;
    },
    async push(event: TradeEvent) {
      (await waitFor(async () => send, 'maker subscribed', 3000))(event);
    },
  };
}

async function fixture(
  t: TestContext,
  units: bigint,
  timing: MakerTiming & { delaySettlement?: boolean; renew?: boolean; legacyBin?: string } = {},
) {
  const env = await connect();
  t.after(disposeWallets);
  const asset = await issueAsset(env);
  const feeAddress = (await harnessWallet(env, freshSecret())).address;
  const gate = timing.delaySettlement ? await holdFinalize(env.arkUrl) : undefined;
  const serviceEnv = gate ? { ...env, arkUrl: gate.arkUrl } : env;
  // The faucet's descendants inherit its batch expiry. Open the renewal window after the
  // first sale, rather than racing the planner or changing the regtest clock.
  let first = timing.renew ? await takerB(env, 70_000n) : undefined;
  let renew;
  if (first) {
    const expiry = (await coinsAt(env, first.address))[0]?.expiresAt;
    assert.ok(expiry);
    const windowSecs = BigInt(Math.floor((expiry.getTime() - Date.now()) / 1000) - 25);
    assert.ok(windowSecs > 0n);
    renew = { windowSecs };
  }
  const s = await launch(serviceEnv, asset, [], { feeSats: 500n, feeAddress, renew });
  const dir = mkdtempSync(join(tmpdir(), 'striker-verified-'));
  let m: ReturnType<typeof startMaker> | undefined;
  let db: DatabaseSync | undefined;
  t.after(async () => {
    await m?.stop();
    await s.stop();
    gate?.close();
    db?.close();
    rmSync(dir, { recursive: true, force: true });
  });
  assert.ok(s.api);
  const api = s.api;
  const offer = { assetId: asset.assetId, rate: { num: 1n, den: 100_000n }, sats: 100_000n, units };
  const files = { dir, secret: freshSecret() };
  const startOriginal = () => {
    const path = writeMakerConfig(env, files, api, offer, timing);
    return timing.legacyBin ? jsonProcess(timing.legacyBin, [path], { label: 'legacy maker' }) : startMaker(path);
  };
  m = startOriginal();
  const wallet = await m.next('wallet');
  await fund(env, wallet.address, offer.sats + 20_000n, { issuer: asset, units: offer.units });
  const resting = await m.next('resting');
  const client = new StrikerClient(s.api);
  const [before] = (await client.book(BTC, asset.assetId)).offers;
  assert.ok(before);
  db = new DatabaseSync(join(dir, 'maker.sqlite'), { readOnly: true });
  return {
    env,
    api,
    gate,
    asset,
    client,
    resting,
    before,
    db,
    stop: async () => m?.stop(),
    async restartWithBalances(sats: bigint, units: bigint) {
      await m?.stop();
      offer.sats = sats;
      offer.units = units;
      m = startOriginal();
      return m.next('resting');
    },
    async restart(makerApi = api, reprice = false) {
      await m?.stop();
      const rate = reprice ? { num: 95n, den: 10_000_000n } : offer.rate;
      m = startMaker(writeMakerConfig(serviceEnv, files, makerApi, { ...offer, rate }, { ...timing, pollSecs: 1 }));
      await m.next('wallet');
      return m;
    },
    reprice() {
      writeMakerConfig(serviceEnv, files, api, { ...offer, rate: { num: 95n, den: 10_000_000n } }, timing);
    },
    async buy(value: bigint) {
      const taker = first ?? await takerB(env, value + 20_000n);
      first = undefined;
      return taker.trade(api, {
        market: { base: BTC, quote: asset.assetId },
        sell: BTC,
        amount: { exact: 'in', value },
        limit: { num: '99000', den: '1' },
      });
    },
  };
}

test('standalone regtest maker records one indexer-verified partial fill', { timeout: 180_000 }, async t => {
  const { env, asset, client, resting, before, db, stop, buy } = await fixture(t, 100_000_000_000n);
  const trades = db.prepare(`SELECT v.trade_id, v.sats, v.units, v.verified_at_ms, v.old_coin, v.new_coin,
          q.asset, q.signature FROM verified_trades v JOIN quotes q ON q.id = v.quote_id`);
  assert.equal(trades.all().length, 0);
  const r = await buy(50_000n);
  const [report] = await settledReports(client, resting.offerAddress, 1);
  assert.ok(report?.oldCoin && report.newCoin);
  assert.equal(report.txid, r.arkTxid);
  assert.deepEqual(report.oldCoin, { txid: before.coin.txid, vout: before.coin.vout });
  const { vtxos: [old] } = await env.indexer.getVtxos({ outpoints: [report.oldCoin] });
  const next = (await coinsAt(env, resting.offerAddress)).find(c =>
    c.txid === r.arkTxid && c.vout === report.newCoin?.vout
  );
  assert.ok(old?.isSpent && old.spentBy && old.arkTxId === r.arkTxid && next);
  const paid = BigInt(next.value) - BigInt(old.value);
  const sold = assetOf(old, asset.assetId) - assetOf(next, asset.assetId);
  assert.equal(paid, 49_500n);
  assert.equal(sold, 4_950_000_000n);
  assert.equal(sold, r.received);
  assert.equal(report.newCoin.txid, r.arkTxid);
  assert.equal(report.sats, String(paid));
  assert.equal(report.units, String(sold));
  await waitFor(async () => trades.get() || undefined, 'maker verified trade');
  await stop(); // Read the durable result after the writer has exited.
  const rows = trades.all();
  assert.equal(rows.length, 1);
  const row = rows[0]!;
  assert.equal(row.trade_id, report.tradeId);
  assert.equal(row.old_coin, `${old.txid}:${old.vout}`);
  assert.equal(row.new_coin, `${next.txid}:${next.vout}`);
  assert.equal(row.asset, asset.assetId);
  assert.equal(row.signature, before.quotes[0]!.signature);
  assert.equal(row.sats, Number(paid));
  assert.equal(row.units, Number(sold));
  assert.ok(typeof row.verified_at_ms === 'number' && row.verified_at_ms > 0);
  t.diagnostic(
    JSON.stringify({
      ...row,
      checkpoint: old.spentBy,
      remainingSats: String(next.value),
      remainingUnits: String(assetOf(next, asset.assetId)),
    }),
  );
});

const legacyBin = process.env.STRIKER_LEGACY_MAKER_BIN;
test('legacy restart with remaining balances: recover the original fill before repricing without reports', {
  timeout: 90_000,
  skip: !legacyBin && 'set STRIKER_LEGACY_MAKER_BIN to the pre-accounting maker',
}, async t => {
  const f = await fixture(t, 10_000_000_000n, { legacyBin });
  const purchase = await f.buy(50_000n);
  const [report] = await settledReports(f.client, f.resting.offerAddress, 1);
  const [change] = await coinsAt(f.env, f.resting.offerAddress);
  assert.ok(report && change && change.txid === purchase.arkTxid);
  assert.equal(change.vout, 0);
  const sats = BigInt(change.value);
  const units = assetOf(change, f.asset.assetId);
  const resumed = await f.restartWithBalances(sats, units);
  assert.ok(resumed.resumed && resumed.offerAddress === f.resting.offerAddress);
  await f.stop();
  const position = () => f.db.prepare('SELECT coin, sats, units FROM offers').get()!;
  const legacy = position();
  assert.equal(legacy.coin, `${change.txid}:0`);
  assert.equal(legacy.sats, Number(sats));
  assert.equal(legacy.units, Number(units));
  const versions = f.db.prepare('SELECT version FROM _sqlx_migrations ORDER BY version').all();
  assert.deepEqual(versions.map(r => r.version), [1, 2]);

  const feed = await relay(t, f.api);
  const upgraded = await f.restart(feed.url, true);
  await upgraded.next('resting', () => true, 10_000);
  await f.stop();
  assert.equal(f.db.prepare('SELECT * FROM offer_reports').get(), undefined);
  const fills = f.db.prepare('SELECT * FROM verified_trades');
  const rows = fills.all();
  assert.equal(rows.length, 1, 'change must not be mistaken for funding');
  const row = rows[0]!;
  assert.equal(row.trade_id, report.tradeId);
  assert.equal(row.old_coin, `${f.before.coin.txid}:${f.before.coin.vout}`);
  assert.equal(row.new_coin, legacy.coin);
  assert.equal(row.sats, Number(sats - 100_000n));
  assert.equal(row.units, Number(purchase.received));
  assert.equal(row.remaining_sats, legacy.sats);
  assert.equal(row.remaining_units, legacy.units);
  assert.equal(row.quote_id, 1);
  assert.equal(f.db.prepare('SELECT id FROM quotes WHERE accepted = 1').all().length, 2);
  assert.deepEqual(position(), legacy);

  await f.restart(f.api, true);
  await waitFor(
    async () => f.db.prepare('SELECT cursor FROM trades').get()?.cursor === report.cursor || undefined,
    'late settlement',
  );
  await f.stop();
  assert.deepEqual(fills.all(), rows);
  assert.equal(f.db.prepare('SELECT * FROM pending_trades').get(), undefined);
  assert.deepEqual(position(), legacy);
  t.diagnostic(
    `${report.tradeId}: recovered ${row.sats} sats / ${row.units} units before replay, unchanged at ${report.cursor}`,
  );
});

test('a settled report with inconsistent amounts disputes the trade and stops quoting across restart', {
  timeout: 90_000,
}, async t => {
  const f = await fixture(t, 20_000_000_000n, { delaySettlement: true });
  await f.stop();
  const feed = await relay(t, f.api);
  const release = waitFor(async () => f.gate?.pending(), 'FinalizeTx').then(fn => fn());
  await Promise.all([f.buy(50_000n), release]);
  const [actual] = await settledReports(f.client, f.resting.offerAddress, 1);
  assert.ok(actual);
  f.gate?.delayEvidence('GetVirtualTxs');
  const first = await f.restart(feed.url);
  await feed.push({ ...actual, sats: String(BigInt(actual.sats) + 1n) });
  await waitFor(
    async () => f.db.prepare('SELECT state FROM pending_trades').get()?.state === 'settled' || undefined,
    'inconsistent report received while evidence is unavailable',
  );
  f.gate?.delayEvidence();
  await first.next('log', e => e.line.includes('DISPUTED'), 8000);
  f.reprice();
  await sleep(2200);
  const second = await f.restart(feed.url, true);
  await second.next('log', e => e.line.includes('DISPUTED'), 5000);
  await f.stop();
  assert.equal(f.db.prepare('SELECT state FROM trades').get()?.state, 'disputed');
  assert.equal(f.db.prepare('SELECT * FROM verified_trades').get(), undefined);
  assert.equal(f.db.prepare('SELECT coin FROM offers').get()?.coin, `${f.before.coin.txid}:${f.before.coin.vout}`);
  assert.equal(f.db.prepare('SELECT * FROM quotes').all().length, 1);
  assert.equal(feed.posts(), 0);
  t.diagnostic(
    `${actual.tradeId}: expected ${actual.sats}, reported ${
      BigInt(actual.sats) + 1n
    }, no verification, signature or rest`,
  );
});

test(
  'a failed attempt releases only its pending exposure and does not hide an unreported fill',
  { timeout: 90_000 },
  async t => {
    const f = await fixture(t, 20_000_000_000n);
    await f.stop();
    const feed = await relay(t, f.api);
    const m = await f.restart(feed.url);
    await m.next('resting');
    const { coin } = f.before;
    const q = f.before.quotes[0]!;
    // Distinct synthetic attempts, both on the original outpoint. No change to a transaction.
    const matched: TradeEvent = {
      type: 'trade',
      cursor: 1,
      time: Date.now(),
      offerId: hex(ArkAddress.decode(f.resting.offerAddress).pkScript),
      tradeId: '01'.repeat(16),
      assetId: f.asset.assetId,
      side: 'buyBtc',
      state: 'matched',
      sats: '49500',
      units: '4950000000',
      quote: {
        quoteId: createHash('sha256').update(Buffer.from(q.message, 'hex')).digest('hex'),
        rate: q.rate,
        expiry: q.expiry,
      },
      remaining: { sats: '149500', units: '15050000000' },
    };
    const submitted: TradeEvent = {
      ...matched,
      cursor: 2,
      state: 'submitted',
      txid: '02'.repeat(32),
      oldCoin: { txid: coin.txid, vout: coin.vout },
      newCoin: { txid: '02'.repeat(32), vout: 0 },
    };
    await feed.push(matched);
    const pending = f.db.prepare('SELECT trade_id,state,units FROM pending_trades');
    const states = async (...states: string[]) =>
      waitFor(async () => {
        const rows = pending.all();
        return rows.map(r => r.state).sort().join() === states.join() ? rows : undefined;
      }, 'pending ' + states.join());
    assert.equal((await states('matched'))[0]!.units, 4950000000);
    await feed.push(submitted);
    await states('submitted');
    const another = { ...matched, cursor: 3, tradeId: '03'.repeat(16) };
    await feed.push(another);
    await states('matched', 'submitted');
    await feed.push({ ...submitted, cursor: 4, state: 'failed', reason: 'restarted' });
    assert.equal((await states('matched'))[0]!.trade_id, another.tradeId);
    const current = {
      ...submitted,
      cursor: 5,
      tradeId: another.tradeId,
      txid: '04'.repeat(32),
      newCoin: { txid: '04'.repeat(32), vout: 0 },
    };
    await feed.push(current);
    await states('submitted');
    const r = await f.buy(50_000n);
    const fills = f.db.prepare('SELECT * FROM verified_trades');
    await m.next('log', e => e.line.includes('awaiting settlement report'), 5000);
    assert.equal(fills.get(), undefined, 'unresolved current attempt still matters');
    await feed.push({ ...current, cursor: 6, state: 'failed', reason: 'restarted' });
    await states();
    const row = await waitFor(async () => fills.get() || undefined, 'fill after stale failed report', 5000);
    assert.equal(row.new_coin, `${r.arkTxid}:0`);
    assert.equal(fills.all().length, 1);
    assert.equal(f.db.prepare("SELECT * FROM trades WHERE state='failed'").all().length, 2);
    assert.equal(pending.all().length, 0);
    t.diagnostic(
      `matched, submitted, two distinct failures released, recovered ${row.trade_id} without reports or book`,
    );
  },
);

test(
  'two missed fills use the originally signed quote despite a lost rest reply and no book',
  { timeout: 90_000 },
  async t => {
    const f = await fixture(t, 20_000_000_000n);
    await f.stop();
    const feed = await relay(t, f.api);
    feed.dropReply();
    const m = await f.restart(feed.url, true);
    await m.next('log', e => e.line.includes('HTTP') || e.line.includes('Striker API'));
    await f.stop();
    const signed = f.db.prepare('SELECT * FROM quotes ORDER BY id DESC').get()!;
    assert.equal(signed.accepted, 0);
    const [actual] = (await f.client.book(BTC, f.asset.assetId)).offers;
    assert.equal(actual?.quotes[0]?.signature, signed.signature);
    await f.buy(50_000n);
    await f.buy(50_000n);
    const reports = await settledReports(f.client, f.resting.offerAddress, 2);
    await f.restart(feed.url);
    const fills = f.db.prepare('SELECT * FROM verified_trades ORDER BY remaining_units DESC');
    await waitFor(async () => fills.all().length === 2 || undefined, 'two missed fills');
    await f.stop();
    const rows = fills.all();
    assert.equal(f.db.prepare('SELECT * FROM offer_reports').get(), undefined);
    assert.deepEqual(rows.map(r => r.trade_id), reports.map(r => r.tradeId));
    assert.equal(rows[0]!.new_coin, rows[1]!.old_coin);
    for (const [i, row] of rows.entries()) {
      assert.equal(row.quote_id, signed.id);
      assert.equal(row.remaining_units, Number(reports[i]!.remaining.units));
      assert.equal(row.remaining_sats, Number(reports[i]!.remaining.sats));
    }
    await f.restart();
    await waitFor(
      async () =>
        f.db.prepare('SELECT MAX(cursor) AS head FROM offer_reports').get()?.head === reports[1]!.cursor || undefined,
      'replay',
    );
    await f.stop();
    assert.deepEqual(fills.all(), rows);
    assert.equal(f.db.prepare('SELECT * FROM pending_trades').get(), undefined);
    t.diagnostic(`unacknowledged quote ${signed.id}, ${rows.map(r => r.trade_id)}; late reports joined unchanged rows`);
  },
);

for (const missed of [false, true]) {
  test(
    `restart between submitted and settled: ${
      missed ? 'resolve by timeout without book' : 'resume cursor and retry delayed evidence'
    }`,
    { timeout: 90_000 },
    async t => {
      const f = await fixture(t, 10_000_000_000n, { delaySettlement: true });
      const gate = f.gate;
      assert.ok(gate);
      const reports = f.db.prepare('SELECT * FROM offer_reports ORDER BY cursor DESC');
      const pending = f.db.prepare('SELECT * FROM pending_trades');
      const fills = f.db.prepare('SELECT * FROM verified_trades');
      const old = `${f.before.coin.txid}:${f.before.coin.vout}`;
      const unchanged = () => {
        assert.equal(fills.get(), undefined);
        assert.equal(f.db.prepare('SELECT coin FROM offers').get()?.coin, old);
        assert.equal(f.db.prepare('SELECT COUNT(*) AS n FROM quotes').get()?.n, 1);
      };
      const during = async () => {
        const release = await waitFor(async () => gate.pending(), 'FinalizeTx');
        try {
          const row = await waitFor(
            async () => pending.get()?.state === 'submitted' ? reports.get() : undefined,
            'submitted on disk',
          );
          assert.equal(reports.all().length, 2);
          await f.stop();
          unchanged();
          const resumed = await f.restart();
          await resumed.next('log', e => e.line.includes('awaiting settlement report'), 5000);
          await f.stop();
          unchanged();
          assert.deepEqual(reports.get(), row);
          return row;
        } finally {
          release();
        }
      };
      const [purchase, submitted] = await Promise.all([f.buy(50_000n), during()]);
      const [settled] = await settledReports(f.client, f.resting.offerAddress, 1);
      assert.ok(settled?.newCoin && settled.oldCoin && settled.txid === purchase.arkTxid);
      assert.equal(submitted.trade_id, settled.tradeId);
      const { vtxos: [spent] } = await f.env.indexer.getVtxos({ outpoints: [settled.oldCoin] });
      const [next] = await coinsAt(f.env, f.resting.offerAddress);
      assert.ok(spent?.isSpent && spent.arkTxId === purchase.arkTxid && next?.txid === purchase.arkTxid);
      const feed = missed ? await relay(t, f.api) : undefined;
      gate.delayEvidence('GetVirtualTxs');
      const delayed = await f.restart(feed?.url, true);
      await delayed.next('log', e => e.line.includes('indexer virtual transactions'), 5000);
      if (!missed) {
        await waitFor(async () => reports.get()?.cursor === settled.cursor || undefined, 'replayed settlement');
      }
      await f.stop();
      unchanged();
      gate.delayEvidence('GetVtxoChain');
      const again = await f.restart(feed?.url, true);
      await again.next('log', e => e.line.includes('indexer change chain'), 5000);
      if (missed) await sleep(Math.max(0, Number(submitted.received_at_ms) + 11500 - Date.now()));
      unchanged();
      assert.equal(feed?.posts() ?? 0, 0);
      assert.equal(pending.get()?.state, missed ? 'submitted' : 'settled');
      gate.delayEvidence();
      const row = await waitFor(async () => fills.get() || undefined, 'verified on retry');
      await f.stop();
      assert.equal(row.trade_id, settled.tradeId);
      assert.equal(row.old_coin, old);
      assert.equal(row.new_coin, `${next.txid}:${next.vout}`);
      assert.equal(row.sats, Number(next.value) - Number(spent.value));
      assert.equal(row.units, Number(assetOf(spent, f.asset.assetId) - assetOf(next, f.asset.assetId)));
      assert.equal(row.quote_id, 1);
      assert.equal(pending.get(), undefined);
      assert.equal(reports.get()?.cursor, missed ? submitted.cursor : settled.cursor);
      await f.restart();
      await waitFor(async () => reports.get()?.cursor === settled.cursor || undefined, 'caught up');
      await f.stop();
      assert.deepEqual(fills.all(), [row]);
      assert.equal(reports.all().length, 3);
      assert.equal(f.db.prepare('SELECT state FROM trades').get()?.state, 'verified');
      t.diagnostic(
        `${settled.tradeId}: cursors ${submitted.cursor} to ${settled.cursor}, delayed evidence held position, verified once at ${row.verified_at_ms}`,
      );
    },
  );
}

test('offline sale, renewal and full depletion: the batch fee is not a trade', { timeout: 180_000 }, async t => {
  const f = await fixture(t, 9_900_000_000n, { renew: true });
  await f.stop();
  const a = await f.buy(50_000n);
  let renewed: RenewalEvent | undefined;
  const ws = await f.client.connect(msg => {
    if (msg.type === 'renewal') renewed = msg;
  });
  const script = hex(ArkAddress.decode(f.resting.offerAddress).pkScript);
  try {
    ws.send({ type: 'subscribe', topics: [`offer:${script}`], since: 0 });
    await waitFor(async () => renewed, 'renewal of first change', 120_000);
  } finally {
    ws.close();
  }
  assert.ok(renewed);
  const b = await f.buy(50_000n);
  const { vtxos } = await f.env.indexer.getVtxos({ scripts: [script] });
  const old = vtxos.find(c => c.txid === a.arkTxid);
  const leaf = vtxos.find(c => c.txid === renewed?.newCoin.txid && c.vout === renewed.newCoin.vout);
  const cash = vtxos.find(c => c.txid === b.arkTxid && c.script === script);
  assert.ok(old && leaf && cash);
  assert.equal(old.settledBy, renewed.txid);
  assert.deepEqual(leaf.commitmentTxIds, [renewed.txid]);
  assert.equal(assetOf(old, f.asset.assetId), assetOf(leaf, f.asset.assetId));
  assert.equal(leaf.arkTxId, b.arkTxid);
  assert.equal(assetOf(cash, f.asset.assetId), 0n);
  const feed = await relay(t, f.api);
  await f.restart(feed.url, true);
  const movements = f.db.prepare('SELECT * FROM movements ORDER BY rowid');
  await waitFor(async () => movements.all().length === 3 || undefined, 'fill / renewal / fill');
  await f.stop();
  const rows = movements.all();
  const batch = rows[1]!;
  assert.equal(batch.trade_id, null);
  assert.equal(batch.fee, Number(old.value) - Number(leaf.value));
  assert.equal(batch.fee, Number(renewed.fee));
  assert.equal(batch.txid, renewed.txid);
  assert.equal(rows[0]!.new_coin, batch.old_coin);
  assert.equal(rows[2]!.old_coin, batch.new_coin);
  assert.equal(f.db.prepare('SELECT * FROM verified_trades').all().length, 2);
  assert.equal(f.db.prepare('SELECT * FROM offers').get()?.units, 0);
  assert.equal(f.db.prepare('SELECT * FROM offers').get()?.sats, Number(cash.value));
  assert.equal(feed.posts(), 0);
  await f.restart(undefined, true);
  await waitFor(
    async () => f.db.prepare('SELECT * FROM offer_reports').all().length === 7 || undefined,
    'late reports including renewal',
  );
  await sleep(1200);
  await f.stop();
  assert.equal(f.db.prepare('SELECT * FROM quotes').all().length, 1);
  assert.equal(f.db.prepare('SELECT * FROM offer_reports WHERE dispute IS NOT NULL').get(), undefined);
  assert.deepEqual(movements.all(), rows);
  t.diagnostic(`two fills, one renewal at ${batch.txid}, fee ${batch.fee}, zero units`);
});
