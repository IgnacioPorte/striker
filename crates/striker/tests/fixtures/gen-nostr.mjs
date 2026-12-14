// Regenerates nostr.json, the NIP-01/NIP-44 interop fixture for crates/striker/tests/nostr.rs, with
// nostr-tools (the reference implementation the Intents client uses):
//   node crates/striker/tests/fixtures/gen-nostr.mjs > crates/striker/tests/fixtures/nostr.json
import * as nip44 from 'nostr-tools/nip44';
import { finalizeEvent, getPublicKey } from 'nostr-tools/pure';

const hex = b => Buffer.from(b).toString('hex');
const secret = n => new Uint8Array(32).fill(n);
const a = secret(1), b = secret(2);
const conv = nip44.v2.utils.getConversationKey(a, getPublicKey(b));
const nonce = new Uint8Array(32).map((_, i) => i);
const plaintexts = [
  'a',
  '{"v":1,"type":"rfq_request","rfq_id":"ab"}',
  'x'.repeat(32),
  'x'.repeat(33),
  '🦀 unicode ✓ ' + 'y'.repeat(300),
];
const event = finalizeEvent({
  kind: 24859,
  created_at: 1_800_000_000,
  tags: [['p', getPublicKey(b)]],
  content: nip44.v2.encrypt(plaintexts[1], conv, nonce),
}, a);
console.log(JSON.stringify(
  {
    source: 'nostr-tools 2.24.1',
    secretA: hex(a),
    secretB: hex(b),
    pubkeyA: getPublicKey(a),
    pubkeyB: getPublicKey(b),
    conversationKey: hex(conv),
    nonce: hex(nonce),
    payloads: plaintexts.map(plaintext => ({ plaintext, payload: nip44.v2.encrypt(plaintext, conv, nonce) })),
    paddedLengths: [1, 16, 32, 33, 64, 65, 100, 256, 257, 1000, 65535].map(n => [n, nip44.v2.utils.calcPaddedLen(n)]),
    event,
  },
  null,
  2,
));
