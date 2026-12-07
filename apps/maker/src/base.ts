// Read/simulation adapter only. There is no wallet client, signer, approval or send path.
import { createPublicClient, http, keccak256, parseAbi, rpcSchema, toHex, type Address, type Hex } from 'viem';
import { FORK, localRpcUrl } from './config.js';
import { ceilDiv, raw } from './price.js';
import type { HedgeAction, QuotePoint, QuoteVenue, VenueManifest } from './ports.js';

// Official v3 Base deployments and bytecode identities observed at the reviewed pinned block.
export const DEPLOYMENT = {
  factory: { address: '0x33128a8fC17869897dcE68Ed026d694621f6FDfD', codeHash: '0x95707a4ac71f20181a63ef7d180e3c625be5d20fc8f6f980befa966bad568132' },
  quoter: { address: '0x3d4e44Eb1374240CE5F1B871ab261CD16335B76a', codeHash: '0xceb5b8bc35e09fc64b1c48c6b920e0d2e37d5710e4f3ef214e1a81f75acee51e' },
  router: { address: '0x2626664c2603336E57B271c5C0b26F421741e481', codeHash: '0x38bd640f47df62b2fd5a6755a63f4976ad847dc9b946ae0d145d21d16bb124e4' },
  usdc: { address: '0x833589fCD6eDb6E08f4c7C32D4f71b54bdA02913', codeHash: '0xa6705a10bb756b5dea144591118be77d7af0c3eee3bf2dfe2583dcb0364fefab' },
  cbbtc: { address: '0xcbB7C0000aB88B473b1f5aFd9ef808440eed33Bf', codeHash: '0x91149353e08445ba77a52bf7e4cef919054027f4ad42812b4314bbaf2abd8b71' },
  pool: { address: '0xfbb6eed8e7aa03b138556eedaf5d271a5e1e43ef', codeHash: '0xee6005c7a98b2bd04deb07f8283a90f61e225b3f005d3014e07f30ba5d14cd78' },
} as const satisfies Record<string, { address: Address; codeHash: Hex }>;

const views = parseAbi([
  'function factory() view returns (address)', 'function decimals() view returns (uint8)',
  'function getPool(address,address,uint24) view returns (address)',
  'function token0() view returns (address)', 'function token1() view returns (address)',
  'function fee() view returns (uint24)', 'function tickSpacing() view returns (int24)',
  'function liquidity() view returns (uint128)',
  'function slot0() view returns (uint160 sqrtPriceX96,int24 tick,uint16 observationIndex,uint16 observationCardinality,uint16 observationCardinalityNext,uint8 feeProtocol,bool unlocked)',
]);
const quoterAbi = parseAbi([
  'function quoteExactOutputSingle((address tokenIn,address tokenOut,uint256 amount,uint24 fee,uint160 sqrtPriceLimitX96) params) returns (uint256 amountIn,uint160 sqrtPriceX96After,uint32 initializedTicksCrossed,uint256 gasEstimate)',
  'function quoteExactInputSingle((address tokenIn,address tokenOut,uint256 amountIn,uint24 fee,uint160 sqrtPriceLimitX96) params) returns (uint256 amountOut,uint160 sqrtPriceX96After,uint32 initializedTicksCrossed,uint256 gasEstimate)',
]);
type AnvilRpc = [{ Method: 'anvil_metadata'; Parameters: []; ReturnType: unknown }];
const same = (a: string, b: string) => a.toLowerCase() === b.toLowerCase();
function requireThat(ok: unknown, message: string): asserts ok {
  if (!ok) throw new Error(message);
}

