import { test } from 'node:test';
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { fileURLToPath } from 'node:url';
const main = fileURLToPath(new URL('../src/main.ts', import.meta.url));
function run(args: string[], extra: NodeJS.ProcessEnv = {}) {
  const env = Object.fromEntries(Object.entries(process.env).filter(([k]) => !k.startsWith('MAKER_')));
  return spawnSync(process.execPath, ['--import', 'tsx', main, ...args], { env: { ...env, ...extra }, encoding: 'utf8', timeout: 5000 });
}
test('help/version work without config; unknown flags fail before dependencies; default is observe', () => {
  const help = run(['--help']);
  assert.equal(help.status, 0); assert.match(help.stdout, /MAKER_LOTS_SATS/);
  for (const flag of ['-v', '-V', '--version']) {
    const result = run([flag]); assert.equal(result.status, 0); assert.equal(result.stdout.trim(), '0.0.0');
  }
  const bad = run(['--broadcast', '--json']);
  assert.equal(bad.status, 2); assert.equal(JSON.parse(bad.stdout).error.code, 'usage');
  const missing = run(['--json']);
  assert.equal(missing.status, 1); assert.equal(JSON.parse(missing.stdout).error.code, 'preview_refused');
  const live = run(['--json'], { MAKER_MODE: 'hedge-live' });
  assert.equal(live.status, 1); assert.match(JSON.parse(live.stdout).error.message, /observe/);
});
test('a failed local fork read refuses with the sanitized RPC cause', () => {
  const now = Date.now();
  const result = run(['--json'], {
    MAKER_RPC_URL: 'http://127.0.0.1:9/', MAKER_ETH_USDC_RAW_PER_ETH: '3000000000', MAKER_ETH_USDC_CEILING_RAW_PER_ETH: '3100000000',
    MAKER_VALUATION_OBSERVED_AT: new Date(now - 60000).toISOString(), MAKER_VALUATION_VALID_UNTIL: new Date(now + 1800000).toISOString(),
  });
  assert.equal(result.status, 1);
  const { error } = JSON.parse(result.stdout);
  assert.equal(error.code, 'preview_refused');
  assert.match(error.message, /^local fork read or simulation failed: HTTP request failed/);
  assert.doesNotMatch(error.message, /127\.0\.0\.1|URL/);
});
