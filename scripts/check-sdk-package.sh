#!/usr/bin/env bash
# Packs the taker SDK and installs the tarball into an empty project outside the repo, as an outside
# client would, then imports it without the `striker-source` condition and type-checks a consumer
# against the shipped types. In-repo checks resolve the SDK to its sources and the repo's
# node_modules, so they miss an undeclared dependency or a broken `exports`, `files` or build.
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
work=$(mktemp -d)
had_dist=$([ -d "$root/sdk/ts/dist" ] && echo 1 || echo 0)
cleanup() {
    cd "$root"
    rm -rf "$work"
    if [ "$had_dist" = 0 ]; then rm -rf "$root/sdk/ts/dist"; fi
}
trap cleanup EXIT

(cd "$root" && npm pack -w sdk/ts --pack-destination "$work" --silent >/dev/null)
mkdir "$work/consumer"
cd "$work/consumer"
echo '{ "name": "consumer", "private": true, "type": "module" }' >package.json
npm install --no-audit --no-fund --silent "$work"/satora-striker-sdk-*.tgz

node --input-type=module -e "
const sdk = await import('@satora/striker-sdk');
for (const name of ['trade', 'StrikerClient', 'checkFill', 'signOrder', 'verifyOrder']) {
  if (typeof sdk[name] !== 'function') throw new Error('@satora/striker-sdk does not export ' + name);
}"

cat >consumer.ts <<'TS'
import { BTC, type Order, trade, type TradeParams, verifyOrder } from '@satora/striker-sdk';
export const run: (p: TradeParams) => ReturnType<typeof trade> = trade;
export const check = (o: Order): boolean => verifyOrder(o) && o.market.base === BTC;
TS
cat >tsconfig.json <<'JSON'
{
  "compilerOptions": {
    "strict": true,
    "noEmit": true,
    "target": "es2022",
    "lib": ["es2022", "esnext.disposable", "dom"],
    "module": "nodenext",
    "moduleResolution": "nodenext",
    "types": []
  },
  "files": ["consumer.ts"]
}
JSON
"$root/node_modules/.bin/tsc" -p tsconfig.json
echo "@satora/striker-sdk packs, installs, imports and type-checks"
