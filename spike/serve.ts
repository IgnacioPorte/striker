// The spike as a system under test for the harness: meets the launch contract in harness/sut.ts.
// One maker only (the spike solver holds one book); a config with more is refused as `unsupported`.
//   node --import tsx spike/serve.ts '<LaunchConfig JSON>'
import {
  ArkAddress, EsploraProvider, InMemoryContractRepository, InMemoryWalletRepository, SingleKey, Wallet,
} from '@arkade-os/sdk';
import { schnorr, secp256k1 } from '@noble/curves/secp256k1.js';
import { coinAt, connect, hex, unhex, waitFor, walletCoins, ESPLORA_URL, type TestWallet } from './harness.js';
import { SELL_USD, offerTree, signQuote, sweepOffer, usdOf, type Quote } from './offer.js';
import { startSolver } from './solver.js';
import type { LaunchConfig } from '../harness/sut.js';

const emit = (event: string, body: Record<string, unknown> = {}) => process.stdout.write(JSON.stringify({ event, ...body }) + '\n');
const cfg: LaunchConfig = JSON.parse(process.argv[2] ?? '{}');

async function walletFor(secret: Uint8Array): Promise<TestWallet> {
  const identity = SingleKey.fromPrivateKey(secret);
  const wallet = await Wallet.create({
    identity, arkProvider: chain.ark, indexerProvider: chain.indexer,
    onchainProvider: new EsploraProvider(cfg.esploraUrl ?? ESPLORA_URL, { forcePolling: true, pollingInterval: 2000 }),
    storage: { walletRepository: new InMemoryWalletRepository(), contractRepository: new InMemoryContractRepository() },
    settlementConfig: false,
  });
  const address = await wallet.getAddress();
  const script = wallet.offchainTapscript;
  return { wallet, identity, address, publicKey: schnorr.getPublicKey(secret), pkScript: ArkAddress.decode(address).pkScript,
    leaves: { tapTree: script.encode(), forfeitTapLeafScript: script.forfeit(), proofTapLeafScript: script.forfeit() } };
}

const chain = await connect();
try {
  if (cfg.makers?.length !== 1) { emit('error', { name: 'unsupported', message: `the spike serves exactly one maker, got ${cfg.makers?.length}` }); process.exit(2); }
  const m = cfg.makers[0]!;
  const makerSecret = unhex(m.secretHex);
  const maker = await walletFor(makerSecret);
  emit('wallets', { makers: [{ address: maker.address }] });

  const offerSats = BigInt(m.offer.sats), offerUnits = BigInt(m.offer.assetUnits);
  await waitFor(async () => {
    const coins = await walletCoins(chain, maker);
    const sats = coins.reduce((s, c) => s + BigInt(c.value), 0n), units = coins.reduce((s, c) => s + usdOf(c, m.assetId), 0n);
    return sats >= offerSats && units >= offerUnits ? true : undefined;
  }, 'maker funding', 120_000);

  // arkd co-signs the Fill leaves (nonce-v2 deposits); the maker rests its liquidity on the offer.
  // Striker renews the offer with its own key as the batch's tree signer.
  const renew = { striker: secp256k1.getPublicKey(unhex(cfg.striker.secretHex), true), renewWindow: 43_200n, maxFee: 0n };
  const offer = offerTree(chain, maker.publicKey, 0n, m.assetId, BigInt(chain.info.unilateralExitDelay), 'arkd', renew);
  const fundTxid = await maker.wallet.send({ address: offer.address, amount: Number(offerSats), assets: [{ assetId: m.assetId, amount: offerUnits }] });
  const coin = await coinAt(chain, offer.tree, fundTxid);
  const quote: Quote = { side: SELL_USD, rateNum: BigInt(m.rate.num), rateDen: BigInt(m.rate.den), floor: 0n,
    minFill: BigInt(m.minFill), expiry: BigInt(Math.floor(Date.now() / 1000) + 3_600) };

  const solver = startSolver({
    chain, relays: cfg.relays, secret: unhex(cfg.striker.secretHex),
    feeSats: BigInt(cfg.striker.feeSats), feeTo: ArkAddress.decode(cfg.striker.feeAddress).pkScript,
    book: { offer, coin, quote, ...signQuote(offer, quote, makerSecret) },
    log: line => emit('log', { line }),
  });
  emit('ready', { solverPubkey: solver.pubkey, makers: [{ pubkey: hex(maker.publicKey), epoch: '0', striker: hex(renew.striker), renewWindow: renew.renewWindow.toString(), offerAddress: offer.address }] });

  const shutdown = async () => {
    await solver.stop();
    // Best effort: return the offer's liquidity to the maker wallet so the faucet is not drained.
    await sweepOffer(chain, offer, maker).catch(() => undefined);
    await maker.wallet.dispose();
    process.exit(0);
  };
  process.on('SIGTERM', shutdown);
  process.on('SIGINT', shutdown);
} catch (e: any) {
  emit('error', { name: e?.name ?? 'Error', message: String(e?.message ?? e) });
  process.exit(1);
}
