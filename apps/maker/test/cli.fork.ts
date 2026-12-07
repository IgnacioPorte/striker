import { test } from 'node:test';
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { fileURLToPath } from 'node:url';
import { decode } from '@toon-format/toon';
import { DEPLOYMENT } from '../src/base.js';
import { FORK } from '../src/config.js';

const main = fileURLToPath(new URL('../src/main.ts', import.meta.url));
// Test-only paper valuation window around the run; not a production market valuation.
function run(args: string[], extra: NodeJS.ProcessEnv = {}) {
  const now = Date.now();
  const env = Object.fromEntries(Object.entries(process.env).filter(([k]) => !k.startsWith('MAKER_')));
  return spawnSync(process.execPath, ['--import', 'tsx', main, ...args], { encoding: 'utf8', timeout: 170000, env: { ...env,
    MAKER_RPC_URL: process.env.MAKER_RPC_URL ?? 'http://127.0.0.1:18547', MAKER_LOTS_SATS: '10000,20000', MAKER_MAX_READ_AGE_MS: '10000',
    MAKER_ETH_USDC_RAW_PER_ETH: '3000000000', MAKER_ETH_USDC_CEILING_RAW_PER_ETH: '3100000000',
    MAKER_VALUATION_OBSERVED_AT: new Date(now - 60000).toISOString(), MAKER_VALUATION_VALID_UNTIL: new Date(now + 1800000).toISOString(),
    ...extra } });
}
const refusal = (result: ReturnType<typeof run>) => {
  assert.equal(result.status, 1, result.stderr);
  const { error } = JSON.parse(result.stdout);
  assert.equal(error.code, 'preview_refused');
  return error.message as string;
};

// Explicit integration target against the real pinned Anvil; never skipped or replaced with a fake.
test('executable preview prices both hedge directions for 10000 and 20000 sat lots on the pinned fork', { timeout: 720000 }, () => {
  const result = run(['--json']);
  assert.equal(result.status, 0, result.stdout + result.stderr);
  const out = JSON.parse(result.stdout);
  assert.equal(out.mode, 'observe');
  assert.equal(out.historicalFork, true);
  assert.equal(out.policy.maxReadAgeMs, 10000);
  const m = out.manifest;
  assert.deepEqual([m.executionChainId, m.originChainId, m.blockNumber, m.blockHash], [31337, 8453, String(FORK.blockNumber), FORK.blockHash]);
  assert.deepEqual(m.tokenMetadata, { cbbtcDecimals: 8, usdcDecimals: 6, demoDecimals: 8 });
  assert.equal(m.poolTokens.token0.toLowerCase(), DEPLOYMENT.usdc.address.toLowerCase());
  assert.equal(m.poolTokens.token1.toLowerCase(), DEPLOYMENT.cbbtc.address.toLowerCase());
  for (const [key, d] of Object.entries(DEPLOYMENT)) assert.equal(m.contracts[key].codeHash, d.codeHash, key);
  assert.deepEqual(Object.keys(m.tokenImplementations).sort(), ['cbbtc', 'usdc']);

  const gas = out.gasBudget;
  assert.equal(BigInt(gas.totalWei), 350000n * 100000000n + 1000000000000n);
  assert.equal(BigInt(gas.usdcRaw), 111600n);
  assert.ok(BigInt(gas.maxFeePerGasWei) >= BigInt(m.baseFeePerGas));

  assert.deepEqual(out.lots.map((l: any) => [l.point.action, l.point.quantitySats]), [
    ['buy-btc-exact-out', '10000'], ['sell-btc-exact-in', '10000'], ['buy-btc-exact-out', '20000'], ['sell-btc-exact-in', '20000'],
  ]);
  for (const lot of out.lots) {
    const p = lot.point, t = lot.terms, usdc = BigInt(p.usdcRaw);
    const costs = BigInt(lot.adverseUsdcRaw) + BigInt(gas.usdcRaw) + BigInt(lot.marginUsdcRaw);
    assert.equal(p.blockNumber, String(FORK.blockNumber)); assert.equal(p.blockHash, FORK.blockHash);
    assert.ok(BigInt(p.priceImpactBps) <= 100n && BigInt(p.quoterGasEstimate) + 100000n <= 350000n);
    assert.ok(p.observedAtMs - p.readStartedAtMs <= 10000 && out.completedAtMs - p.observedAtMs <= 10000);
    assert.equal(t.quantitySats, p.quantitySats);
    if (p.action === 'buy-btc-exact-out') {
      assert.equal(t.makerSide, 'sell-btc');
      assert.equal(BigInt(t.hedgeLimitUsdcRaw), usdc + BigInt(lot.adverseUsdcRaw));
      assert.equal(BigInt(t.minRevenueDemoRaw), (usdc + costs) * 100n);
    } else {
      assert.equal(t.makerSide, 'buy-btc');
      assert.equal(BigInt(t.hedgeLimitUsdcRaw), usdc - BigInt(lot.adverseUsdcRaw));
      assert.equal(BigInt(t.maxPayoutDemoRaw), (usdc - costs) * 100n);
    }
  }
  const [buy10, sell10, buy20, sell20] = out.lots.map((l: any) => BigInt(l.point.usdcRaw));
  assert.deepEqual([buy10, sell10, buy20, sell20], [5970362n, 5964390n, 11940725n, 11928779n]);

  const toon = run([]);
  assert.equal(toon.status, 0, toon.stderr);
  const decoded = decode(toon.stdout.trim()) as typeof out;
  assert.deepEqual(decoded.lots.map((l: any) => [l.point.action, l.point.quantitySats, l.point.usdcRaw]),
    out.lots.map((l: any) => [l.point.action, l.point.quantitySats, l.point.usdcRaw]));

  assert.match(refusal(run(['--json'], { MAKER_MAX_GAS_USDC_RAW: '111599' })), /gas budget exceeds USDC fee cap/);
  assert.match(refusal(run(['--json'], { MAKER_MAX_FEE_PER_GAS_WEI: String(BigInt(m.baseFeePerGas) - 1n) })), /below pinned block base fee/);
  assert.match(refusal(run(['--json'], { MAKER_MAX_IMPACT_BPS: '0' })), /price impact/);
});
