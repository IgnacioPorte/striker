import { test } from 'node:test';
import assert from 'node:assert/strict';
import { loadObserveConfig } from '../src/config.js';

export const fixtureEnv = {
  MAKER_ETH_USDC_RAW_PER_ETH: '3000000000', MAKER_ETH_USDC_CEILING_RAW_PER_ETH: '3100000000',
  MAKER_VALUATION_OBSERVED_AT: '2026-12-02T20:00:00Z', MAKER_VALUATION_VALID_UNTIL: '2026-12-02T21:00:00Z',
};
test('config admits only discrete positive integer lots on a credential-free local fork', () => {
  const c = loadObserveConfig(fixtureEnv);
  assert.deepEqual(c.lotsSats, [10000n, 20000n]);
  for (const patch of [
    { MAKER_MODE: 'hedge-live' }, { MAKER_RPC_URL: 'https://base-rpc.publicnode.com' },
    { MAKER_RPC_URL: 'http://user:secret@127.0.0.1:18547' }, { MAKER_RPC_URL: 'http://127.0.0.1:18547/?key=secret' },
    { MAKER_LOTS_SATS: '0' }, { MAKER_LOTS_SATS: '1.5' }, { MAKER_LOTS_SATS: '-1' },
    { MAKER_LOTS_SATS: '9007199254740993,9007199254740993' }, { MAKER_LOTS_SATS: '9223372036854775808' },
    { BASE_FORK_BLOCK: '65258087' }, { BASE_FORK_BLOCK_HASH: '0x00' }, { LOCAL_FORK_CHAIN_ID: '8453' },
    { MAKER_DEMO_DECIMALS: '6' }, { MAKER_SLIPPAGE_BPS: '10000' }, { MAKER_MAX_READ_AGE_MS: 'NaN' },
    { MAKER_VALUATION_VALID_UNTIL: 'tomorrow' },
  ]) assert.throws(() => loadObserveConfig({ ...fixtureEnv, ...patch }), JSON.stringify(patch));
  assert.throws(() => loadObserveConfig({}));
});