export interface ForkOrigin { chainId: number; forkChainId: unknown; forkBlockNumber: unknown; forkBlockHash: unknown }
export function assertForkOrigin(s: ForkOrigin) {
  requireThat(s.chainId === FORK.chainId, 'wrong execution chain');
  requireThat(s.forkChainId === FORK.originChainId && s.forkBlockNumber === Number(FORK.blockNumber) && s.forkBlockHash === FORK.blockHash, 'wrong pinned fork origin');
}
export function assertPinnedHead(number: bigint | null, hash: string | null) {
  requireThat(number === FORK.blockNumber && same(hash ?? '', FORK.blockHash), 'fork head moved or differs from the pinned block');
}
export interface VenueIdentity {
  blockHash: string;
  cbbtcDecimals: number; usdcDecimals: number; pool: string; factories: string[];
  token0: string; token1: string; fee: number; tickSpacing: number;
  sqrtPriceX96: bigint; liquidity: bigint; codeHashes: Record<string, string>;
}
export function assertVenueIdentity(s: VenueIdentity) {
  requireThat(same(s.blockHash, FORK.blockHash), 'pinned block hash mismatch');
  requireThat(s.cbbtcDecimals === 8 && s.usdcDecimals === 6, 'token decimals must be cbBTC 8 / USDC 6');
  requireThat(same(s.pool, DEPLOYMENT.pool.address), 'factory getPool mismatch');
  requireThat(s.factories.length === 3 && s.factories.every(f => same(f, DEPLOYMENT.factory.address)), 'pool/quoter/router factory mismatch');
  requireThat(same(s.token0, DEPLOYMENT.usdc.address) && same(s.token1, DEPLOYMENT.cbbtc.address) &&
    s.fee === 500 && s.tickSpacing === 10, 'pool token order, fee or tick spacing mismatch');
  requireThat(s.sqrtPriceX96 > 0n && s.liquidity > 0n, 'uninitialized pool or empty liquidity');
  for (const [key, d] of Object.entries(DEPLOYMENT)) requireThat(same(s.codeHashes[key] ?? '', d.codeHash), `${key}: missing or mismatched bytecode`);
}

