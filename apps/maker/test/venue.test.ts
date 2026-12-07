import { test } from 'node:test';
import assert from 'node:assert/strict';
import { createServer } from 'node:http';
import { once } from 'node:events';
import { assertForkOrigin, assertPinnedHead, assertVenueIdentity, createBaseVenue, DEPLOYMENT, type VenueIdentity } from '../src/base.js';
import { FORK } from '../src/config.js';

export function identity(): VenueIdentity {
  return {
    blockHash: FORK.blockHash,
    cbbtcDecimals: 8, usdcDecimals: 6, pool: DEPLOYMENT.pool.address,
    factories: [DEPLOYMENT.factory.address, DEPLOYMENT.factory.address, DEPLOYMENT.factory.address],
    token0: DEPLOYMENT.usdc.address, token1: DEPLOYMENT.cbbtc.address, fee: 500, tickSpacing: 10,
    sqrtPriceX96: 3243306000000000000000000000n, liquidity: 100000000n,
    codeHashes: Object.fromEntries(Object.entries(DEPLOYMENT).map(([key, d]) => [key, d.codeHash])),
  };
}
test('startup fails closed on wrong chain, pin, route, units, bytecode and liquidity', () => {
  assert.doesNotThrow(() => assertVenueIdentity(identity()));
  for (const patch of [
    { blockHash: '0x00' },
    { cbbtcDecimals: 18 }, { usdcDecimals: 8 }, { pool: DEPLOYMENT.router.address },
    { factories: [DEPLOYMENT.router.address] }, { token0: DEPLOYMENT.cbbtc.address },
    { token1: DEPLOYMENT.usdc.address }, { fee: 3000 }, { tickSpacing: 60 },
    { sqrtPriceX96: 0n }, { liquidity: 0n }, { codeHashes: {} },
  ]) assert.throws(() => assertVenueIdentity({ ...identity(), ...patch }), JSON.stringify(patch, (_, v) => typeof v === 'bigint' ? String(v) : v));
});
test('anvil origin metadata and head must match the pinned fork exactly', () => {
  const origin = { chainId: 31337, forkChainId: 8453, forkBlockNumber: Number(FORK.blockNumber), forkBlockHash: FORK.blockHash };
  assert.doesNotThrow(() => assertForkOrigin(origin));
  for (const patch of [
    { chainId: 8453 }, { forkChainId: 1 }, { forkChainId: '8453' }, { forkBlockNumber: 1 },
    { forkBlockNumber: String(FORK.blockNumber) }, { forkBlockHash: '0x00' }, { forkBlockHash: undefined },
  ]) assert.throws(() => assertForkOrigin({ ...origin, ...patch }), JSON.stringify(patch));
  assert.doesNotThrow(() => assertPinnedHead(FORK.blockNumber, FORK.blockHash));
  assert.throws(() => assertPinnedHead(FORK.blockNumber + 1n, FORK.blockHash), /moved/);
  assert.throws(() => assertPinnedHead(FORK.blockNumber, '0x00'), /moved/);
  assert.throws(() => assertPinnedHead(null, null), /moved/);
});

test('verification refuses missing or null pinned base fees, but accepts zero at the header boundary', async t => {
  const number = `0x${FORK.blockNumber.toString(16)}`;
  let baseFeePerGas: string | null | undefined;
  const server = createServer(async (req, res) => {
    req.setEncoding('utf8');
    let body = '';
    for await (const chunk of req) body += chunk;
    const { id, method, params } = JSON.parse(body);
    const results: Record<string, unknown> = {
      eth_chainId: '0x7a69',
      anvil_metadata: { forkedNetwork: { chainId: 8453, forkBlockNumber: Number(FORK.blockNumber), forkBlockHash: FORK.blockHash } },
      eth_getBlockByNumber: { number, hash: FORK.blockHash, timestamp: '0x1',
        baseFeePerGas: params?.[0] === number ? baseFeePerGas : '0x1' },
      eth_getCode: '0x', // Stop at the first deployment read if the header was accepted.
    };
    res.setHeader('Content-Type', 'application/json');
    res.end(JSON.stringify({ jsonrpc: '2.0', id, result: results[method] }));
  });
  t.after(() => { server.closeAllConnections(); return new Promise<void>(resolve => server.close(() => resolve())); });
  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  const address = server.address();
  assert.ok(address && typeof address === 'object');
  const venue = createBaseVenue(`http://127.0.0.1:${address.port}`);
  for (const fee of [undefined, null]) {
    baseFeePerGas = fee;
    await assert.rejects(venue.verify(), { message: 'pinned block is missing baseFeePerGas' });
  }
  baseFeePerGas = '0x0';
  await assert.rejects(venue.verify(), { message: 'factory: empty bytecode' });
});
