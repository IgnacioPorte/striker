// The regtest world the harness tests in: Ark Labs' arkade-regtest stack (pinned in
// scripts/regtest.mjs, arkd ≥ 0.9.27 from .env.regtest) plus a Nostr relay and a Postgres server
// for Striker's state. Everything here talks to that infrastructure only; nothing imports the
// system under test.
import {
  ArkAddress,
  EsploraProvider,
  InMemoryContractRepository,
  InMemoryWalletRepository,
  RestArkProvider,
  RestIndexerProvider,
  SingleKey,
  type VirtualCoin,
  Wallet,
} from '@arkade-os/sdk';
import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { randomBytes } from 'node:crypto';
import { fileURLToPath } from 'node:url';

export const ARK_URL = process.env.ARK_URL ?? 'http://localhost:7070';
export const ESPLORA_URL = process.env.ESPLORA_URL ?? 'http://localhost:3000/api';
export const RELAY = process.env.STRIKER_RELAY ?? 'ws://127.0.0.1:7777';
/** A Postgres server (URL without a database) the SUT gets a fresh database on per launch. */
const DATABASE = process.env.STRIKER_DATABASE_URL ?? 'postgres://postgres:harness@127.0.0.1:55432';
/** The harness's own Postgres, started in Docker if `STRIKER_DATABASE_URL` is unset. */
const POSTGRES_CONTAINER = 'striker-harness-postgres';
const POSTGRES_IMAGE = 'postgres:17.11-alpine';
const REGTEST_SCRIPT = fileURLToPath(new URL('../scripts/regtest.mjs', import.meta.url));
/** arkd runs Arkade Script in its own signer from this version on; the harness tests nothing older. */
const MIN_ARKD = [0, 9, 27];

// Scenarios import the SDK by name. Without `--conditions=striker-source`, Node would load a
// leftover `sdk/ts/dist` build instead of the working tree and test stale code.
if (!import.meta.resolve('@satora/striker-sdk').endsWith('/sdk/ts/src/index.ts')) {
  throw new Error('run the harness with --conditions=striker-source, as `npm run harness` does');
}

export const hex = (b: Uint8Array) => Buffer.from(b).toString('hex');
export const unhex = (s: string) => Uint8Array.from(Buffer.from(s, 'hex'));
export const sleep = (ms: number) => new Promise(r => setTimeout(r, ms));

export async function waitFor<T>(fn: () => Promise<T | undefined>, label: string, ms = 30_000): Promise<T> {
  const deadline = Date.now() + ms;
  while (Date.now() < deadline) {
    const value = await fn();
    if (value !== undefined) return value;
    await sleep(250);
  }
  throw new Error(`Timed out waiting for ${label}`);
}

export type Env = Awaited<ReturnType<typeof connect>>;
/** Connects to the running stack and checks it is one the harness can test against. */
export async function connect() {
  const ark = new RestArkProvider(ARK_URL);
  const indexer = new RestIndexerProvider(ARK_URL);
  let info;
  try {
    info = await ark.getInfo();
  } catch (cause) {
    throw new Error('Start the stack with: npm run regtest -- start', { cause });
  }
  assert.equal(info.network, 'regtest');
  const version = /^v?(\d+)\.(\d+)\.(\d+)/.exec(info.version ?? '');
  assert.ok(version, `arkd reports no version ("${info.version}")`);
  const parts = version.slice(1).map(Number);
  const i = parts.findIndex((p, k) => p !== MIN_ARKD[k]);
  assert.ok(i < 0 || parts[i]! > MIN_ARKD[i]!, `arkd ${info.version} is older than v${MIN_ARKD.join('.')}`);
  await relayUp();
  await databaseUp();
  return {
    ark,
    indexer,
    info,
    dust: BigInt(info.dust),
    arkUrl: ARK_URL,
    esploraUrl: ESPLORA_URL,
    relays: [RELAY],
    databaseServer: DATABASE,
  };
}

/** Starts stock Postgres in Docker, its data in tmpfs, unless `STRIKER_DATABASE_URL` names a
 * server. It is the harness's own container, apart from the regtest stack: `npm run regtest`
 * neither starts nor touches it. Every SUT launch creates a database of its own on it
 * (sut.ts), so nothing carries over between tests or runs. */
