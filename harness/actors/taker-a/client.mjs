// Taker A: an Arkade Intents client built only from Ark Labs' published packages
// (`@arkade-os/swap` and `@arkade-os/sdk`, pinned in package.json with their own lockfile). It knows
// nothing about Striker: it asks a solver for a quote over Nostr, derives and verifies the deposit
// address itself, funds it, and waits to be paid. It runs on the client's defaults, so arkd is the
// covenant co-signer and the contract is `asset-swap-directed-nonce-v2`.
//
// Input: one JSON argument. Output: one JSON event per line.
//   ready    { address, publicKey }        then waits until `needSats` are spendable
//   funds                                   only with `gate`: funded, waiting for "go" on stdin
//   requesting                              about to send the rfq_request
//   quote    { rfqId, quote, address, fundAmount }
//   funded   { txid }
//   settled  { status }                     the solver's terminal rfq_status reply
//   error    { name, message }              anything thrown, e.g. AddressMismatch before funding
import {
  asset,
  EsploraProvider,
  InMemoryContractRepository,
  InMemoryWalletRepository,
  RestArkProvider,
  RestIndexerProvider,
  SingleKey,
  Wallet,
} from '@arkade-os/sdk';
import { attesting } from '@arkade-os/swap/advanced';
import { closeSharedNostrPool, nostrRfqTransport } from '@arkade-os/swap/nostr';
import { requestArkadeSwap } from '@arkade-os/swap/protocol';

const cfg = JSON.parse(process.argv[2]);
const emit = (event, body = {}) =>
  process.stdout.write(
    JSON.stringify({ event, ...body }, (_k, v) => (typeof v === 'bigint' ? v.toString() : v)) + '\n',
  );
const sleep = ms => new Promise(r => setTimeout(r, ms));
async function until(fn, label, ms = 60_000) {
  const end = Date.now() + ms;
  while (Date.now() < end) {
    const v = await fn();
    if (v !== undefined) return v;
    await sleep(500);
  }
  throw new Error(`timed out waiting for ${label}`);
}

let wallet, transport;
try {
  wallet = await Wallet.create({
    identity: SingleKey.fromHex(cfg.secretHex),
    arkProvider: new RestArkProvider(cfg.arkUrl),
    indexerProvider: new RestIndexerProvider(cfg.arkUrl),
    onchainProvider: new EsploraProvider(cfg.esploraUrl, { forcePolling: true, pollingInterval: 2000 }),
    storage: { walletRepository: new InMemoryWalletRepository(), contractRepository: new InMemoryContractRepository() },
    settlementConfig: false,
  });
  emit('ready', {
    address: await wallet.getAddress(),
    publicKey: Buffer.from(await wallet.identity.xOnlyPublicKey()).toString('hex'),
  });
  await until(
    async () => (BigInt((await wallet.getBalance()).available) >= BigInt(cfg.needSats) ? true : undefined),
    'client funding',
  );
  if (cfg.gate) {
    // The harness releases several clients at once, so their RFQs land in one round window.
    emit('funds');
    await new Promise(resolve => {
      process.stdin.setEncoding('utf8');
      process.stdin.on('data', d => d.includes('go') && resolve());
    });
    process.stdin.pause();
  }

  // As their own e2e builds it: Nostr transport, attested to the solver key we addressed.
  transport = attesting(
    nostrRfqTransport({ relays: cfg.relays, solverPubkey: cfg.solverPubkey, timeoutMs: 15_000 }),
    cfg.solverPubkey,
  );
  emit('requesting');
  const swap = await requestArkadeSwap(wallet, transport, {
    wantAsset: asset.AssetId.fromString(cfg.wantAsset),
    amount: BigInt(cfg.amount),
    amountSide: 'to',
    maxFromAmount: BigInt(cfg.maxFromAmount),
  });
  emit('quote', { rfqId: swap.rfqId, quote: swap.quote, address: swap.address, fundAmount: swap.fundAmount });

  const txid = await wallet.send({
    address: swap.address,
    amount: Number(swap.fundAmount),
    extensions: [swap.extension],
  });
  emit('funded', { txid });

  // Ask the solver over the same Nostr channel until it reports a terminal state. The harness
  // checks the payout itself on arkd's indexer.
  const status = await until(
    async () => {
      const st = await transport.status(swap.rfqId).catch(() => null);
      return st && st.state !== 'quoted' && st.state !== 'funded' && st.state !== 'filling' ? st : undefined;
    },
    'fill',
    90_000,
  );
  emit('settled', { status });
} catch (e) {
  emit('error', { name: e?.name ?? 'Error', message: String(e?.message ?? e) });
  process.exitCode = 1;
} finally {
  await transport?.close().catch(() => {});
  closeSharedNostrPool();
  await wallet?.dispose?.().catch(() => {});
  setTimeout(() => process.exit(), 200).unref();
}
