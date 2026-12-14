// A bare Intents RFQ client: speaks the directed RFQ protocol (kind 24859, NIP-44) over Nostr itself,
// so the harness can do what Ark Labs' client never does: fund a deposit late, short, or with assets,
// or not at all. It funds nothing itself; the test decides how the deposit address gets paid.
import { randomBytes } from 'node:crypto';
import * as nip44 from 'nostr-tools/nip44';
import { SimplePool } from 'nostr-tools/pool';
import { finalizeEvent, getPublicKey } from 'nostr-tools/pure';
import { type Env, freshSecret, hex } from '../env.js';

const KIND = 24859;
const VERSION = 'asset-swap-directed-nonce-v2';

export interface RfqQuote {
  type: 'rfq_quote';
  rfq_id: string;
  from_amount: string;
  to_amount: string;
  valid_until: number;
  /** Sats on the client's payout output, next to the asset. */
  carrier_sats: string;
  profile: { offer_address: string; offer_pk_script: string };
  [k: string]: unknown;
}
export interface RfqRefusal {
  type: 'rfq_refusal';
  rfq_id?: string;
  reason: string;
  [k: string]: unknown;
}
export interface RfqStatus {
  type: 'rfq_status';
  rfq_id: string;
  state: 'quoted' | 'funded' | 'filling' | 'settled' | 'failed';
  profile: { offer_address: string; fill_txid?: string; failure_reason?: string };
}
type Reply = RfqQuote | RfqRefusal | RfqStatus;

/** An RFQ client with a fresh Nostr key, talking to the solver at `solverPubkey`. */
export function rfqClient(env: Env, solverPubkey: string) {
  const secret = freshSecret();
  const me = getPublicKey(secret);
  const conversation = nip44.getConversationKey(secret, solverPubkey);
  const pool = new SimplePool();
  const inbox: Reply[] = [];
  let wake = () => {};
  const sub = pool.subscribeMany(env.relays, {
    kinds: [KIND],
    authors: [solverPubkey],
    '#p': [me],
    since: Math.floor(Date.now() / 1000) - 5,
  }, {
    onevent(e) {
      try {
        inbox.push(JSON.parse(nip44.decrypt(e.content, conversation)));
        wake();
      } catch { /* not for us */ }
    },
  });

  /** Sends `msg` and waits for the first reply about `rfqId` that `want` accepts. */
  async function ask<T extends Reply>(msg: object, rfqId: string, want: (r: Reply) => r is T, ms = 15_000) {
    const seen = inbox.length;
    const event = finalizeEvent({
      kind: KIND,
      created_at: Math.floor(Date.now() / 1000),
      tags: [['p', solverPubkey]],
      content: nip44.encrypt(JSON.stringify(msg), conversation),
    }, secret);
    await Promise.any(pool.publish(env.relays, event));
    const deadline = Date.now() + ms;
    for (let from = seen;;) {
      for (; from < inbox.length; from++) {
        const r = inbox[from]!;
        if ((r.rfq_id === rfqId || r.rfq_id === undefined) && want(r)) return r;
      }
      if (Date.now() > deadline) throw new Error(`no reply to ${JSON.stringify(msg)}`);
      await new Promise<void>(resolve => {
        wake = resolve;
        setTimeout(resolve, 250);
      });
    }
  }

  return {
    pubkey: me,
    /** Asks for `amount` units of `asset` (`amount_side: "to"`); resolves with the quote or refusal.
     * The client is paid to `receiver` (an x-only key), and reclaims through `user`. */
    request(asset: string, amount: bigint, keys: { receiver: string; user: string }) {
      const rfqId = hex(randomBytes(32));
      return ask(
        {
          v: 1,
          type: 'rfq_request',
          rfq_id: rfqId,
          pair: `arkade:BTC->arkade:${asset}`,
          amount: amount.toString(),
          amount_side: 'to',
          contract_versions: [VERSION],
          profile: { maker_pk_script: `5120${keys.receiver}`, maker_public_key: keys.user },
        },
        rfqId,
        (r): r is RfqQuote | RfqRefusal => r.type === 'rfq_quote' || r.type === 'rfq_refusal',
      );
    },
    status(rfqId: string) {
      return ask(
        { v: 1, type: 'rfq_status_request', rfq_id: rfqId },
        rfqId,
        (r): r is RfqStatus | RfqRefusal => r.type === 'rfq_status' || r.type === 'rfq_refusal',
      );
    },
    close() {
      sub.close();
      pool.close(env.relays);
    },
  };
}
export type RfqClient = ReturnType<typeof rfqClient>;
