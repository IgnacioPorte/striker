// Renewal of a resting offer, at the contract level: the harness plays Striker (it holds the renew
// key) and drives a real batch with arkd as the only co-signer. No emulator: arkd runs the offer's
// `renew` function on the intent proof. A faithful renewal moves the coin, unchanged, into a new
// batch with a later expiry; every misuse is refused when the intent is registered.
//
// Fees: `.env.regtest` charges an intent input only when it expires more than ~6 days out, and
// regtest VTXOs expire after a day, so an exact-value renewal is free here. The offer lets a
// renewal pay arkd up to `maxFee` sats from the coin; to exercise that, a renewal hands arkd more
// than it asks for, by giving the renewed output less value than the input.
import {
  arkade,
  asset,
  Batch,
  EmulatorPacket,
  Extension,
  networks,
  Proof,
  resolvePrevTxs,
  SingleKey,
  TreeSignerSession,
  type VirtualCoin,
} from '@arkade-os/sdk';
import { schnorr, secp256k1 } from '@noble/curves/secp256k1.js';
import { RawWitness } from '@scure/btc-signer';
import assert from 'node:assert/strict';
import { after, before, test } from 'node:test';
import { type OfferContract, offerContract } from '../../contracts/offer.js';
import {
  assetOf,
  coinsAt,
  connect,
  disposeWallets,
  type Env,
  freshSecret,
  hex,
  issueAsset,
  unhex,
  waitFor,
} from '../env.js';
import { buildTx, refusedByCovenant, submit } from '../tx.js';

const b64 = (b: Uint8Array) => Buffer.from(b).toString('base64');
const UNITS = 500n * 100_000_000n, SATS = 30_000;
/** The offers' cap on a renewal's fee (the maker's default). */
const MAX_FEE = 1_000n;

let env: Env, usd: Awaited<ReturnType<typeof issueAsset>>;
// Striker's tree-signer secret: its compressed key is pinned as cosigner, its x-only key is in the leaf.
const strikerSecret = freshSecret();
const striker = SingleKey.fromPrivateKey(strikerSecret);
const strikerKey = secp256k1.getPublicKey(strikerSecret, true);
const maker = schnorr.getPublicKey(freshSecret());

before(async () => {
  env = await connect();
  usd = await issueAsset(env);
});
after(disposeWallets);

const operator = () => ({
  key: unhex(env.info.signerPubkey).slice(-32),
  exitDelaySeconds: BigInt(env.info.unilateralExitDelay),
});
const offerWith = (renewWindow: bigint, maxFee = MAX_FEE) =>
  offerContract({ maker, epoch: 0n, asset: usd.assetId, striker: strikerKey, renewWindow, maxFee }, operator());

/** Rests sats and units on the offer (sent by the asset bank) and returns the coin. */
async function rest(offer: OfferContract): Promise<VirtualCoin> {
  const address = offer.address('tark', operator().key);
  await usd.send(address, UNITS, SATS);
  return waitFor(async () => (await coinsAt(env, address)).find(c => assetOf(c, usd.assetId) === UNITS), 'offer coin');
}

interface Renewal {
  /** The renewed output (default: the coin's script, value and assets). */
  output?: { script?: Uint8Array; amount?: bigint; units?: bigint };
  cosigners?: string[];
  onchain?: number[];
  /** An extra proof output, e.g. Striker paying itself out of the fee slack. */
  extra?: { script: Uint8Array; amount: bigint };
  /**
   * `estimate`: the same fields under arkd's `estimate-intent-fee` type (the SDK cannot encode it).
   * `delete`: a deletion, whose only output is the packet carrying the renew script.
   */
  kind?: 'estimate' | 'delete';
  /** Whether Striker signs the proof (default: yes). */
  signed?: boolean;
}
/** The intent proof registering `coin` into a batch through the renew leaf. */
async function renewal(offer: OfferContract, coin: VirtualCoin, r: Renewal = {}) {
  const prevTx = (await resolvePrevTxs([coin.txid], env.indexer)).get(coin.txid);
  assert.ok(prevTx, 'funding ark tx');
  const leaf = offer.leaf('renew');
  const input = {
    ...coin,
    tapTree: offer.tree.encode(),
    forfeitTapLeafScript: leaf,
    proofTapLeafScript: leaf,
    prevTx,
    arkadeScriptBytes: offer.renew,
  };
  const message: Proof.RegisterMessage = {
    type: 'register',
    onchain_output_indexes: r.onchain ?? [],
    valid_at: 0,
    expire_at: 0,
    cosigners_public_keys: r.cosigners ?? [offer.cosigner],
  };
  const units = r.output?.units ?? UNITS;
  // Proof input 1 is the coin (input 0 is the BIP322 message input); output 0 the renewed coin.
  const packets = [
    asset.Packet.create([
      asset.AssetGroup.create(
        asset.AssetId.fromString(usd.assetId),
        null,
        [asset.AssetInput.create(1, UNITS)],
        [asset.AssetOutput.create(0, units)],
        [],
      ),
    ]),
    EmulatorPacket.create([{ vin: 1, script: offer.renew, witness: RawWitness.encode([]) }]),
  ];
  // The canonical message text the proof commits to (field order as the SDK encodes `register`).
  const text = r.kind === 'delete'
    ? JSON.stringify({ type: 'delete', expire_at: 0 })
    : r.kind === 'estimate'
    ? Proof.encodeMessage(message).replace('"type":"register"', '"type":"estimate-intent-fee"')
    : Proof.encodeMessage(message);
  const outputs = r.kind === 'delete'
    ? [Extension.create([packets[1]!]).txOut()]
    : [
      { script: r.output?.script ?? offer.tree.pkScript, amount: r.output?.amount ?? BigInt(coin.value) },
      Extension.create(packets).txOut(),
      ...(r.extra ? [r.extra] : []),
    ];
  const unsigned = Proof.create(text, [input], outputs);
  const proof = r.signed === false ? unsigned : await striker.sign(unsigned);
  return { input, message, text, proof: b64(proof.toPSBT()) };
}

