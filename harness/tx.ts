// Builds and submits Arkade offchain transactions by hand, so the harness can play an honest or a
// malicious taker against covenant outputs. Uses the shared contract definitions (contracts/) and
// the SDK; never the system under test.
import {
  ArkAddress,
  type ArkTxInput,
  asset,
  attachPrevArkTxs,
  buildOffchainTx,
  combineTapscriptSigs,
  CSVMultisigTapscript,
  EmulatorPacket,
  Extension,
  matchServerCheckpoints,
  SingleKey,
  type TapLeafScript,
  Transaction,
  type VirtualCoin,
  type Wallet,
} from '@arkade-os/sdk';
import { RawWitness } from '@scure/btc-signer';
import assert from 'node:assert/strict';
import { coinsAt, type Env, hex, unhex } from './env.js';

const b64 = (b: Uint8Array) => Buffer.from(b).toString('base64');

export interface Coin extends Pick<VirtualCoin, 'txid' | 'vout' | 'value'> {
  assets?: { assetId: string; amount: string | number | bigint }[];
}
export interface TxInput {
  coin: Coin;
  tapTree: Uint8Array;
  tapLeafScript: TapLeafScript;
  /** A covenant input: its Arkade Script and witness (bottom to top). */
  script?: Uint8Array;
  witness?: Uint8Array[];
  /** A plain wallet input: the key that signs it and its checkpoint. */
  signer?: SingleKey;
}
export interface TxOutput {
  script: Uint8Array;
  amount: bigint;
  assets?: { assetId: string; amount: bigint }[];
}

/** One asset group per asset id, from the inputs' coins and the outputs' declared assets. */
function assetPacket(inputs: TxInput[], outputs: TxOutput[]) {
  const groups = new Map<string, { ins: asset.AssetInput[]; outs: asset.AssetOutput[] }>();
  const g = (id: string) => groups.get(id) ?? groups.set(id, { ins: [], outs: [] }).get(id)!;
  inputs.forEach((inp, vin) => {
    for (const a of inp.coin.assets ?? []) g(a.assetId).ins.push(asset.AssetInput.create(vin, BigInt(a.amount)));
  });
  outputs.forEach((out, vout) => {
    for (const a of out.assets ?? []) g(a.assetId).outs.push(asset.AssetOutput.create(vout, a.amount));
  });
  return groups.size
    ? asset.Packet.create(
      [...groups].map(([id, { ins, outs }]) =>
        asset.AssetGroup.create(asset.AssetId.fromString(id), null, ins, outs, [])
      ),
    )
    : undefined;
}

/** The ark tx and its checkpoints, with the asset packet and covenant witnesses in the extension
 * output, wallet inputs signed. */
export async function buildTx(env: Env, inputs: TxInput[], outputs: TxOutput[]) {
  const packets: Parameters<typeof Extension.create>[0] = [];
  const assets = assetPacket(inputs, outputs);
  if (assets) packets.push(assets);
  const scripts = inputs.flatMap((inp, vin) =>
    inp.script ? [{ vin, script: inp.script, witness: RawWitness.encode(inp.witness ?? []) }] : []
  );
  if (scripts.length) packets.push(EmulatorPacket.create(scripts));
  const arkInputs: ArkTxInput[] = inputs.map(i => ({
    txid: i.coin.txid,
    vout: i.coin.vout,
    value: i.coin.value,
    tapTree: i.tapTree,
    tapLeafScript: i.tapLeafScript,
  }));
  const checkpoint = CSVMultisigTapscript.decode(unhex(env.info.checkpointTapscript));
  let { arkTx, checkpoints } = buildOffchainTx(arkInputs, [
    ...outputs.map(o => ({ script: o.script, amount: o.amount })),
    ...(packets.length ? [Extension.create(packets).txOut()] : []),
  ], checkpoint);
  for (const [vin, inp] of inputs.entries()) {
    if (!inp.signer) continue;
    arkTx = await inp.signer.sign(arkTx, [vin]);
    checkpoints[vin] = await inp.signer.sign(checkpoints[vin]!, [0]);
  }
  return { arkTx, checkpoints, prevTxids: inputs.map(i => i.coin.txid) };
}

/** Submits straight to arkd (it co-signs covenants itself) and finalizes when it did not already. */
export async function submit(env: Env, built: Awaited<ReturnType<typeof buildTx>>) {
  await attachPrevArkTxs(built.arkTx, built.prevTxids, env.indexer);
  const res = await env.ark.submitTx(b64(built.arkTx.toPSBT()), built.checkpoints.map(c => b64(c.toPSBT())));
  const matched = matchServerCheckpoints(res.signedCheckpointTxs, built.checkpoints, 'submitTx');
  const sigs = (t: Transaction) =>
    (t.getInput(0).tapScriptSig ?? []).map(([k, s]) => hex(k.pubKey) + hex(k.leafHash) + hex(s));
  const final = matched.every(({ server, local }) => {
    const have = new Set(sigs(server));
    return sigs(local).every(e => have.has(e));
  });
  if (!final) {
    await env.ark.finalizeTx(
      res.arkTxid,
      matched.map(({ server, local }) => b64(combineTapscriptSigs(local, server).toPSBT())),
    );
  }
  return res.arkTxid;
}

/** Asserts arkd refused `fn` by executing a covenant's Arkade Script on input `vin`. */
export async function refusedByCovenant(fn: () => Promise<unknown>, vin: number, reason?: RegExp) {
  let text = '';
  await assert.rejects(fn, e => {
    text = e instanceof Error ? e.message : String(e);
    return true;
  });
  assert.match(text, /failed to execute arkade script/, `refused, but not by covenant execution: ${text}`);
  assert.match(text, new RegExp(`input ${vin}\\b`), `refused on another input: ${text}`);
  if (reason) assert.match(text, reason, `refused for another reason: ${text}`);
  if (process.env.HARNESS_DEBUG) console.error(`refusal: ${text}`);
  return text;
}

/** A plain wallet's spendable coins, from arkd's indexer, as inputs it signs through its forfeit leaf. */
export async function walletInputs(
  env: Env,
  w: { wallet: Wallet; address: string; identity: SingleKey },
): Promise<TxInput[]> {
  const script = w.wallet.offchainTapscript;
  return (await coinsAt(env, w.address)).map(coin => ({
    coin,
    tapTree: script.encode(),
    tapLeafScript: script.forfeit(),
    signer: w.identity,
  }));
}
export const pkScriptOf = (address: string) => ArkAddress.decode(address).pkScript;
