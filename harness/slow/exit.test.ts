// The offer's `exit` leaf on L1: the maker unrolls an offer coin onchain, alone, and spends it after
// arkd's unilateral exit delay. Not in `npm run harness`: the delay is BIP68 time (1536 s on
// regtest), judged by the median time of past blocks, and regtest blocks carry wall-clock
// timestamps, so the test waits ~30 minutes of real time.
//
//   npm run harness:exit                                        # alone on the regtest stack
//   HARNESS_LOCK=/tmp/striker-harness.lock npm run harness:exit # shared stack: hold the lock only
//                                                               # while broadcasting and mining
//
// Do not run it under an outer `flock` on the same file together with HARNESS_LOCK: it would wait
// for itself.
import { EsploraProvider, networks, OnchainWallet, SingleKey, Transaction, Unroll } from '@arkade-os/sdk';
import { schnorr, secp256k1 } from '@noble/curves/secp256k1.js';
import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { randomBytes } from 'node:crypto';
import { after, test } from 'node:test';
import { bip68Seconds } from '../../contracts/loader.js';
import { offerContract } from '../../contracts/offer.js';
import {
  coinsAt,
  connect,
  disposeWallets,
  ESPLORA_URL,
  freshSecret,
  harnessWallet,
  hex,
  regtest,
  sleep,
  unhex,
  waitFor,
} from '../env.js';

const OFFER_SATS = 100_000;
const FEE = 1_000n;

/** Runs `fn` holding HARNESS_LOCK (flock(1) on that file), if set; otherwise just runs it. */
async function locked<T>(fn: () => Promise<T>): Promise<T> {
  const path = process.env.HARNESS_LOCK;
  if (!path) return fn();
  const holder = spawn('flock', [path, 'sh', '-c', 'echo locked; exec cat'], { stdio: ['pipe', 'pipe', 'inherit'] });
  await new Promise<void>((resolve, reject) => {
    holder.stdout.once('data', () => resolve());
    holder.once('exit', code => reject(new Error(`flock ${path} exited with ${code}`)));
  });
  try {
    return await fn();
  } finally {
    holder.stdin.end(); // `cat` exits, and with it the lock
  }
}

after(disposeWallets);

test('exit: the maker unrolls an offer coin to L1 and spends it alone after the exit delay', {
  timeout: 50 * 60_000,
}, async t => {
  const env = await connect();
  const esplora = new EsploraProvider(ESPLORA_URL, { forcePolling: true });
  const mine = (n = 1) => regtest('mine', String(n));
  const makerSecret = freshSecret();
  const operatorKey = unhex(env.info.signerPubkey).slice(-32);
  const offer = offerContract(
    {
      maker: schnorr.getPublicKey(makerSecret),
      epoch: 0n,
      // The exit leaf does not look at the asset; any id makes a valid offer.
      asset: hex(randomBytes(32)) + '0000',
      striker: secp256k1.getPublicKey(freshSecret(), true),
      renewWindow: 86_400n,
      maxFee: 0n,
    },
    { key: operatorKey, exitDelaySeconds: BigInt(env.info.unilateralExitDelay) },
  );
  const address = offer.address('tark', operatorKey);

  const { coin, bumper } = await locked(async () => {
    // The offer coin is a batch output (boarded straight into it), so its unroll is the batch
    // tree's branch and nothing else: no chain of earlier offchain transactions.
    const funder = await harnessWallet(env, freshSecret());
    regtest('faucet', await funder.wallet.getBoardingAddress(), '0.002', '--confirm');
    const boarding = await waitFor(
      async () => (await funder.wallet.getBoardingUtxos()).filter(u => u.status.confirmed).at(0),
      'boarding utxo',
      60_000,
    );
    await funder.wallet.settle({ inputs: [boarding], outputs: [{ address, amount: BigInt(OFFER_SATS) }] });
    const coin = await waitFor(async () => (await coinsAt(env, address)).at(0), 'offer coin', 60_000);
    assert.equal(coin.value, OFFER_SATS);

    // Fees for the unroll come from a separate onchain wallet (P2A anchors, 1P1C packages).
    const bumper = await OnchainWallet.create(SingleKey.fromPrivateKey(freshSecret()), 'regtest', esplora);
    regtest('faucet', bumper.address, '0.01', '--confirm');
    await waitFor(async () => (await bumper.getCoins()).some(c => c.status.confirmed) || undefined, 'bumper funds');

    const session = await Unroll.Session.create({ txid: coin.txid, vout: coin.vout }, bumper, esplora, env.indexer);
    for (let steps = 0; steps < 50; steps++) {
      const step = await session.next();
      if (step.type === Unroll.StepType.WAIT) mine();
      await step.do();
      if (step.type === Unroll.StepType.UNROLL) {
        t.diagnostic(`broadcast ${step.tx.id}`);
        mine();
      }
      if (step.type === Unroll.StepType.DONE) break;
    }
    const status = await waitFor(
      async () => {
        const s = await esplora.getTxStatus(coin.txid);
        return s.confirmed ? s : undefined;
      },
      'offer coin onchain',
      60_000,
    );
    t.diagnostic(`offer coin ${coin.txid}:${coin.vout} confirmed at height ${status.blockHeight}`);
    return { coin, bumper };
  });

  // The maker alone, through the exit leaf: its signature and the CSV sequence; arkd signs nothing.
  const exitTx = async () => {
    const tx = new Transaction({ version: 2 });
    tx.addInput({
      txid: coin.txid,
      index: coin.vout,
      witnessUtxo: { script: offer.tree.pkScript, amount: BigInt(coin.value) },
      tapLeafScript: [offer.leaf('exit')],
      sequence: Number(bip68Seconds(BigInt(env.info.unilateralExitDelay))),
    });
    tx.addOutputAddress(bumper.address, BigInt(coin.value) - FEE, networks.regtest);
    const signed = await SingleKey.fromPrivateKey(makerSecret).sign(tx);
    signed.finalize();
    return signed.hex;
  };
  // bitcoind directly: esplora's broadcast error keeps only the code (-26), not the reason.
  const tryBroadcast = async (): Promise<string | undefined> => {
    const raw = await exitTx();
    const [verdict] = JSON.parse(regtest('rpc', 'testmempoolaccept', JSON.stringify([raw])));
    if (verdict.allowed) return regtest('rpc', 'sendrawtransaction', raw).trim();
    assert.match(verdict['reject-reason'], /non-BIP68-final/, 'refused only for the exit delay');
    return undefined;
  };

  assert.equal(await locked(tryBroadcast), undefined, 'the exit leaf is locked until the delay passes');
  t.diagnostic('before the delay: refused as non-BIP68-final');

  // Mine one block a minute, so the median time past follows the wall clock, until it is final.
  const started = Date.now();
  let txid: string | undefined;
  while (!txid) {
    assert.ok(Date.now() - started < 45 * 60_000, 'the exit leaf never became spendable');
    await sleep(60_000);
    txid = await locked(async () => {
      mine();
      return tryBroadcast();
    });
  }
  t.diagnostic(`exit spend ${txid} after ${Math.round((Date.now() - started) / 1000)} s of waiting`);
  await locked(async () => mine());
  const spent = await waitFor(
    async () => {
      const s = await esplora.getTxStatus(txid);
      return s.confirmed ? s : undefined;
    },
    'exit spend confirmed',
    60_000,
  );
  assert.ok(spent.confirmed);
});
