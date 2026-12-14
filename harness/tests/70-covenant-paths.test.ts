// The offer covenant's other spend paths on arkd, at the contract level (no SUT): the harness holds
// the maker's key, rests liquidity at the offer address itself and plays the taker, honest or not.
//
//   sellBtc  the maker sells sats for the asset. Not a mirror of buyBtc: the introspection
//            arguments come in the other order, and a pure-sats offer holds none of the asset, so
//            the fill relies on the asset lookup on the maker's input reading 0.
//   buyBtc   with `sold × rate_num` far above 2^64: arkd's VM must compare the products exactly.
//   owner    the maker withdraws with arkd's co-signature.
// The exit leaf needs an L1 unroll and the CSV delay in wall-clock time: harness/slow/.
import { SingleKey, type VirtualCoin } from '@arkade-os/sdk';
import { schnorr, secp256k1 } from '@noble/curves/secp256k1.js';
import assert from 'node:assert/strict';
import { after, before, test } from 'node:test';
import {
  BUY_BTC,
  type OfferContract,
  offerContract,
  type Quote,
  SELL_BTC,
  type Side,
  signQuote,
} from '../../contracts/offer.js';
import {
  assetOf,
  coinsAt,
  connect,
  disposeWallets,
  type Env,
  faucet,
  freshSecret,
  harnessWallet,
  holdings,
  issueAsset,
  unhex,
  waitFor,
} from '../env.js';
import { buildTx, pkScriptOf, refusedByCovenant, submit, type TxInput, type TxOutput, walletInputs } from '../tx.js';

const UNIT = 100_000_000n;
const now = () => BigInt(Math.floor(Date.now() / 1000));
/** What the maker must receive for `sold` at num/den, rounded in its favour. */
const owed = (sold: bigint, r: { num: bigint; den: bigint }) => (sold * r.num + r.den - 1n) / r.den;

// sellBtc: 100 000.3 USD/BTC, i.e. 100 000.3 units (8 decimals) per sat; den > 1 so rounding counts.
const BTC_PRICE = { num: 1_000_003n, den: 10n };
const BTC_OFFER_SATS = 200_000n;
// buyBtc with products of ~2^76: 10 USD for 10 000 sats. Wrapped to 64 bits, the product for a fill
// one sat short would compare as enough (checked below), so only exact big-integer products refuse it.
const BIG_PRICE = { num: 90_000_000_000_000n, den: 9_000_000_000_000_012_345n };
const BIG_SOLD = 10n * UNIT;

let env: Env, usd: Awaited<ReturnType<typeof issueAsset>>;
let taker: Awaited<ReturnType<typeof harnessWallet>>;
const makerSecret = freshSecret();
const maker = schnorr.getPublicKey(makerSecret);
const strikerKey = secp256k1.getPublicKey(freshSecret(), true);
let btcOffer: OfferContract, usdOffer: OfferContract;

/** Each fill check fails at its own `OP_VERIFY` in the compiled script (offer.json): pinned, so a
 * refusal at another check can't pass for this one. sellBtc and buyBtc differ only near the end. */
const verifyAt = (position: number) => new RegExp(`OP_VERIFY position=${position}: OP_VERIFY failed`);
const CHECK = { expiry: 167, floor: 192, minFill: 209, price: { [SELL_BTC]: 241, [BUY_BTC]: 239 } };

const operatorKey = () => unhex(env.info.signerPubkey).slice(-32);
const offerAt = (epoch: bigint) =>
  offerContract(
    { maker, epoch, asset: usd.assetId, striker: strikerKey, renewWindow: 86_400n, maxFee: 0n },
    { key: operatorKey(), exitDelaySeconds: BigInt(env.info.unilateralExitDelay) },
  );
const addressOf = (o: OfferContract) => o.address('tark', operatorKey());

before(async () => {
  env = await connect();
  usd = await issueAsset(env);
  // Two offers of one maker (two epochs): one rests sats only, one rests the asset.
  btcOffer = offerAt(0n);
  usdOffer = offerAt(1n);
  taker = await harnessWallet(env, freshSecret());
  faucet(addressOf(btcOffer), BTC_OFFER_SATS);
  faucet(taker.address, 100_000);
  await usd.send(taker.address, 1_000n * UNIT, 5_000);
  await usd.send(addressOf(usdOffer), 100n * UNIT, 5_000);
  await waitFor(
    async () => (await holdings(env, addressOf(btcOffer), usd.assetId)).sats >= BTC_OFFER_SATS || undefined,
    'btc offer',
  );
  await waitFor(
    async () => (await holdings(env, addressOf(usdOffer), usd.assetId)).asset >= 100n * UNIT || undefined,
    'usd offer',
  );
  await waitFor(async () => {
    const h = await holdings(env, taker.address, usd.assetId);
    return h.asset >= 1_000n * UNIT && h.sats >= 105_000n || undefined;
  }, 'taker funding');
});
after(disposeWallets);

