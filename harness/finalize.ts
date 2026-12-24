import assert from 'node:assert/strict';
import { once } from 'node:events';
import { connect, createServer, type IncomingHttpHeaders } from 'node:http2';

/** Hold Striker's FinalizeTx, then temporarily withhold one indexer RPC on restart.
 * Forward everything else unchanged. The test's own indexer always goes directly to arkd. */
export async function holdFinalize(arkUrl: string) {
  const target = new URL(arkUrl);
  assert.equal(target.protocol, 'http:');
  assert.ok(['127.0.0.1', 'localhost', '[::1]'].includes(target.hostname));
  const arkd = connect(target);
  const server = createServer();
  let pending: (() => void) | undefined;
  let unavailable: string | undefined;
  server.on('stream', (stream, headers) => {
    const forward = () => {
      const rpc = arkd.request({ ...headers, ':authority': target.host });
      let trailers: IncomingHttpHeaders = {};
      rpc.on('response', response => stream.respond(response, { waitForTrailers: true }));
      rpc.on('trailers', t => trailers = t);
      stream.on('wantTrailers', () => stream.sendTrailers(trailers));
      stream.on('close', () => rpc.close());
      stream.pipe(rpc).pipe(stream);
    };
    if (headers[':path'] === '/ark.v1.ArkService/FinalizeTx') {
      assert.equal(pending, undefined, 'only one settlement');
      pending = forward;
    } else if (unavailable && headers[':path'] === `/ark.v1.IndexerService/${unavailable}`) {
      stream.respond({
        ':status': 200,
        'content-type': 'application/grpc',
        'grpc-status': '14',
        'grpc-message': 'indexer unavailable',
      });
      stream.end();
    } else forward();
  });
  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  const addr = server.address();
  assert.ok(addr && typeof addr !== 'string');
  return {
    arkUrl: `http://127.0.0.1:${addr.port}`,
    pending: () => pending,
    delayEvidence(method?: 'GetVirtualTxs' | 'GetVtxoChain') {
      unavailable = method;
    },
    close() {
      server.close();
      arkd.destroy();
    },
  };
}
