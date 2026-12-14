// Offline: the taker's check against hand-built settlements. An honest fill passes; each way a
// malicious Striker could cheat the taker is refused before anything is signed.
import {
  asset,
  buildOffchainTx,
  CSVMultisigTapscript,
  Extension,
  MultisigTapscript,
  SingleKey,
  type TapLeafScript,
  Transaction,
  VtxoScript,
} from '@arkade-os/sdk';
import { schnorr } from '@noble/curves/secp256k1.js';
import { SigHash } from '@scure/btc-signer';
import assert from 'node:assert/strict';
import { randomBytes } from 'node:crypto';
import { test } from 'node:test';
import { checkFill, FillRefused, signFill, type TakerCoin } from '../src/check.js';
import { BTC, type OrderBody } from '../src/types.js';

const hex = (b: Uint8Array) => Buffer.from(b).toString('hex');
const key = () => {
  const secret = new Uint8Array(randomBytes(32));
  return { secret, pub: schnorr.getPublicKey(secret) };
};
const operator = key(), taker = key(), maker = key(), striker = key();
const unroll = CSVMultisigTapscript.encode({ timelock: { type: 'blocks', value: 144n }, pubkeys: [operator.pub] });
const CHECKPOINT = hex(unroll.script);

/** A plain wallet: [owner, operator] forfeit leaf plus an exit leaf. */
function wallet(owner: Uint8Array) {
  const forfeit = MultisigTapscript.encode({ pubkeys: [owner, operator.pub] }).script;
  const exit = CSVMultisigTapscript.encode({ timelock: { type: 'seconds', value: 1536n }, pubkeys: [owner] }).script;
  const tree = new VtxoScript([forfeit, exit]);
  return { tree, forfeit: tree.findLeaf(hex(forfeit)), exit: tree.findLeaf(hex(exit)), pkScript: tree.pkScript };
}
const takerWallet = wallet(taker.pub), payout = wallet(taker.pub), makerWallet = wallet(maker.pub);
const strikerWallet = wallet(striker.pub);
const USD = hex(randomBytes(32)) + '0000', OTHER = hex(randomBytes(32)) + '0000';
const txid = () => hex(randomBytes(32));

const UNITS_PER_SAT = 100_000n; // 100 000 USD/BTC at 8 decimals
const SELL = 50_000n, FEE = 50n, DUST = 330n, COIN = 60_000n;

interface Scenario {
  /** Units the taker receives; sats to its change; where its payout goes. */
  units?: bigint;
  change?: bigint;
  payoutScript?: Uint8Array;
  /** Assets on the taker's coin besides sats, and whether Striker returns them. */
  coinAssets?: { assetId: string; amount: bigint }[];
  returnOther?: boolean;
  takerLeaf?: TapLeafScript;
}

function scenario(s: Scenario = {}) {
  const units = s.units ?? (SELL - FEE) * UNITS_PER_SAT;
  const takerCoin = { txid: txid(), vout: 0, value: Number(COIN), assets: s.coinAssets ?? [] };
  const makerCoin = { txid: txid(), vout: 1, value: 100_000 };
  const coins: TakerCoin[] = [{ coin: takerCoin, tapTree: takerWallet.tree.encode(), leaf: takerWallet.forfeit }];
  const order: OrderBody = {
    market: { base: BTC, quote: USD },
    sell: BTC,
    amount: { exact: 'in', value: String(SELL) },
    limit: { num: '99000', den: '1' },
    minFill: String(SELL),
    coins: [{
      txid: takerCoin.txid,
      vout: 0,
      tapTree: hex(takerWallet.tree.encode()),
      leaf: hex(takerWallet.forfeit[1].subarray(0, -1)),
    }],
    payout: 'tark1payout',
    change: 'tark1change',
    ttlMs: 10_000,
    key: hex(taker.pub),
    nonce: hex(randomBytes(16)),
  };
  // Inputs: 0 the maker's offer, 1 the taker. Outputs: 0 maker change, 1 taker payout (dust +
  // units), 2 taker change, 3 Striker's fee, 4 the extension.
  const outs = [
    { script: makerWallet.pkScript, amount: 100_000n + SELL - FEE },
    { script: s.payoutScript ?? payout.pkScript, amount: DUST },
    { script: takerWallet.pkScript, amount: s.change ?? COIN - SELL - DUST },
    { script: strikerWallet.pkScript, amount: FEE },
  ];
  const otherBack = s.returnOther ?? true;
  const groups = [
    asset.AssetGroup.create(
      asset.AssetId.fromString(USD),
      null,
      [asset.AssetInput.create(0, 1_000_000_000_000n)],
      [asset.AssetOutput.create(0, 1_000_000_000_000n - units), asset.AssetOutput.create(1, units)],
      [],
    ),
    ...(s.coinAssets ?? []).map(a =>
      asset.AssetGroup.create(
        asset.AssetId.fromString(a.assetId),
        null,
        [asset.AssetInput.create(1, a.amount)],
        [asset.AssetOutput.create(otherBack ? 2 : 3, a.amount)],
        [],
      )
    ),
  ];
  const { arkTx } = buildOffchainTx(
    [
      { ...makerCoin, tapTree: makerWallet.tree.encode(), tapLeafScript: makerWallet.forfeit },
      { ...takerCoin, tapTree: takerWallet.tree.encode(), tapLeafScript: s.takerLeaf ?? takerWallet.forfeit },
    ],
    [...outs, Extension.create([asset.Packet.create(groups)]).txOut()],
    unroll,
  );
  return { arkTx, order, coins, own: [payout.pkScript, takerWallet.pkScript] };
}

