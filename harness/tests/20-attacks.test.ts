// A malicious taker against a maker's resting offer. The harness generated the maker's key, so it
// signs genuine quotes as the maker: quotes are public in the book, so an attacker holding one is
// the realistic worst case. Every attack is one change away from an honest fill that succeeds, and
// must be refused by arkd itself, executing the offer covenant on the maker's input.
import { schnorr } from '@noble/curves/secp256k1.js';
import assert from 'node:assert/strict';
import { after, before, test } from 'node:test';
import { BUY_BTC, type OfferContract, offerContract, type Quote, signQuote } from '../../contracts/offer.js';
import {
  assetOf,
  coinsAt,
  connect,
  disposeWallets,
  type Env,
  faucet,
  freshSecret,
  harnessWallet,
  issueAsset,
  unhex,
  waitFor,
} from '../env.js';
import { launch, type Sut } from '../sut.js';
import { buildTx, pkScriptOf, refusedByCovenant, submit, type TxInput, type TxOutput, walletInputs } from '../tx.js';

const UNIT = 100_000_000n;
const PRICE = { num: 1n, den: 100_000n }; // 100 000 USD/BTC: 1 000 sats per USD
const owed = (units: bigint) => (units * PRICE.num + PRICE.den - 1n) / PRICE.den;
const now = () => BigInt(Math.floor(Date.now() / 1000));

let env: Env, sut: Sut, offer: OfferContract, makerSecret: Uint8Array;
let usd: Awaited<ReturnType<typeof issueAsset>>;
let attacker: Awaited<ReturnType<typeof harnessWallet>>;

before(async () => {
  env = await connect();
  usd = await issueAsset(env);
  sut = await launch(env, usd, [{ rate: PRICE, offerSats: 100_000n, offerUnits: 1_000n * UNIT }], {
    feeAddress: (await harnessWallet(env, freshSecret())).address,
  });
  const m = sut.makers[0]!;
  makerSecret = unhex(m.secretHex);
  offer = offerContract(
    {
      maker: unhex(m.pubkey),
      epoch: BigInt(m.epoch),
      asset: usd.assetId,
      striker: unhex(m.striker),
      renewWindow: BigInt(m.renewWindow),
      maxFee: BigInt(m.maxFee),
    },
    { key: unhex(env.info.signerPubkey).slice(-32), exitDelaySeconds: BigInt(env.info.unilateralExitDelay) },
  );
  attacker = await harnessWallet(env, freshSecret());
  faucet(attacker.address, 200_000);
  await waitFor(async () => (await coinsAt(env, attacker.address)).length > 0 || undefined, 'attacker funding');
});
after(async () => {
  await sut?.stop();
  await disposeWallets();
});

/** The maker's current offer coin (the one carrying the asset). */
async function offerCoin() {
  return waitFor(async () =>
    (await coinsAt(env, sut.makers[0]!.offerAddress)).filter(c => assetOf(c, usd.assetId) > 0n)
      .sort((a, b) => Number(assetOf(b, usd.assetId) - assetOf(a, usd.assetId)))[0], 'offer coin');
}
async function takerCoin(min: bigint) {
  const coins = await walletInputs(env, attacker);
  const coin = coins.filter(i => BigInt(i.coin.value) >= min).sort((a, b) => a.coin.value - b.coin.value)[0];
  assert.ok(coin, `attacker has no coin of ${min} sats`);
  return coin;
}

interface Fill {
  /** Units of the asset the taker takes from the maker, and sats it pays. */
  sold?: bigint;
  paid?: bigint;
  quote?: Partial<Quote>;
  /** Who signs the quote, and for which epoch (default: the maker, the offer's epoch). */
  signer?: Uint8Array;
  epoch?: bigint;
  /** Where the maker's change goes (default: the offer itself). */
  changeScript?: Uint8Array;
}
/** A taker buying the asset from the offer: input 0 the offer (buyBtc), input 1 the taker's coin;
 * output 0 the maker's change, output 1 the taker. */
async function fill(f: Fill = {}) {
  const sold = f.sold ?? 10n * UNIT, paid = f.paid ?? owed(sold);
  const quote: Quote = {
    side: BUY_BTC,
    rateNum: PRICE.num,
    rateDen: PRICE.den,
    floor: 0n,
    minFill: 1n,
    expiry: now() + 600n,
    ...f.quote,
  };
  const signed = signQuote({ ...offer, epoch: f.epoch ?? offer.epoch }, quote, f.signer ?? makerSecret);
  const maker = await offerCoin(), taker = await takerCoin(paid + 2_000n);
  const makerUnits = assetOf(maker as any, usd.assetId);
  const inputs: TxInput[] = [
    {
      coin: maker,
      tapTree: offer.tree.encode(),
      tapLeafScript: offer.leaf('buyBtc'),
      script: offer.fill[BUY_BTC],
      witness: offer.fillWitness(BUY_BTC, signed.message, signed.signature),
    },
    taker,
  ];
  const outputs: TxOutput[] = [
    {
      script: f.changeScript ?? offer.tree.pkScript,
      amount: BigInt(maker.value) + paid,
      assets: [{ assetId: usd.assetId, amount: makerUnits - sold }],
    },
    {
      script: pkScriptOf(attacker.address),
      amount: BigInt(taker.coin.value) - paid,
      assets: [{ assetId: usd.assetId, amount: sold }],
    },
  ];
  return buildTx(env, inputs, outputs);
}

