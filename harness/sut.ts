// The system under test (SUT): Striker plus its makers, started as one process from the command in
// STRIKER_SUT (a JSON array; default: the Rust Striker, `crates/striker`, built by `npm run harness`,
// which runs each maker as a `striker-maker` child process resting its offer through the API).
// This file is the launch contract every implementation must meet: the Rust Striker, and the
// historical spike adapter (`spike/serve.ts`, Taker A only, no API) for comparison.
//
// The harness passes one JSON argument (`LaunchConfig`). The SUT reports one JSON event per stdout
// line:
//   wallets  { makers: [{ address }] }   one Ark address per maker, in config order, that the
//                                        harness funds with `fund` (sats and asset units)
//   ready    { solverPubkey, api?, makers: [{ pubkey, epoch, striker, renewWindow, maxFee,
//            offerAddress }]             quotes are live; each maker's liquidity rests at
//                                        `offerAddress`, the offer contract (contracts/offer.ark)
//                                        for that maker key, epoch, asset, Striker renew key
//                                        (compressed hex), renew window (seconds) and renewal fee
//                                        cap (sats) under arkd's key;
//                                        `api`, the base URL of the Striker API (docs/api.md), if
//                                        the SUT serves it (the spike does not)
//   log      { line }                    optional, shown on failure
//   error    { name, message }           fatal; e.g. `unsupported` for a config it cannot serve
// SIGTERM stops it, after it saved its state. Everything else the harness checks itself, on arkd's
// indexer.
//
// State: Striker keeps what must survive a restart in the Postgres database `databaseUrl` names
// (creating it if missing). Each launch gets a fresh one; a test restarts Striker by launching
// again with the same `databaseUrl` and `striker.secretHex`.
import { randomBytes } from 'node:crypto';
import { fileURLToPath } from 'node:url';
import { dropDatabase, type Env, freshSecret, fund, hex, type issueAsset } from './env.js';
import { jsonProcess } from './process.js';

const ROOT = fileURLToPath(new URL('../', import.meta.url));
/** The Rust Striker (crates/striker), built by `npm run harness`. */
const DEFAULT_SUT = ['./target/debug/striker-sut'];

export interface MakerConfig {
  secretHex: string;
  /** The asset this maker sells for sats. */
  assetId: string;
  /** The maker's price: it wants at least `num/den` sats per asset base unit it sells. */
  rate: { num: string; den: string };
  /** Liquidity the maker rests on its offer. */
  offer: { sats: string; assetUnits: string };
  /** Smallest fill, in asset base units. */
  minFill: string;
  /** Optional: seconds the maker's signed quote stands once its offer rests (default: an hour). */
  quoteTtlSecs?: string;
  /** Optional: the offer's cap, in sats, on what a renewal may pay arkd (default: the maker's). */
  maxFee?: string;
}
export interface LaunchConfig {
  arkUrl: string;
  esploraUrl: string;
  relays: string[];
  /** Striker's Postgres database (`postgres://user:password@host:port/name`), created if missing. */
  databaseUrl: string;
  striker: {
    secretHex: string;
    feeSats: string;
    feeAddress: string;
    /**
     * Optional: Striker renews resting offers by itself, with this renew window (the offers'
     * `renewWindow`) and deadline reserve, in seconds. Without it the SUT does not renew, so no
     * other test sees an offer leave the book for a renewal (regtest coins can expire within the
     * production window). Regtest coins expire about a day out: a window of days puts every
     * offer coin in its window at once.
     */
    renew?: { windowSecs: string; reserveSecs?: string };
  };
  makers: MakerConfig[];
  /**
   * Test-only: a malicious Striker. It builds its first round with an order so that the first
   * order is shortchanged, then behaves. The transaction is one arkd would settle if the taker
   * signed it; the taker must refuse. Only the Rust SUT built with the `misbehave` feature
   * (`npm run harness` does) accepts it; a real Striker has no such option.
   *   underpay-asset  10 % fewer asset units than matched (the maker keeps them)
   *   underpay-sats   the taker's change 1 000 sats short (to Striker's fee output)
   *   redirect        the bought units to Striker's fee address; Striker pays the dust, so the
   *                   taker sells exactly its amount and keeps its change
   *   drop            no output for the taker: the bought units to Striker's fee address, the
   *                   change sats to its fee output
   */
  malicious?: Malicious;
}
export type Malicious = 'underpay-asset' | 'underpay-sats' | 'redirect' | 'drop';