/** The offer's largest coin by what it sells: sats for sellBtc, units for buyBtc. */
async function offerCoin(o: OfferContract, side: Side) {
  const size = (c: VirtualCoin) => side === SELL_BTC ? BigInt(c.value) : assetOf(c, usd.assetId);
  return waitFor(
    async () => (await coinsAt(env, addressOf(o))).sort((a, b) => Number(size(b) - size(a)))[0],
    'offer coin',
  );
}
/** The taker's coin that pays: the one with the most units (sellBtc), or a sats-only one (buyBtc). */
async function takerCoin(side: Side, min: bigint) {
  const coins = await walletInputs(env, taker);
  const units = (i: TxInput) => assetOf(i.coin as VirtualCoin, usd.assetId);
  const coin = side === SELL_BTC
    ? coins.sort((a, b) => Number(units(b) - units(a)))[0]
    : coins.filter(i => !i.coin.assets?.length && BigInt(i.coin.value) >= min)
      .sort((a, b) => a.coin.value - b.coin.value)[0];
  assert.ok(coin && (side === BUY_BTC || units(coin) >= min), `taker has no coin paying ${min}`);
  return coin;
}

const quoteFor = (side: Side, price: { num: bigint; den: bigint }, q: Partial<Quote> = {}): Quote => ({
  side,
  rateNum: price.num,
  rateDen: price.den,
  floor: 0n,
  minFill: 1n,
  expiry: now() + 600n,
  ...q,
});
/** The covenant input spending `coin` through the fill leaf of `side`, with a maker quote. */
function fillInput(o: OfferContract, coin: VirtualCoin, side: Side, quote: Quote, signedFor: Side = side): TxInput {
  const signed = signQuote(o, { ...quote, side: signedFor }, makerSecret);
  return {
    coin,
    tapTree: o.tree.encode(),
    tapLeafScript: o.leaf(o.leaves.fill[side]),
    script: o.fill[side],
    witness: o.fillWitness(side, signed.message, signed.signature),
  };
}

interface Fill {
  /** What the taker takes from the maker (sats for sellBtc, units for buyBtc) and pays for it. */
  sold: bigint;
  paid: bigint;
  quote: Quote;
  /** The side whose tag the maker signed (default: the quote's). */
  signedFor?: Side;
  /** Where the maker's change goes (default: the offer itself). */
  changeScript?: Uint8Array;
  /** Swap the outputs, so the maker's change is not at the maker input's index. */
  swapOutputs?: boolean;
}
/** Input 0 the offer, input 1 the taker; output 0 the maker's change, output 1 the taker. */
async function fill(o: OfferContract, f: Fill) {
  const side = f.quote.side;
  const coin = await offerCoin(o, side), t = await takerCoin(side, f.paid + 1_000n);
  const makerSats = BigInt(coin.value), makerUnits = assetOf(coin, usd.assetId);
  const takerSats = BigInt(t.coin.value), takerUnits = assetOf(t.coin as VirtualCoin, usd.assetId);
  const units = (n: bigint) => n > 0n ? [{ assetId: usd.assetId, amount: n }] : [];
  const btc = side === SELL_BTC;
  const outputs: TxOutput[] = [
    {
      script: f.changeScript ?? o.tree.pkScript,
      amount: btc ? makerSats - f.sold : makerSats + f.paid,
      assets: units(btc ? makerUnits + f.paid : makerUnits - f.sold),
    },
    {
      script: pkScriptOf(taker.address),
      amount: btc ? takerSats + f.sold : takerSats - f.paid,
      assets: units(btc ? takerUnits - f.paid : takerUnits + f.sold),
    },
  ];
  if (f.swapOutputs) outputs.reverse();
  return {
    coin,
    built: await buildTx(env, [fillInput(o, coin, side, f.quote, f.signedFor), t], outputs),
  };
}
async function changeOf(o: OfferContract, txid: string) {
  return waitFor(async () => (await coinsAt(env, addressOf(o))).find(c => c.txid === txid), 'maker change');
}

// ---------------------------------------------------------------- sellBtc

