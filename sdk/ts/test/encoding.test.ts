// Offline: the SDK's own byte encodings agree with Node's `Buffer` on every byte value and length.
import assert from 'node:assert/strict';
import { randomBytes } from 'node:crypto';
import { test } from 'node:test';
import { base64, hex, unbase64, unhex } from '../src/encoding.js';

const samples = [
  new Uint8Array(0),
  Uint8Array.from({ length: 256 }, (_, i) => i),
  ...[1, 2, 3, 31, 32, 33, 4096].map(n => new Uint8Array(randomBytes(n))),
];

test('base64 and hex round-trip and match Buffer', () => {
  for (const bytes of samples) {
    const b = Buffer.from(bytes);
    assert.equal(base64(bytes), b.toString('base64'));
    assert.deepEqual(unbase64(b.toString('base64')), bytes);
    assert.equal(hex(bytes), b.toString('hex'));
    assert.deepEqual(unhex(b.toString('hex')), bytes);
  }
});

test('malformed base64 and hex are refused, not decoded leniently', () => {
  assert.throws(() => unbase64('cHNid@=='));
  assert.throws(() => unhex('abc'));
  assert.throws(() => unhex('zz'));
});