test('the maker rests its liquidity in the shared offer contract', () => {
  assert.equal(
    sut.makers[0]!.offerAddress,
    offer.address('tark', unhex(env.info.signerPubkey).slice(-32)),
    'offerAddress is contracts/offer.ark for the reported maker key, epoch and asset',
  );
});

test("control: an honest fill at the maker's price settles", { timeout: 120_000 }, async () => {
  const before = await offerCoin();
  const txid = await submit(env, await fill());
  const change = await waitFor(
    async () => (await coinsAt(env, sut.makers[0]!.offerAddress)).find(c => c.txid === txid),
    'maker change',
  );
  assert.equal(assetOf(before, usd.assetId) - assetOf(change, usd.assetId), 10n * UNIT);
  assert.equal(BigInt(change.value) - BigInt(before.value), owed(10n * UNIT));
});

test('paying the maker one sat less than its price is refused', async () => {
  await refusedByCovenant(async () => submit(env, await fill({ paid: owed(10n * UNIT) - 1n })), 0);
});
test('a quote signed by someone other than the maker is refused', async () => {
  await refusedByCovenant(
    async () => submit(env, await fill({ signer: freshSecret() })),
    0,
    /OP_CHECKSIGFROMSTACK.*signature verification failed/,
  );
});
test("a maker's quote for another epoch is refused (epoch bump cancels quotes)", async () => {
  await refusedByCovenant(
    async () => submit(env, await fill({ epoch: offer.epoch + 1n })),
    0,
    /OP_CHECKSIGFROMSTACK.*signature verification failed/,
  );
});
test('an expired quote is refused', async () => {
  await refusedByCovenant(async () => submit(env, await fill({ quote: { expiry: now() - 60n } })), 0);
});
test("a fill below the quote's min_fill is refused", async () => {
  await refusedByCovenant(async () => submit(env, await fill({ quote: { minFill: 20n * UNIT } })), 0);
});
test("a fill that leaves less than the quote's floor is refused", async () => {
  const left = assetOf(await offerCoin(), usd.assetId);
  await refusedByCovenant(async () => submit(env, await fill({ quote: { floor: left - 5n * UNIT } })), 0);
});
test("sending the maker's change anywhere but the offer is refused", async () => {
  await refusedByCovenant(
    async () => submit(env, await fill({ changeScript: pkScriptOf(attacker.address) })),
    0,
    /OP_TUNNEL.*does not preserve source script/,
  );
});

test('two coins of one offer cannot both count one change output (index pairing)', { timeout: 120_000 }, async () => {
  // A second coin at the same offer: same script, so the same fill checks. Output 0 is a valid
  // change for coin 1; the taker takes coin 2 whole at output 1. Input 1 must look at output 1.
  await usd.send(sut.makers[0]!.offerAddress, 20n * UNIT, 2_000);
  const second = await waitFor(async () =>
    (await coinsAt(env, sut.makers[0]!.offerAddress))
      .find(c => assetOf(c, usd.assetId) === 20n * UNIT), 'second offer coin');
  const quote: Quote = {
    side: BUY_BTC,
    rateNum: PRICE.num,
    rateDen: PRICE.den,
    floor: 0n,
    minFill: 1n,
    expiry: now() + 600n,
  };
  const signed = signQuote(offer, quote, makerSecret);
  const first = await offerCoin(), taker = await takerCoin(owed(10n * UNIT) + 2_000n);
  const covenant = (coin: typeof first): TxInput => ({
    coin,
    tapTree: offer.tree.encode(),
    tapLeafScript: offer.leaf('buyBtc'),
    script: offer.fill[BUY_BTC],
    witness: offer.fillWitness(BUY_BTC, signed.message, signed.signature),
  });
  const sold = 10n * UNIT, paid = owed(sold);
  const built = await buildTx(
    env,
    [covenant(first), covenant(second), taker],
    [
      {
        script: offer.tree.pkScript,
        amount: BigInt(first.value) + paid,
        assets: [{ assetId: usd.assetId, amount: assetOf(first, usd.assetId) - sold }],
      },
      {
        script: pkScriptOf(attacker.address),
        amount: BigInt(taker.coin.value) - paid + BigInt(second.value),
        assets: [{ assetId: usd.assetId, amount: sold + 20n * UNIT }],
      },
    ],
  );
  await refusedByCovenant(async () => submit(env, built), 1);
});