async function databaseUp() {
  if (process.env.STRIKER_DATABASE_URL) return;
  const ready = () => {
    try {
      execFileSync('docker', ['exec', POSTGRES_CONTAINER, 'pg_isready', '-q', '-U', 'postgres', '-h', '127.0.0.1'], {
        stdio: 'pipe',
      });
      return true;
    } catch {
      return false;
    }
  };
  if (ready()) return;
  try {
    execFileSync('docker', [
      'run',
      '-d',
      '--rm',
      '--name',
      POSTGRES_CONTAINER,
      '-e',
      'POSTGRES_PASSWORD=harness',
      '-p',
      '127.0.0.1:55432:5432',
      '--tmpfs',
      '/var/lib/postgresql/data',
      POSTGRES_IMAGE,
    ], { stdio: 'pipe' });
  } catch (e) {
    // Another harness run started it meanwhile.
    if (!String((e as { stderr?: unknown }).stderr ?? e).includes('already in use')) throw e;
  }
  await waitFor(async () => ready() || undefined, 'postgres', 60_000);
}

/** Starts stock strfry 1.0.4 in Docker unless a relay already answers at `RELAY`. The image's
 * default write-policy plugin is a pubkey whitelist, so it is switched off. */
async function relayUp() {
  const reachable = () => new Promise<boolean>(resolve => {
    const ws = new WebSocket(RELAY);
    ws.onopen = () => {
      ws.close();
      resolve(true);
    };
    ws.onerror = () => resolve(false);
  });
  if (await reachable()) return;
  if (process.env.STRIKER_RELAY) throw new Error(`no Nostr relay at ${RELAY}`);
  execFileSync('docker', [
    'run',
    '-d',
    '--rm',
    '--name',
    'striker-harness-strfry',
    '-p',
    '127.0.0.1:7777:7777',
    '--tmpfs',
    '/app/strfry-db',
    '--ulimit',
    'nofile=1000000:1000000',
    '--entrypoint',
    'sh',
    'dockurr/strfry:1.0.4',
    '-c',
    'sed \'s#plugin = "/app/write-policy.py"#plugin = ""#\' /etc/strfry.conf.default > /etc/strfry.conf && exec /app/strfry.sh',
  ], { stdio: 'pipe' });
  await waitFor(async () => (await reachable()) || undefined, 'strfry', 30_000);
}

/** Drops a SUT's database once it is done with it, so the harness's tmpfs does not fill up run
 * after run. Only on the harness's own server: another one (`STRIKER_DATABASE_URL`) is left as is. */
export function dropDatabase(url: string) {
  if (process.env.STRIKER_DATABASE_URL) return;
  const name = decodeURIComponent(new URL(url).pathname.slice(1));
  execFileSync('docker', ['exec', POSTGRES_CONTAINER, 'dropdb', '-U', 'postgres', '--if-exists', '--force', name], {
    stdio: 'pipe',
  });
}

/** A fresh secret per actor per run: no test depends on what an earlier run left behind. */
export const freshSecret = () => new Uint8Array(randomBytes(32));

// ---------------------------------------------------------------- faucet

/** Runs the upstream regtest CLI (`ark send`, `faucet`, ...). */
export function regtest(...args: string[]) {
  return execFileSync(process.execPath, [REGTEST_SCRIPT, ...args], { encoding: 'utf8', stdio: 'pipe' });
}

/** Keeps the regtest CLI wallet (the faucet behind `ark send`) stocked by boarding on-chain coins. */
function refillFaucet(needed: number) {
  const offchain = () => Number(JSON.parse(regtest('ark', 'balance')).offchain_balance?.total ?? 0);
  if (offchain() >= needed + 1_000_000) return;
  const { boarding_address } = JSON.parse(regtest('ark', 'receive'));
  regtest('faucet', boarding_address, '5', '--confirm');
  for (let attempt = 0; attempt < 10 && offchain() < needed + 1_000_000; attempt++) {
    try {
      regtest('ark', 'settle', '--password', 'secret');
    } catch { /* nothing to settle yet */ }
    if (offchain() < needed + 1_000_000) Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, 2_000);
  }
  if (offchain() < needed) throw new Error('Faucet refill did not settle');
}