/** Registers the renewal and drives the batch as Striker; resolves with the commitment txid. */
async function renewThroughBatch(intent: Awaited<ReturnType<typeof renewal>>) {
  const abort = new AbortController();
  const stream = env.ark.getEventStream(abort.signal, [hex(strikerKey), `${intent.input.txid}:${intent.input.vout}`]);
  const first = stream.next();
  void first.catch(() => {});
  const primed = (async function*() {
    const f = await first;
    if (!f.done) yield f.value;
    yield* stream;
  })();
  try {
    const intentId = await env.ark.registerIntent({ proof: intent.proof, message: intent.message });
    // A fresh musig session per batch, from the pinned key: nonces are never reused.
    const handler = arkade.createArkadeBatchHandler(
      intentId,
      [intent.input],
      striker,
      intent.proof,
      intent.message,
      new TreeSignerSession(strikerSecret),
      env.ark,
      undefined,
      networks.regtest,
    );
    return await Batch.join(primed, handler, { abortController: abort });
  } finally {
    abort.abort();
  }
}

async function refusedAtRegistration(intent: Awaited<ReturnType<typeof renewal>>, reason: RegExp) {
  let text = '';
  await assert.rejects(env.ark.registerIntent({ proof: intent.proof, message: intent.message }), e => {
    text = e instanceof Error ? e.message : String(e);
    return true;
  });
  assert.match(text, reason, `refused for another reason: ${text}`);
  if (process.env.HARNESS_DEBUG) console.error(`refusal: ${text}`);
  return text;
}

test('renew: misuse is refused when the intent is registered', { timeout: 300_000 }, async t => {
  const offer = offerWith(7n * 86_400n);
  const coin = await rest(offer);
  const other = hex(secp256k1.getPublicKey(freshSecret(), true));
  // Each misuse fails its own check in the renew function (input 1; input 0 is the message input).
  const at = (what: string) => new RegExp(`input 1: failed to execute arkade script: .*${what}`);
  const cases: [string, Renewal, RegExp][] = [
    // One sat more than the offer lets a renewal pay arkd: refused at the value check.
    ['value - (maxFee + 1)', { output: { amount: BigInt(coin.value) - MAX_FEE - 1n } }, at('OP_VERIFY position=119')],
    [
      'to another script',
      { output: { script: offerWith(86_400n).tree.pkScript } },
      at('OP_TUNNEL .*does not preserve source script'),
    ],
    ['assets - 1', { output: { units: UNITS - 1n } }, at('OP_TUNNEL .*does not preserve source assets')],
    // Striker keeping part of the fee slack in an output of its own, within maxFee.
    [
      'an extra output for Striker',
      {
        output: { amount: BigInt(coin.value) - 500n },
        extra: { script: offerWith(86_400n).tree.pkScript, amount: 500n },
      },
      at('OP_NUMEQUALVERIFY position=106'),
    ],
    ['an onchain output', { onchain: [0] }, at('OP_EQUALVERIFY position=103')],
    ['another cosigner', { cosigners: [other] }, at('OP_EQUALVERIFY position=217')],
    ['an extra cosigner', { cosigners: [offer.cosigner, other] }, at('OP_VERIFY position=245')],
    // The proof's message input spends the same leaf, which needs Striker's key: nobody else can
    // register a renewal and so lock the offer out of fills until the batch ends.
    ['not signed by Striker', { signed: false }, /input 0 has no tapscript signatures/],
  ];
  for (const [label, r, reason] of cases) {
    const text = await refusedAtRegistration(await renewal(offer, coin, r), reason);
    t.diagnostic(`${label}: ${text.slice(0, 160)}`);
  }
  // Renewal opens only `renewWindow` seconds before expiry; regtest coins expire a day out.
  const early = offerWith(600n);
  const earlyCoin = await rest(early);
  t.diagnostic(
    `window not open: ${
      (await refusedAtRegistration(await renewal(early, earlyCoin), at('OP_VERIFY position=73'))).slice(0, 160)
    }`,
  );
});

