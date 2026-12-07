import { test } from 'node:test';
import assert from 'node:assert/strict';
import { createBaseVenue } from '../src/base.js';
import { FORK } from '../src/config.js';

// Explicit integration target; never skipped or replaced with a fake when Anvil is unavailable.
test('real pinned Anvil verifies deployments and quotes exact-output buy/exact-input sale at both lot bounds', { timeout: 180000 }, async t => {
  const venue = createBaseVenue(process.env.MAKER_RPC_URL ?? 'http://127.0.0.1:18547');
  const manifest = await venue.verify();
  assert.equal(manifest.executionChainId, 31337);
  assert.equal(manifest.originChainId, 8453);
  assert.equal(manifest.blockHash, FORK.blockHash);
  // Historical receipt regression only; these implementation identities are not runtime pins.
  assert.deepEqual(manifest.tokenImplementations, {
    cbbtc: { address: '0x7458bfdc30034eb860b265e6068121d18fa5aa72', codeHash: '0xe0aec0f6e7056bff3d64782ea95ddf88ec9beb40b65b0c854a698b248a6ca547' },
    usdc: { address: '0x2ce6311ddae708829bc0784c967b7d77d19fd779', codeHash: '0x11b75a237997ab8328f65b2d5a55c10f0346d0a175741ed42ddf4f2c66b9e873' },
  });
  const quotes = [];
  for (const quantitySats of [10000n, 20000n]) {
    const buy = await venue.quote('buy-btc-exact-out', quantitySats);
    const sell = await venue.quote('sell-btc-exact-in', quantitySats);
    assert.equal(buy.quantitySats, quantitySats); assert.equal(sell.quantitySats, quantitySats);
    assert.ok(buy.usdcRaw > sell.usdcRaw);
    assert.equal(buy.blockHash, manifest.blockHash); assert.equal(sell.blockHash, manifest.blockHash);
    assert.ok(buy.quoterGasEstimate > 0n && sell.quoterGasEstimate > 0n);
    quotes.push(buy, sell);
  }
  assert.equal(quotes[0]!.usdcRaw, 5970362n);
  assert.equal(quotes[1]!.usdcRaw, 5964390n);
  assert.equal(quotes[2]!.usdcRaw, 11940725n);
  assert.equal(quotes[3]!.usdcRaw, 11928779n);
  await assert.rejects(venue.quote('reversed' as never, 10000n), /action/);
  await assert.rejects(venue.quote('buy-btc-exact-out', 0n), /quantity/);
  await venue.assertUnchanged();
  t.diagnostic(JSON.stringify({ manifest, quotes }, (_, value) => typeof value === 'bigint' ? String(value) : value));
});
