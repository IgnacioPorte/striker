// Offline: canonical JSON and order signatures (docs/api.md §4).
import { schnorr } from '@noble/curves/secp256k1.js';
import assert from 'node:assert/strict';
import { randomBytes } from 'node:crypto';
import { test } from 'node:test';
import { canonicalJson, signOrder, verifyOrder } from '../src/order.js';
import type { OrderBody } from '../src/types.js';

test('canonical JSON sorts keys at every level and drops whitespace', () => {
  assert.equal(canonicalJson({ b: 1, a: { d: [2, 'x'], c: null } }), '{"a":{"c":null,"d":[2,"x"]},"b":1}');
  assert.throws(() => canonicalJson({ a: 1.5 }), /safe integers/);
});

test('an order verifies under its key and fails after any change', () => {
  const secret = new Uint8Array(randomBytes(32));
  const body: OrderBody = {
    market: { base: 'btc', quote: 'ab'.repeat(34) },
    sell: 'btc',
    amount: { exact: 'in', value: '50000' },
    limit: { num: '99000', den: '1' },
    minFill: '50000',
    coins: [{ txid: 'cd'.repeat(32), vout: 0, tapTree: '00', leaf: '51' }],
    payout: 'tark1a',
    change: 'tark1b',
    ttlMs: 10_000,
    key: Buffer.from(schnorr.getPublicKey(secret)).toString('hex'),
    nonce: '00'.repeat(16),
  };
  const order = signOrder(body, secret);
  assert.ok(verifyOrder(order));
  // Key order in the object must not matter.
  const { market, ...rest } = order;
  assert.ok(verifyOrder({ ...rest, market } as typeof order));
  assert.ok(!verifyOrder({ ...order, limit: { num: '98999', den: '1' } }));
  assert.ok(!verifyOrder({ ...order, payout: 'tark1evil' }));
  assert.equal(verifyOrder({ ...order, signature: 'abc' }), false);
  assert.equal(verifyOrder({ ...order, key: 'zz'.repeat(32) }), false);
  assert.throws(() => signOrder({ ...body, key: '11'.repeat(32) }, secret), /not the signing key/);
});