export interface MakerSpec {
  rate: { num: bigint; den: bigint };
  offerSats: bigint;
  offerUnits: bigint;
  minFill?: bigint;
  quoteTtlSecs?: bigint;
  maxFee?: bigint;
}

/** Launches the SUT with fresh keys, funds each maker's wallet, and waits until it is ready. */
export async function launch(
  env: Env,
  asset: Awaited<ReturnType<typeof issueAsset>>,
  makers: MakerSpec[],
  opts: {
    feeSats?: bigint;
    feeAddress: string;
    label?: string;
    malicious?: Malicious;
    strikerSecretHex?: string;
    renew?: { windowSecs: bigint; reserveSecs?: bigint };
    /** Default: a fresh database. A restart passes the one the stopped SUT used. */
    databaseUrl?: string;
  },
) {
  const config: LaunchConfig = {
    arkUrl: env.arkUrl,
    esploraUrl: env.esploraUrl,
    relays: env.relays,
    databaseUrl: opts.databaseUrl ?? `${env.databaseServer}/striker_${hex(randomBytes(8))}`,
    striker: {
      secretHex: opts.strikerSecretHex ?? hex(freshSecret()),
      feeSats: String(opts.feeSats ?? 500n),
      feeAddress: opts.feeAddress,
      ...(opts.renew
        ? {
          renew: {
            windowSecs: String(opts.renew.windowSecs),
            ...(opts.renew.reserveSecs === undefined ? {} : { reserveSecs: String(opts.renew.reserveSecs) }),
          },
        }
        : {}),
    },
    makers: makers.map(m => ({
      secretHex: hex(freshSecret()),
      assetId: asset.assetId,
      rate: { num: String(m.rate.num), den: String(m.rate.den) },
      offer: { sats: String(m.offerSats), assetUnits: String(m.offerUnits) },
      minFill: String(m.minFill ?? 1n),
      ...(m.quoteTtlSecs === undefined ? {} : { quoteTtlSecs: String(m.quoteTtlSecs) }),
      ...(m.maxFee === undefined ? {} : { maxFee: String(m.maxFee) }),
    })),
    ...(opts.malicious ? { malicious: opts.malicious } : {}),
  };
  const command: string[] = process.env.STRIKER_SUT ? JSON.parse(process.env.STRIKER_SUT) : DEFAULT_SUT;
  const p = jsonProcess(command[0]!, [...command.slice(1), JSON.stringify(config)], {
    cwd: ROOT,
    label: opts.label ?? 'SUT',
  });
  try {
    const wallets = await p.next('wallets', undefined, 60_000);
    // Each maker wallet gets its offer's sats plus headroom for fees and the asset carrier coin.
    await Promise.all(
      makers.map((m, i) =>
        fund(env, wallets.makers[i].address, m.offerSats + 20_000n, { issuer: asset, units: m.offerUnits })
      ),
    );
    const ready = await p.next('ready', undefined, 120_000);
    return {
      ...p,
      /** Stops the SUT and drops its database, unless a restart is to resume from it. */
      async stop(opts: { keepDatabase?: boolean } = {}) {
        await p.stop();
        if (!opts.keepDatabase) dropDatabase(config.databaseUrl);
      },
      config,
      solverPubkey: ready.solverPubkey as string,
      /** Base URL of the Striker API (docs/api.md), if the SUT serves it. */
      api: ready.api as string | undefined,
      makers: (ready.makers as {
        pubkey: string;
        epoch: string;
        striker: string;
        renewWindow: string;
        maxFee: string;
        offerAddress: string;
      }[]).map((m, i) => ({
        ...m,
        spec: makers[i]!,
        secretHex: config.makers[i]!.secretHex,
      })),
      logs: () => p.seen.filter(e => e.event === 'log').map(e => e.line as string),
    };
  } catch (e) {
    await p.stop();
    try {
      dropDatabase(config.databaseUrl);
    } catch { /* the launch's own error matters more */ }
    throw e;
  }
}
export type Sut = Awaited<ReturnType<typeof launch>>;