/** The metadata read is local-only and checked before fetching any historical contract state. */
export function createBaseVenue(rpcUrl: string): QuoteVenue {
  const client = createPublicClient({ transport: http(localRpcUrl(rpcUrl), { retryCount: 0, timeout: 10000 }), rpcSchema: rpcSchema<AnvilRpc>() });
  let manifest: VenueManifest | undefined;
  const blockNumber = FORK.blockNumber;
  async function assertUnchanged() {
    const head = await client.getBlock({ blockTag: 'latest' });
    assertPinnedHead(head.number, head.hash);
  }
  async function assertLocalForkOrigin() {
    const chainId = await client.getChainId();
    const meta = await client.request({ method: 'anvil_metadata', params: [] });
    if (!meta || typeof meta !== 'object' || !('forkedNetwork' in meta)) throw new Error('local Anvil fork metadata required');
    const fork = meta.forkedNetwork;
    if (!fork || typeof fork !== 'object' || !('chainId' in fork) || !('forkBlockNumber' in fork) || !('forkBlockHash' in fork)) throw new Error('invalid Anvil origin metadata');
    assertForkOrigin({ chainId, forkChainId: fork.chainId, forkBlockNumber: fork.forkBlockNumber, forkBlockHash: fork.forkBlockHash });
  }
  async function readVerifiedVenueAtPin() {
    const block = await client.getBlock({ blockNumber });
    const { baseFeePerGas } = block;
    requireThat(baseFeePerGas != null, 'pinned block is missing baseFeePerGas');
    const contracts: VenueManifest['contracts'] = {};
    for (const [key, d] of Object.entries(DEPLOYMENT)) {
      const code = await client.getCode({ address: d.address, blockNumber });
      requireThat(code && code !== '0x', `${key}: empty bytecode`);
      contracts[key] = { address: d.address, codeHash: keccak256(code) };
    }
    const read = <N extends 'factory' | 'decimals' | 'token0' | 'token1' | 'fee' | 'tickSpacing' | 'liquidity' | 'slot0'>(address: Address, functionName: N) =>
      client.readContract({ address, abi: views, functionName, blockNumber });
    const cbbtcDecimals = await read(DEPLOYMENT.cbbtc.address, 'decimals');
    const usdcDecimals = await read(DEPLOYMENT.usdc.address, 'decimals');
    const pool = await client.readContract({ address: DEPLOYMENT.factory.address, abi: views, functionName: 'getPool', args: [DEPLOYMENT.cbbtc.address, DEPLOYMENT.usdc.address, 500], blockNumber });
    const factories = [];
    for (const d of [DEPLOYMENT.pool, DEPLOYMENT.quoter, DEPLOYMENT.router]) factories.push(await read(d.address, 'factory'));
    const token0 = await read(DEPLOYMENT.pool.address, 'token0');
    const token1 = await read(DEPLOYMENT.pool.address, 'token1');
    const fee = await read(DEPLOYMENT.pool.address, 'fee');
    const tickSpacing = await read(DEPLOYMENT.pool.address, 'tickSpacing');
    const liquidity = await read(DEPLOYMENT.pool.address, 'liquidity');
    const slot0 = await read(DEPLOYMENT.pool.address, 'slot0');
    assertVenueIdentity({ blockHash: block.hash ?? '',
      cbbtcDecimals, usdcDecimals, pool, factories, token0, token1, fee, tickSpacing, liquidity,
      sqrtPriceX96: slot0[0], codeHashes: Object.fromEntries(Object.entries(contracts).map(([k, v]) => [k, v.codeHash])),
    });
    return { blockHash: block.hash!, blockTimestamp: block.timestamp, baseFeePerGas,
      contracts, cbbtcDecimals, usdcDecimals, token0, token1, fee, liquidity, sqrtPriceX96: slot0[0], tickSpacing };
  }
  async function readTokenImplementationRecords() {
    // cbBTC uses EIP-1967; native USDC uses the legacy Zeppelin implementation slot.
    const slots = [toHex(BigInt(keccak256(toHex('eip1967.proxy.implementation'))) - 1n, { size: 32 }), keccak256(toHex('org.zeppelinos.proxy.implementation'))];
    const tokenImplementations: VenueManifest['tokenImplementations'] = {};
    for (const name of ['cbbtc', 'usdc'] as const) {
      for (const slot of slots) {
        const word = await client.getStorageAt({ address: DEPLOYMENT[name].address, slot, blockNumber });
        if (!word || BigInt(word) === 0n) continue;
        requireThat(BigInt(word) < 1n << 160n, `${name}: invalid implementation slot`);
        const address = `0x${word.slice(-40)}` as Address;
        const code = await client.getCode({ address, blockNumber });
        requireThat(code && code !== '0x', `${name}: empty implementation bytecode`);
        tokenImplementations[name] = { address, codeHash: keccak256(code) };
      }
      requireThat(tokenImplementations[name], `${name}: token proxy implementation not found`);
    }
    return tokenImplementations;
  }
  async function verify(): Promise<VenueManifest> {
    manifest = undefined;
    await assertLocalForkOrigin();
    await assertUnchanged();
    const { blockHash, blockTimestamp, baseFeePerGas, contracts, cbbtcDecimals, usdcDecimals,
      token0, token1, fee, liquidity, sqrtPriceX96, tickSpacing } = await readVerifiedVenueAtPin();
    const tokenImplementations = await readTokenImplementationRecords();
    await assertUnchanged();
    manifest = { executionChainId: FORK.chainId, originChainId: FORK.originChainId, blockNumber, blockHash,
      blockTimestamp, baseFeePerGas,
      contracts, tokenImplementations, tokenMetadata: { cbbtcDecimals, usdcDecimals, demoDecimals: 8 },
      poolTokens: { token0, token1, fee }, liquidity, sqrtPriceX96, tickSpacing };
    return manifest;
  }
  async function quote(action: HedgeAction, quantitySats: bigint): Promise<QuotePoint> {
    if (!manifest) throw new Error('verify venue before quoting');
    raw(quantitySats, 'quantity', true);
    if (action !== 'buy-btc-exact-out' && action !== 'sell-btc-exact-in') throw new Error('unsupported hedge action');
    const readStartedAtMs = Date.now();
    const common = { fee: 500, sqrtPriceLimitX96: 0n } as const;
    const result = action === 'buy-btc-exact-out'
      ? (await client.simulateContract({ address: DEPLOYMENT.quoter.address, abi: quoterAbi, functionName: 'quoteExactOutputSingle',
        args: [{ ...common, tokenIn: DEPLOYMENT.usdc.address, tokenOut: DEPLOYMENT.cbbtc.address, amount: quantitySats }], blockNumber })).result
      : (await client.simulateContract({ address: DEPLOYMENT.quoter.address, abi: quoterAbi, functionName: 'quoteExactInputSingle',
        args: [{ ...common, tokenIn: DEPLOYMENT.cbbtc.address, tokenOut: DEPLOYMENT.usdc.address, amountIn: quantitySats }], blockNumber })).result;
    const [usdcRaw, sqrtAfter, initializedTicksCrossed, quoterGasEstimate] = result;
    raw(usdcRaw, 'quoted USDC', true);
    requireThat(sqrtAfter > 0n && quoterGasEstimate > 0n, 'invalid quoter result');
    const before = manifest.sqrtPriceX96 ** 2n, after = sqrtAfter ** 2n;
    const priceImpactBps = ceilDiv((after > before ? after - before : before - after) * 10000n, before);
    return { action, quantitySats, usdcRaw, quoterGasEstimate, priceImpactBps, initializedTicksCrossed,
      blockNumber, blockHash: manifest.blockHash, readStartedAtMs, observedAtMs: Date.now() };
  }
  return { verify, quote, assertUnchanged };
}
