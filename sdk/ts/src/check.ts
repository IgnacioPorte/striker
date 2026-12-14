// The taker's check (docs/api.md §5): before signing a settlement Striker proposes, prove from the
// transaction alone that it spends only the order's coins, through the order's leaf, under
// SIGHASH_DEFAULT/ALL, and that the taker's net result meets the order. Makers' covenants are
// not inspected: arkd executes them. Checkpoints are rebuilt here from the taker's own coins and
// the operator's checkpoint script (read from arkd, never from Striker) and signed as rebuilt.
import {
  asset,
  buildOffchainTx,
  CSVMultisigTapscript,
  Extension,
  type TapLeafScript,
  Transaction,
  type VirtualCoin,
} from '@arkade-os/sdk';
import { SigHash, TaprootControlBlock } from '@scure/btc-signer';
import { type AssetRef, BTC, type OrderBody } from './types.js';

/** One of the taker's coins as its wallet knows it: value and assets, tree and spend leaf. */
export interface TakerCoin {
  coin: Pick<VirtualCoin, 'txid' | 'vout' | 'value' | 'assets'>;
  tapTree: Uint8Array;
  leaf: TapLeafScript;
}

export class FillRefused extends Error {
  override name = 'FillRefused';
}

export interface CheckedFill {
  /** Indexes of the ark tx inputs the taker signs, and the checkpoint it rebuilt for each. */
  inputs: { index: number; checkpoint: Transaction }[];
  /** Net amounts: of the sold asset given up, of the bought asset received. */
  sold: bigint;
  received: bigint;
}

const hex = (b: Uint8Array) => Buffer.from(b).toString('hex');
const same = (a: Uint8Array, b: Uint8Array) => a.length === b.length && a.every((x, i) => x === b[i]);
const leafBytes = ([cb, script]: TapLeafScript) => {
  const c = TaprootControlBlock.encode(cb);
  const out = new Uint8Array(c.length + script.length);
  out.set(c);
  out.set(script, c.length);
  return out;
};

/** Per asset (`"btc"` for sats) balance change. */
class Balances extends Map<AssetRef, bigint> {
  add(asset: AssetRef, amount: bigint) {
    this.set(asset, (this.get(asset) ?? 0n) + amount);
  }
  of(asset: AssetRef) {
    return this.get(asset) ?? 0n;
  }
}

/**
 * Checks Striker's proposed `arkTx` for `order`; throws `FillRefused` unless the taker should sign.
 * `checkpointTapscript` is the operator's (hex, from arkd's `/v1/info`), `ownScripts` the
 * pkScripts of the order's payout and change addresses.
 */
