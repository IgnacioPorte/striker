// Regenerates Striker's copy of Ark Labs' Intents deposit contract and its golden vector from the
// pinned `@arkade-os/swap` (package.json here), so the Rust Striker spends exactly what Taker A funds:
//
//   (cd harness/actors/taker-a && npm ci && node gen-contracts.mjs)
//
// writes
//   contracts/intents/asset-swap-directed-nonce.json         the arkadec artifact, as the package ships it
//   contracts/vectors/asset-swap-directed-nonce-v2.json      the package's own `offerVtxoScript` output
//
// `asset-swap-directed-nonce-v2` is that artifact with arkd as the only operator key (`fulfill` is
// `[taker, server⊕script]`) plus the SDK's exit leaf `<exit delay> CSV DROP <user> CHECKSIG`.
// The package does not export the artifact, so it is read from the bundled object literal.
import { asset } from '@arkade-os/sdk';
import { assetRfqNonce, offerVtxoScript } from '@arkade-os/swap/protocol';
import { schnorr } from '@noble/curves/secp256k1.js';
import { readdirSync, readFileSync, writeFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';

const VERSION = 'asset-swap-directed-nonce-v2';
const ROOT = fileURLToPath(new URL('../../../', import.meta.url));
const DIST = fileURLToPath(new URL('./node_modules/@arkade-os/swap/dist/', import.meta.url));
const pkg = JSON.parse(readFileSync(`${DIST}../package.json`, 'utf8'));

function artifact() {
  const marker = 'var asset_swap_directed_nonce_default = ';
  for (const f of readdirSync(DIST).filter(f => f.endsWith('.js'))) {
    const text = readFileSync(DIST + f, 'utf8');
    const start = text.indexOf(marker);
    if (start < 0) continue;
    const end = text.indexOf('\n};\n', start);
    // The literal is plain data (strings, numbers, arrays, objects) emitted by the bundler.
    return Function(`"use strict"; return (${text.slice(start + marker.length, end + 2)});`)();
  }
  throw new Error('asset_swap_directed_nonce artifact not found in the package');
}

const hex = b => Buffer.from(b).toString('hex');
const key = n => schnorr.getPublicKey(new Uint8Array(32).fill(n));
const user = key(111), receiver = key(114), taker = key(112), server = key(2);
const pkScript = new Uint8Array([0x51, 0x20, ...receiver]);
const assetId = Array.from({ length: 32 }, (_, i) => (i + 1).toString(16).padStart(2, '0')).join('') + '0100';
const wantAmount = 5_000_000_000n;
const exitDelay = { type: 'seconds', value: 1536n }; // what `createOffer` passes: arkd's exit delay
const rfqId = 'ab'.repeat(32);
const nonce = assetRfqNonce(rfqId);
const s = offerVtxoScript(
  {
    wantAmount,
    wantAsset: asset.AssetId.fromString(assetId),
    makerPkScript: pkScript,
    makerPublicKey: user,
    emulatorPubkey: key(9), // ignored by nonce-v2
    taker,
    exitDelay,
    nonce,
  },
  server,
  VERSION,
);
const leaf = name => hex(s.functionByName(name).leafScript);

const a = artifact();
writeFileSync(
  `${ROOT}contracts/intents/asset-swap-directed-nonce.json`,
  JSON.stringify(a, null, 2) + '\n',
);
writeFileSync(
  `${ROOT}contracts/vectors/${VERSION}.json`,
  JSON.stringify(
    {
      source: `${pkg.name}@${pkg.version} offerVtxoScript (${VERSION})`,
      inputs: {
        receiver: hex(receiver),
        user: hex(user),
        taker: hex(taker),
        server: hex(server),
        assetId,
        wantAmount: wantAmount.toString(),
        exitDelaySeconds: exitDelay.value.toString(),
        rfqId,
        nonce: hex(nonce),
      },
      pkScript: hex(s.pkScript),
      fulfillArkadeScript: hex(s.functionByName('fulfill').arkadeScript),
      leaves: Object.fromEntries(s.compiled.map(f => [f.name, leaf(f.name)])),
      leafOrder: s.compiled.map(f => f.name),
    },
    null,
    2,
  ) + '\n',
);
console.log(
  `wrote the ${a.contractName} artifact (${a.codeHash}) and the ${VERSION} vector from ${pkg.name}@${pkg.version}`,
);
