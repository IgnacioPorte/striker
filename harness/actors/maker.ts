// A standalone maker: the `striker-maker` binary (crates/maker, built by `npm run harness`), run
// as its own process against a running Striker's API. Its config file and SQLite store live in a
// directory the caller owns, so a test can stop it and start it again on the same store.
import { writeFileSync } from 'node:fs';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { type Env, hex } from '../env.js';
import { jsonProcess } from '../process.js';

const ROOT = fileURLToPath(new URL('../../', import.meta.url));
const BIN = process.env.STRIKER_MAKER_BIN ?? './target/debug/striker-maker';

export interface MakerOffer {
  assetId: string;
  rate: { num: bigint; den: bigint };
  minFill?: bigint;
  sats: bigint;
  units: bigint;
}

export interface MakerFiles {
  /** Directory for the config file and the store (`maker.sqlite`). */
  dir: string;
  secret: Uint8Array;
}

export interface MakerTiming {
  pollSecs?: number;
  quoteTtlSecs?: number;
  refreshQuotes?: boolean;
}

/** Writes (or rewrites: the running maker re-reads it) the maker's config file. */
export function writeMakerConfig(
  env: Env,
  files: MakerFiles,
  strikerUrl: string,
  offer: MakerOffer,
  timing: MakerTiming = {},
) {
  const config = {
    arkUrl: env.arkUrl,
    strikerUrl,
    secretHex: hex(files.secret),
    db: 'maker.sqlite',
    quoteTtlSecs: timing.quoteTtlSecs ?? 3_600,
    pollSecs: timing.pollSecs ?? 1,
    refreshQuotes: timing.refreshQuotes,
    offers: [{
      assetId: offer.assetId,
      rate: { num: String(offer.rate.num), den: String(offer.rate.den) },
      minFill: String(offer.minFill ?? 1n),
      sats: String(offer.sats),
      units: String(offer.units),
    }],
  };
  const path = join(files.dir, 'maker.json');
  writeFileSync(path, JSON.stringify(config), { mode: 0o600 });
  return path;
}

/** Starts the maker on its config file. Events: `wallet`, `resting`, `quote` (crates/maker/README.md). */
export function startMaker(configPath: string, label = 'maker') {
  return jsonProcess(BIN, [configPath], { cwd: ROOT, label });
}
export type MakerProcess = ReturnType<typeof startMaker>;
