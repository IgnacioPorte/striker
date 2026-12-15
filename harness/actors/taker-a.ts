// Taker A: Ark Labs' own Intents client (./taker-a/client.mjs) as a separate process.
import { existsSync } from 'node:fs';
import { fileURLToPath } from 'node:url';
import { type Env, faucet, freshSecret, hex } from '../env.js';
import { jsonProcess } from '../process.js';

const DIR = fileURLToPath(new URL('./taker-a/', import.meta.url));

export interface TakerAOrder {
  solverPubkey: string;
  wantAsset: string;
  /** Asset units the client asks to receive (`amount_side: "to"`). */
  amount: bigint;
  /** The most sats the client accepts to pay into the deposit. */
  maxFromAmount: bigint;
  /** Names the payout's carrier in the RFQ (`profile.carrier`); the quote must echo it. */
  carrier?: 'purchase' | { quoteId: string; taxiUrl: string; taxiKey: string };
}

/** Starts a Taker A with a fresh key, funds its wallet from the faucet, and lets it trade once. */
/**
 * Starts Taker A and funds it. With `gate`, it stops once funded and sends its RFQ only on `go()`,
 * so a test can release several clients into one round window.
 */
export async function takerA(env: Env, order: TakerAOrder, label = 'taker A', opts: { gate?: boolean } = {}) {
  if (!existsSync(`${DIR}node_modules/@arkade-os/swap`)) {
    throw new Error('Install Taker A first: (cd harness/actors/taker-a && npm ci)');
  }
  const needSats = order.maxFromAmount + 5_000n;
  const p = jsonProcess(process.execPath, [
    '--experimental-eventsource',
    `${DIR}client.mjs`,
    JSON.stringify({
      secretHex: hex(freshSecret()),
      arkUrl: env.arkUrl,
      esploraUrl: env.esploraUrl,
      relays: env.relays,
      solverPubkey: order.solverPubkey,
      wantAsset: order.wantAsset,
      amount: order.amount.toString(),
      maxFromAmount: order.maxFromAmount.toString(),
      ...(order.carrier === undefined ? {} : { carrier: order.carrier }),
      needSats: needSats.toString(),
      gate: opts.gate ?? false,
    }),
  ], { label });
  const ready = await p.next('ready', undefined, 60_000);
  // Not `fund()`: the client spends the coin into its deposit as soon as it sees it, so polling
  // its address races the client. Its own `requesting` event says the funds arrived.
  faucet(ready.address, needSats);
  await p.next(opts.gate ? 'funds' : 'requesting', undefined, 60_000);
  return {
    ...p,
    address: ready.address as string,
    publicKey: ready.publicKey as string,
    /** Gated clients: send the RFQ now. */
    go: () => p.send('go'),
  };
}
export type TakerA = Awaited<ReturnType<typeof takerA>>;
