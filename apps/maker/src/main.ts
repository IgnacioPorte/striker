// Composition root: the default path cannot load Arkade keys, funding or publication code.
import { readFileSync } from 'node:fs';

const args = process.argv.slice(2);
if (args.length === 1 && ['-v', '-V', '--version'].includes(args[0]!)) {
  console.log(JSON.parse(readFileSync(new URL('../package.json', import.meta.url), 'utf8')).version);
} else if (args.length === 1 && args[0] === '--help') {
  console.log(`Preview historical Base cbBTC/USDC hedge prices for discrete maker lots. Default: observe.
Usage: npm run maker:preview -- [--json | --help | --version]
Flags: --json emits JSON instead of TOON; no signing, publication or swap flags exist.
Environment:
  MAKER_RPC_URL                 loopback Anvil URL (default http://127.0.0.1:18547)
  MAKER_LOTS_SATS               1-8 distinct positive integer lots (default 10000,20000)
  MAKER_ETH_USDC_RAW_PER_ETH     required manual mark, raw USDC per ETH (6 decimals)
  MAKER_ETH_USDC_CEILING_RAW_PER_ETH required conservative mark >= manual mark
  MAKER_VALUATION_OBSERVED_AT / MAKER_VALUATION_VALID_UNTIL required UTC ISO times, <=1 hour validity
  MAKER_SLIPPAGE_BPS / MAKER_MARGIN_BPS / MAKER_MAX_IMPACT_BPS defaults 10 / 20 / 100
  MAKER_MAX_READ_AGE_MS          default 2000; at most 60000 for historical rehearsal
  MAKER_GAS_UNITS / MAKER_MAX_FEE_PER_GAS_WEI defaults 350000 / 100000000
  MAKER_L1_DATA_FEE_WEI / MAKER_OPERATOR_FEE_WEI defaults 1000000000000 / 0
  MAKER_MAX_GAS_USDC_RAW         fee cap, default 200000
Examples:
  npm run maker:preview -- --help
  MAKER_MODE=observe node --env-file=/absolute/path/rehearsal.env --import tsx apps/maker/src/main.ts --json
See apps/maker/README.md for the fixed block, Anvil setup and explicit legacy reference mode.`);
} else {
  const json = args.includes('--json');
  const emit = async (value: unknown) => {
    const normalized = JSON.parse(JSON.stringify(value, (_, v) => typeof v === 'bigint' ? v.toString() : v));
    console.log(json ? JSON.stringify(normalized, null, 2) : (await import('@toon-format/toon')).encode(normalized));
  };
  if (args.length > 1 || args.some(arg => arg !== '--json')) {
    await emit({ error: { code: 'usage', message: 'unknown argument; valid flags: --json, --help, -v, -V, --version' }, help: 'npm run maker:preview -- --help' });
    process.exitCode = 2;
  } else if (process.env.MAKER_MODE === 'reference' && args.length === 0) {
    // Existing regtest demo only; never imported by observe mode.
    await import('./reference-maker.js');
  } else {
    try {
      const { loadObserveConfig } = await import('./config.js');
      const config = loadObserveConfig();
      const { createBaseVenue } = await import('./base.js');
      const { previewLots } = await import('./preview.js');
      await emit(await previewLots(createBaseVenue(config.rpcUrl), config));
    } catch (error) {
      const message = !(error instanceof Error) ? 'preview failed'
        : 'shortMessage' in error && typeof error.shortMessage === 'string' ? `local fork read or simulation failed: ${error.shortMessage}`
        : error.message;
      await emit({ error: { code: 'preview_refused', message }, help: 'npm run maker:preview -- --help' });
      process.exitCode = 1;
    }
  }
}