export function checkFill(
  arkTx: Transaction,
  order: OrderBody,
  coins: TakerCoin[],
  checkpointTapscript: string,
  ownScripts: Uint8Array[],
): CheckedFill {
  const refuse = (why: string): never => {
    throw new FillRefused(why);
  };
  if (coins.length !== order.coins.length) refuse('coins do not match the order');
  for (const [i, c] of coins.entries()) {
    const o = order.coins[i]!;
    if (
      c.coin.txid !== o.txid || c.coin.vout !== o.vout || hex(c.tapTree) !== o.tapTree
      || hex(c.leaf[1].subarray(0, -1)) !== o.leaf
    ) refuse(`coin ${i} does not match the order`);
  }

  // Rebuild each coin's checkpoint exactly as arkd expects it (one output, the coin's value, at the
  // tree [operator unroll, the coin's leaf]).
  const unroll = CSVMultisigTapscript.decode(Uint8Array.from(Buffer.from(checkpointTapscript, 'hex')));
  const rebuilt = coins.map(c => {
    const { arkTx: probe, checkpoints } = buildOffchainTx(
      [{ txid: c.coin.txid, vout: c.coin.vout, value: c.coin.value, tapTree: c.tapTree, tapLeafScript: c.leaf }],
      [{ script: new Uint8Array([0x6a]), amount: 0n }],
      unroll,
    );
    const spend = probe.getInput(0);
    return {
      checkpoint: checkpoints[0]!,
      txid: hex(spend.txid!),
      witnessUtxo: spend.witnessUtxo!,
      leaf: leafBytes(spend.tapLeafScript![0]! as TapLeafScript),
    };
  });

  // Find the inputs that spend the taker's checkpoints; each must be signable only as intended.
  const inputs: CheckedFill['inputs'] = [];
  const used = new Set<number>();
  for (let i = 0; i < arkTx.inputsLength; i++) {
    const inp = arkTx.getInput(i);
    const k = rebuilt.findIndex(r => r.txid === hex(inp.txid!) && inp.index === 0);
    if (k < 0) continue;
    if (used.has(k)) refuse(`checkpoint of coin ${k} spent twice`);
    used.add(k);
    const r = rebuilt[k]!;
    const leaves = inp.tapLeafScript ?? [];
    if (leaves.length !== 1 || !same(leafBytes(leaves[0]! as TapLeafScript), r.leaf)) {
      refuse(`input ${i}: not spent through the order's leaf`);
    }
    if (
      !inp.witnessUtxo || inp.witnessUtxo.amount !== r.witnessUtxo.amount
      || !same(inp.witnessUtxo.script, r.witnessUtxo.script)
    ) refuse(`input ${i}: prevout is not the checkpoint`);
    if (inp.sighashType !== undefined && inp.sighashType !== SigHash.DEFAULT && inp.sighashType !== SigHash.ALL) {
      refuse(`input ${i}: sighash ${inp.sighashType} would let the transaction change after signing`);
    }
    inputs.push({ index: i, checkpoint: r.checkpoint });
  }
  if (inputs.length === 0) refuse("the transaction spends none of the order's coins");

  // Net result over the taker's own outputs, sats and assets, minus the coins it spends.
  const net = new Balances();
  for (const k of used) {
    const c = coins[k]!.coin;
    net.add(BTC, -BigInt(c.value));
    for (const a of c.assets ?? []) net.add(a.assetId, -BigInt(a.amount));
  }
  const mine = new Set<number>();
  for (let v = 0; v < arkTx.outputsLength; v++) {
    const out = arkTx.getOutput(v);
    if (out.script && ownScripts.some(s => same(s, out.script!))) {
      mine.add(v);
      net.add(BTC, out.amount ?? 0n);
    }
  }
  let packet: asset.Packet | null = null;
  try {
    packet = Extension.fromTx(arkTx).getAssetPacket();
  } catch {
    // No extension output: no asset moves.
  }
  for (const g of packet?.groups ?? []) {
    if (!g.assetId) continue; // a fresh issuance is not something the taker gives up
    for (const o of g.outputs) if (mine.has(o.vout)) net.add(g.assetId.toString(), o.amount);
  }

  const sell = order.sell, buy = sell === order.market.base ? order.market.quote : order.market.base;
  if (sell !== order.market.base && sell !== order.market.quote) refuse('order sells an asset outside its market');
  const sold = -net.of(sell), received = net.of(buy);
  for (const [asset, delta] of net) {
    if (asset !== sell && delta < 0n) refuse(`loses ${-delta} of ${asset}, which the order does not sell`);
  }
  const value = BigInt(order.amount.value), minFill = BigInt(order.minFill);
  if (order.amount.exact === 'in') {
    if (sold > value) refuse(`sells ${sold}, more than the order's ${value}`);
    if (sold < minFill) refuse(`sells ${sold}, below the order's minimum ${minFill}`);
  } else {
    if (received > value) refuse(`buys ${received}, more than the order's ${value}`);
    if (received < minFill) refuse(`buys ${received}, below the order's minimum ${minFill}`);
  }
  if (sold <= 0n) refuse('sells nothing');
  if (received * BigInt(order.limit.den) < sold * BigInt(order.limit.num)) {
    refuse(`receives ${received} for ${sold}: below the limit ${order.limit.num}/${order.limit.den}`);
  }
  return { inputs, sold, received };
}

/** Signs a checked fill: the taker's ark tx inputs and its rebuilt checkpoints. */
export async function signFill(
  arkTx: Transaction,
  checked: CheckedFill,
  signer: { sign(tx: Transaction, inputIndexes?: number[]): Promise<Transaction> },
) {
  const signedArk = await signer.sign(arkTx, checked.inputs.map(i => i.index));
  const checkpoints: Record<string, Transaction> = {};
  for (const i of checked.inputs) checkpoints[i.index] = await signer.sign(i.checkpoint, [0]);
  return { arkTx: signedArk, checkpoints };
}