test('sellBtc: a pure-sats offer (zero units of the asset) is filled at the maker price', {
  timeout: 120_000,
}, async () => {
  const sold = 10_000n, paid = owed(sold, BTC_PRICE);
  const { coin, built } = await fill(btcOffer, { sold, paid, quote: quoteFor(SELL_BTC, BTC_PRICE) });
  assert.equal(assetOf(coin, usd.assetId), 0n, 'the maker holds none of the asset');
  const change = await changeOf(btcOffer, await submit(env, built));
  assert.equal(BigInt(coin.value) - BigInt(change.value), sold);
  assert.equal(assetOf(change, usd.assetId), paid);
});

test('sellBtc: a second fill on change that already holds the asset settles', { timeout: 120_000 }, async () => {
  const sold = 5_000n, paid = owed(sold, BTC_PRICE);
  const { coin, built } = await fill(btcOffer, { sold, paid, quote: quoteFor(SELL_BTC, BTC_PRICE) });
  assert.ok(assetOf(coin, usd.assetId) > 0n, 'the maker already holds some of the asset');
  const change = await changeOf(btcOffer, await submit(env, built));
  assert.equal(BigInt(coin.value) - BigInt(change.value), sold);
  assert.equal(assetOf(change, usd.assetId) - assetOf(coin, usd.assetId), paid);
});

test('sellBtc: paying the maker one unit less than its price is refused', async () => {
  const sold = 10_000n;
  await refusedByCovenant(
    async () =>
      submit(
        env,
        (await fill(btcOffer, { sold, paid: owed(sold, BTC_PRICE) - 1n, quote: quoteFor(SELL_BTC, BTC_PRICE) })).built,
      ),
    0,
    verifyAt(CHECK.price[SELL_BTC]),
  );
});
test('sellBtc: a fill below min_fill is refused', async () => {
  const sold = 10_000n;
  await refusedByCovenant(
    async () =>
      submit(
        env,
        (await fill(btcOffer, {
          sold,
          paid: owed(sold, BTC_PRICE),
          quote: quoteFor(SELL_BTC, BTC_PRICE, { minFill: sold + 1n }),
        })).built,
      ),
    0,
    verifyAt(CHECK.minFill),
  );
});
test('sellBtc: a fill that leaves less than the floor is refused', async () => {
  const sold = 10_000n, left = BigInt((await offerCoin(btcOffer, SELL_BTC)).value) - sold;
  await refusedByCovenant(
    async () =>
      submit(
        env,
        (await fill(btcOffer, {
          sold,
          paid: owed(sold, BTC_PRICE),
          quote: quoteFor(SELL_BTC, BTC_PRICE, { floor: left + 1n }),
        })).built,
      ),
    0,
    verifyAt(CHECK.floor),
  );
});
test('sellBtc: an expired quote is refused', async () => {
  const sold = 10_000n;
  await refusedByCovenant(
    async () =>
      submit(
        env,
        (await fill(btcOffer, {
          sold,
          paid: owed(sold, BTC_PRICE),
          quote: quoteFor(SELL_BTC, BTC_PRICE, { expiry: now() - 60n }),
        })).built,
      ),
    0,
    verifyAt(CHECK.expiry),
  );
});
test('sellBtc: a maker quote signed for the other side (buyBtc) is refused', async () => {
  const sold = 10_000n;
  await refusedByCovenant(
    async () =>
      submit(
        env,
        (await fill(btcOffer, {
          sold,
          paid: owed(sold, BTC_PRICE),
          quote: quoteFor(SELL_BTC, BTC_PRICE),
          signedFor: BUY_BTC,
        })).built,
      ),
    0,
    /OP_CHECKSIGFROMSTACK.*signature verification failed/,
  );
});
test("sellBtc: sending the maker's change anywhere but the offer is refused", async () => {
  const sold = 10_000n;
  await refusedByCovenant(
    async () =>
      submit(
        env,
        (await fill(btcOffer, {
          sold,
          paid: owed(sold, BTC_PRICE),
          quote: quoteFor(SELL_BTC, BTC_PRICE),
          changeScript: pkScriptOf(taker.address),
        })).built,
      ),
    0,
    /OP_TUNNEL.*does not preserve source script/,
  );
});
test("sellBtc: the maker's change at another output index than its input is refused", async () => {
  const sold = 10_000n;
  await refusedByCovenant(
    async () =>
      submit(
        env,
        (await fill(btcOffer, {
          sold,
          paid: owed(sold, BTC_PRICE),
          quote: quoteFor(SELL_BTC, BTC_PRICE),
          swapOutputs: true,
        })).built,
      ),
    0,
    /OP_TUNNEL.*does not preserve source script/,
  );
});

