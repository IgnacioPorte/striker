import { test } from 'node:test';
import assert from 'node:assert/strict';
import { createRequire } from 'node:module';
import type { AddressInfo } from 'node:net';
import { createPublicClient, webSocket } from 'viem';

const rootRequire = createRequire(import.meta.url);
const sdkRequire = createRequire(rootRequire.resolve('@arkade-os/sdk'));
const electrumRequire = createRequire(sdkRequire.resolve('ws-electrumx-client'));
const viemRequire = createRequire(rootRequire.resolve('viem'));
const isowsRequire = createRequire(viemRequire.resolve('isows'));

type FixtureSocket = { on(event: 'message', listener: (raw: unknown) => void): void; send(data: string): void; terminate(): void };
type FixtureServer = {
  once(event: 'listening', listener: () => void): void;
  on(event: 'connection', listener: (socket: FixtureSocket) => void): void;
  address(): AddressInfo; clients: Set<FixtureSocket>; close(callback: () => void): void;
};
type WsModule = { WebSocketServer: new (options: { host: string; port: number }) => FixtureServer };

const PATCHED = [8, 23, 0];
function atLeastPatched(version: string) {
  const parts = version.split('.').map(Number);
  for (let i = 0; i < 3; i++) if (parts[i] !== PATCHED[i]) return parts[i]! > PATCHED[i]!;
  return true;
}

test('every ws consumer resolves a version patched for GHSA-37g9-w4hg-h9qr (>=8.23.0)', () => {
  for (const [consumer, req] of [['ws-electrumx-client', electrumRequire], ['viem', viemRequire], ['viem/isows', isowsRequire]] as const) {
    const { version } = req('ws/package.json') as { version: string };
    assert.ok(atLeastPatched(version), `${consumer} resolves ws ${version}`);
  }
});

test('Arkade SDK electrum client and viem websocket transport work on loopback with the resolved ws', { timeout: 10000 }, async () => {
  const { WebSocketServer } = electrumRequire('ws') as WsModule;
  const server = new WebSocketServer({ host: '127.0.0.1', port: 0 });
  await new Promise<void>(resolve => server.once('listening', resolve));
  server.on('connection', socket => socket.on('message', raw => {
    const request = JSON.parse(String(raw)) as { id: number; method: string };
    if (request.method === 'eth_chainId') socket.send(JSON.stringify({ jsonrpc: '2.0', id: request.id, result: '0x7a69' }));
    else socket.send(JSON.stringify({ jsonrpc: '2.0', id: request.id, result: ['fixture-electrum', '1.4'] }) + '\n');
  }));
  const url = `ws://127.0.0.1:${server.address().port}`;
  try {
    const { ElectrumWS } = electrumRequire('ws-electrumx-client') as typeof import('ws-electrumx-client');
    const electrum = new ElectrumWS(url, { reconnect: false });
    assert.deepEqual(await electrum.request('server.version', 'striker', '1.4'), ['fixture-electrum', '1.4']);
    await electrum.close('done');

    const client = createPublicClient({ transport: webSocket(url, { retryCount: 0 }) });
    assert.equal(await client.getChainId(), 31337);
    (await client.transport.getRpcClient()).close();
  } finally {
    for (const socket of server.clients) socket.terminate();
    await new Promise<void>(resolve => server.close(resolve));
  }
});