/** Sends `sats` offchain from the faucet to an Ark address. */
export function faucet(address: string, sats: number | bigint) {
  refillFaucet(Number(sats));
  // Two sends close together can pick the same faucet coin before arkd's wallet view catches up;
  // arkd refuses the second with VTXO_ALREADY_SPENT. Retry after a moment.
  for (let attempt = 1;; attempt++) {
    try {
      regtest('ark', 'send', '--to', address, '--amount', String(sats), '--password', 'secret');
      return;
    } catch (e) {
      if (attempt >= 5 || !String((e as { stdout?: unknown }).stdout ?? e).includes('VTXO_ALREADY_SPENT')) throw e;
      Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, 1_000 * attempt);
    }
  }
}

// ---------------------------------------------------------------- indexer views

/** Every spendable coin at an Ark address, straight from arkd's indexer (1-based pages of 100). */
export async function coinsAt(env: Env, address: string): Promise<VirtualCoin[]> {
  const script = hex(ArkAddress.decode(address).pkScript);
  const out = new Map<string, VirtualCoin>();
  for (let pageIndex = 1, total = 1; pageIndex <= total; pageIndex++) {
    const { vtxos, page } = await env.indexer.getVtxos({
      scripts: [script],
      spendableOnly: true,
      pageIndex,
      pageSize: 100,
    });
    for (const v of vtxos) out.set(`${v.txid}:${v.vout}`, v);
    total = page?.total ?? 1;
  }
  return [...out.values()];
}

export const assetOf = (c: VirtualCoin, assetId: string) =>
  (c.assets ?? []).filter(a => a.assetId === assetId).reduce((s, a) => s + BigInt(a.amount), 0n);

/** Sats and one asset's units held at an address. */
export async function holdings(env: Env, address: string, assetId: string) {
  const coins = await coinsAt(env, address);
  return {
    sats: coins.reduce((s, c) => s + BigInt(c.value), 0n),
    asset: coins.reduce((s, c) => s + assetOf(c, assetId), 0n),
    coins,
  };
}

// ---------------------------------------------------------------- wallets

const wallets: Wallet[] = [];
export async function disposeWallets() {
  await Promise.all(wallets.splice(0).map(w => w.dispose()));
}

/** A plain Ark wallet the harness itself drives (the bank that issues the test asset). */
export async function harnessWallet(env: Env, secret: Uint8Array) {
  const identity = SingleKey.fromPrivateKey(secret);
  const wallet = await Wallet.create({
    identity,
    arkProvider: env.ark,
    indexerProvider: env.indexer,
    onchainProvider: new EsploraProvider(ESPLORA_URL, { forcePolling: true, pollingInterval: 2000 }),
    storage: { walletRepository: new InMemoryWalletRepository(), contractRepository: new InMemoryContractRepository() },
    settlementConfig: false,
  });
  wallets.push(wallet);
  return { wallet, identity, address: await wallet.getAddress() };
}

/** Issues a fresh test asset (8 decimals) from a new bank wallet, funded from the faucet. */
export async function issueAsset(env: Env, ticker = 'USD', units = 1_000_000n * 100_000_000n) {
  const bank = await harnessWallet(env, freshSecret());
  faucet(bank.address, 200_000);
  await waitFor(async () => (await holdings(env, bank.address, '')).sats >= 200_000n || undefined, 'bank funding');
  const { assetId } = await bank.wallet.assetManager.issue({
    amount: units,
    metadata: { name: `Test ${ticker}`, ticker, decimals: 8 },
  });
  await waitFor(async () => (await holdings(env, bank.address, assetId)).asset >= units || undefined, 'asset issuance');
  return {
    assetId,
    /** Sends `units` of the asset (on a coin carrying `sats`) to an address. */
    async send(address: string, amount: bigint, sats = 1_000) {
      await bank.wallet.send({ address, amount: sats, assets: [{ assetId, amount }] });
    },
  };
}

/** Sats and asset units an address must hold, funded from faucet and bank; waits until visible. */
export async function fund(
  env: Env,
  address: string,
  sats: bigint,
  asset?: { issuer: Awaited<ReturnType<typeof issueAsset>>; units: bigint },
) {
  if (sats > 0n) faucet(address, sats);
  if (asset) await asset.issuer.send(address, asset.units);
  await waitFor(async () => {
    const h = await holdings(env, address, asset?.issuer.assetId ?? '');
    return h.sats >= sats && (!asset || h.asset >= asset.units) ? true : undefined;
  }, `funding ${address.slice(0, 16)}…`);
}