test('sellBtc: two coins of one offer cannot both count one change output (index pairing)', {
  timeout: 120_000,
}, async () => {
  // A second sats-only coin at the offer. Output 0 is a valid change for coin 1; the taker takes
  // coin 2 whole at output 1. Input 1 must look at output 1, the taker's.
  const SECOND = 20_000n;
  faucet(addressOf(btcOffer), SECOND);
  const second = await waitFor(
    async () => (await coinsAt(env, addressOf(btcOffer))).find(c => BigInt(c.value) === SECOND),
    'second offer coin',
  );
  const first = await offerCoin(btcOffer, SELL_BTC);
  assert.notEqual(first.txid + first.vout, second.txid + second.vout);
  const t = await takerCoin(SELL_BTC, 10n * UNIT);
  const sold = 10_000n, paid = owed(sold, BTC_PRICE), quote = quoteFor(SELL_BTC, BTC_PRICE);
  const built = await buildTx(
    env,
    [fillInput(btcOffer, first, SELL_BTC, quote), fillInput(btcOffer, second, SELL_BTC, quote), t],
    [
      {
        script: btcOffer.tree.pkScript,
        amount: BigInt(first.value) - sold,
        assets: [{ assetId: usd.assetId, amount: assetOf(first, usd.assetId) + paid }],
      },
      {
        script: pkScriptOf(taker.address),
        amount: BigInt(t.coin.value) + sold + SECOND,
        assets: [{ assetId: usd.assetId, amount: assetOf(t.coin as VirtualCoin, usd.assetId) - paid }],
      },
    ],
  );
  // Input 1 reads output 1 as its change: "sold" comes out negative, below min_fill.
  await refusedByCovenant(async () => submit(env, built), 1, verifyAt(CHECK.minFill));
});

// ---------------------------------------------------------------- arithmetic beyond 64 bits

test('buyBtc: products beyond 2^64 are compared exactly (one sat short refused, exact settles)', {
  timeout: 120_000,
}, async () => {
  const paid = owed(BIG_SOLD, BIG_PRICE);
  assert.equal(paid, 10_000n);
  const product = BIG_SOLD * BIG_PRICE.num;
  assert.ok(product > 1n << 64n, 'sold × rate_num exceeds 2^64');
  assert.ok((paid - 1n) * BIG_PRICE.den < product, 'one sat short is short');
  // Under 64-bit wrap-around the short fill would pass: this test tells the two semantics apart.
  const wrap = (x: bigint) => BigInt.asIntN(64, x);
  assert.ok(wrap((paid - 1n) * BIG_PRICE.den) >= wrap(product), 'wrapped products would accept the short fill');

  const quote = quoteFor(BUY_BTC, BIG_PRICE);
  await refusedByCovenant(
    async () => submit(env, (await fill(usdOffer, { sold: BIG_SOLD, paid: paid - 1n, quote })).built),
    0,
    verifyAt(CHECK.price[BUY_BTC]),
  );
  const { coin, built } = await fill(usdOffer, { sold: BIG_SOLD, paid, quote });
  const change = await changeOf(usdOffer, await submit(env, built));
  assert.equal(assetOf(coin, usd.assetId) - assetOf(change, usd.assetId), BIG_SOLD);
  assert.equal(BigInt(change.value) - BigInt(coin.value), paid);
});

// ---------------------------------------------------------------- owner

test('owner: the maker withdraws the offer with arkd co-signing; not without its signature', {
  timeout: 120_000,
}, async () => {
  const wallet = await harnessWallet(env, freshSecret());
  const coin = await offerCoin(usdOffer, BUY_BTC);
  const units = assetOf(coin, usd.assetId);
  assert.ok(units > 0n);
  const withdraw = (signer?: SingleKey) =>
    buildTx(
      env,
      [{ coin, tapTree: usdOffer.tree.encode(), tapLeafScript: usdOffer.leaf('owner'), signer }],
      [{
        script: pkScriptOf(wallet.address),
        amount: BigInt(coin.value),
        assets: [{ assetId: usd.assetId, amount: units }],
      }],
    );
  await assert.rejects(async () => submit(env, await withdraw()), (e: Error) => {
    if (process.env.HARNESS_DEBUG) console.error(`refusal: ${e.message}`);
    return /missing tapscript spend sig in ark tx input 0/.test(e.message);
  }, 'the owner leaf needs the maker');
  const txid = await submit(env, await withdraw(SingleKey.fromPrivateKey(makerSecret)));
  const got = await waitFor(
    async () => (await coinsAt(env, wallet.address)).find(c => c.txid === txid),
    'withdrawn coin',
  );
  assert.equal(got.value, coin.value);
  assert.equal(assetOf(got, usd.assetId), units);
  assert.ok(
    !(await coinsAt(env, addressOf(usdOffer))).some(c => c.txid === coin.txid && c.vout === coin.vout),
    'offer coin spent',
  );
});