const check = (x: ReturnType<typeof scenario>) => checkFill(x.arkTx, x.order, x.coins, CHECKPOINT, x.own);
const refused = (x: ReturnType<typeof scenario>, reason: RegExp) =>
  assert.throws(() => check(x), (e: unknown) => e instanceof FillRefused && reason.test(e.message));

test('an honest fill passes: the taker signs its input and checkpoint only', async () => {
  const x = scenario();
  const c = check(x);
  assert.deepEqual(c.inputs.map(i => i.index), [1]);
  assert.equal(c.sold, SELL);
  assert.equal(c.received, (SELL - FEE) * UNITS_PER_SAT);
  const signed = await signFill(x.arkTx, c, SingleKey.fromPrivateKey(taker.secret));
  assert.ok(signed.arkTx.getInput(1).tapScriptSig?.length, 'taker input signed');
  assert.ok(!signed.arkTx.getInput(0).tapScriptSig?.length, 'maker input untouched');
  assert.ok(signed.checkpoints[1]!.getInput(0).tapScriptSig?.length, 'checkpoint signed');
});

test('exactly at the limit passes; one unit below is refused', () => {
  check(scenario({ units: SELL * 99_000n }));
  refused(scenario({ units: SELL * 99_000n - 1n }), /below the limit/);
});

test('a fill that sells more than the order is refused', () => {
  refused(scenario({ change: COIN - SELL - DUST - 1n }), /more than the order/);
});

test('a payout sent anywhere but the taker is refused', () => {
  // The taker's dust goes too, so it also sells more than ordered.
  refused(scenario({ payoutScript: strikerWallet.pkScript }), /more than the order|below the limit/);
});

test("another asset on the taker's coin must come back", () => {
  const other = [{ assetId: OTHER, amount: 7n }];
  check(scenario({ coinAssets: other }));
  refused(scenario({ coinAssets: other, returnOther: false }), /loses 7 of/);
});

test('a sighash that lets the transaction change after signing is refused', () => {
  for (const sighash of [SigHash.NONE, SigHash.SINGLE, SigHash.ALL_ANYONECANPAY]) {
    const x = scenario();
    x.arkTx.updateInput(1, { sighashType: sighash });
    refused(x, /sighash/);
  }
});

test('an input spent through another leaf is refused', () => {
  // The taker's exit leaf: the checkpoint Striker built is not the one the order allows.
  // (Swapping the leaf on a correct checkpoint input is already refused by the PSBT layer:
  // the leaf does not commit to the checkpoint's output key.)
  refused(scenario({ takerLeaf: takerWallet.exit }), /spends none of the order's coins/);
});

test('coins that differ from the order are refused', () => {
  const x = scenario();
  x.order.coins[0]!.vout = 3;
  refused(x, /does not match the order/);
});

test("a transaction without the taker's coins is refused", () => {
  const x = scenario();
  x.coins[0]!.coin = { ...x.coins[0]!.coin };
  const y = scenario();
  refused({ ...y, arkTx: x.arkTx, order: y.order, coins: y.coins }, /spends none/);
});

test('exact-out bounds what the taker buys', () => {
  const x = scenario();
  const want = (SELL - FEE) * UNITS_PER_SAT;
  x.order.amount = { exact: 'out', value: String(want) };
  x.order.minFill = String(want);
  check(x);
  x.order.amount = { exact: 'out', value: String(want - 1n) };
  x.order.minFill = '1';
  refused(x, /more than the order/);
});

test('a decoded signed transaction round-trips through PSBT', () => {
  const x = scenario();
  const again = Transaction.fromPSBT(x.arkTx.toPSBT());
  assert.equal(check({ ...x, arkTx: again }).sold, SELL);
});