test('renew: the renew leaf cannot move the coin offchain', { timeout: 120_000 }, async () => {
  const offer = offerWith(7n * 86_400n);
  const coin = await rest(offer);
  const built = await buildTx(
    env,
    [{
      coin,
      tapTree: offer.tree.encode(),
      tapLeafScript: offer.leaf('renew'),
      script: offer.renew,
      witness: [],
      signer: striker,
    }],
    [{ script: offer.tree.pkScript, amount: BigInt(coin.value), assets: [{ assetId: usd.assetId, amount: UNITS }] }],
  );
  // Outside an intent proof there is no intent message: the first intent check (`type`) fails.
  await refusedByCovenant(() => submit(env, built), 0, /OP_VERIFY position=6/);
});

/** Renews the offer's coin through a batch, the renewed output `fee` sats short of the input;
 * checks the renewed coin keeps script and assets, holds `value - fee` and expires later. */
async function renewsPaying(t: { diagnostic(m: string): void }, fee: bigint) {
  const offer = offerWith(7n * 86_400n);
  const coin = await rest(offer);
  const started = Date.now();
  const commitment = await renewThroughBatch(
    await renewal(offer, coin, { output: { amount: BigInt(coin.value) - fee } }),
  );
  t.diagnostic(`renewed in commitment ${commitment} after ${Date.now() - started} ms, paying arkd ${fee} sats`);
  const renewed = await waitFor(
    async () =>
      (await coinsAt(env, offer.address('tark', operator().key)))
        .find(c => c.commitmentTxIds?.includes(commitment)),
    'renewed coin',
    60_000,
  );
  assert.equal(BigInt(renewed.value), BigInt(coin.value) - fee);
  assert.equal(assetOf(renewed, usd.assetId), UNITS);
  assert.ok(coin.expiresAt && renewed.expiresAt && renewed.expiresAt > coin.expiresAt, 'expiry moved out');
  assert.ok(
    !(await coinsAt(env, offer.address('tark', operator().key))).some(c =>
      c.txid === coin.txid && c.vout === coin.vout
    ),
    'old coin spent',
  );
}

test('renew: Striker renews the offer through a batch, arkd co-signing; the coin keeps script, value and assets', {
  timeout: 300_000,
}, t => renewsPaying(t, 0n));

// arkd's fee is Σin − Σout of the intent, and it takes more than its fee program asks for: the
// renewal leaves arkd `maxFee` sats although regtest's program charges this input nothing.
test('renew: a renewal paying arkd up to maxFee settles; the coin keeps script and assets', {
  timeout: 300_000,
}, t => renewsPaying(t, MAX_FEE));

/** arkd's fee estimate for an intent (REST; the SDK has no call for it). */
async function estimateFee(intent: Awaited<ReturnType<typeof renewal>>) {
  const res = await fetch(`${env.arkUrl}/v1/batch/estimateFee`, {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify({ intent: { proof: intent.proof, message: intent.text } }),
  });
  const body = await res.text();
  assert.equal(res.status, 200, `estimate refused: ${body}`);
  return BigInt(JSON.parse(body).fee ?? 0);
}

test('renew: Striker can ask arkd for the fee and withdraw a registered renewal', { timeout: 300_000 }, async () => {
  const offer = offerWith(7n * 86_400n);
  const coin = await rest(offer);
  // The fee estimate runs the renew script like a registration does (and its checks).
  assert.equal(await estimateFee(await renewal(offer, coin, { kind: 'estimate' })), 0n, 'free on regtest');
  await assert.rejects(
    estimateFee(
      await renewal(offer, coin, { kind: 'estimate', output: { amount: BigInt(coin.value) - MAX_FEE - 1n } }),
    ),
    /OP_VERIFY/,
  );
  // Registered, then withdrawn with a delete proof through the same leaf: the coin is free again,
  // so a second registration of it goes through.
  const reg = await renewal(offer, coin);
  await env.ark.registerIntent({ proof: reg.proof, message: reg.message });
  const del = await renewal(offer, coin, { kind: 'delete' });
  await env.ark.deleteIntent({ proof: del.proof, message: { type: 'delete', expire_at: 0 } });
  await env.ark.registerIntent({ proof: reg.proof, message: reg.message });
  const del2 = await renewal(offer, coin, { kind: 'delete' });
  await env.ark.deleteIntent({ proof: del2.proof, message: { type: 'delete', expire_at: 0 } });
  // Nobody else can: a deletion not signed by Striker is refused.
  await env.ark.registerIntent({ proof: reg.proof, message: reg.message });
  const forged = await renewal(offer, coin, { kind: 'delete', signed: false });
  await assert.rejects(env.ark.deleteIntent({ proof: forged.proof, message: { type: 'delete', expire_at: 0 } }));
  const del3 = await renewal(offer, coin, { kind: 'delete' });
  await env.ark.deleteIntent({ proof: del3.proof, message: { type: 'delete', expire_at: 0 } });
});
