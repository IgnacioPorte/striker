# Maker quote preview (step 0)

`npm run maker:preview` produces one observe-only preview of size-aware cbBTC/native-USDC prices on an isolated Base fork. It never loads the Arkade wallet or signs, publishes, approves, or submits transactions. Node 22+ is required. Install project dependencies with `npm ci`. The maker pins `viem@2.58.10`, which declares the patched `ws@8.23.1` directly without a root override. The lockfile dedupes that same version across viem, `isows`, the Arkade SDK's `ws-electrumx-client`, and `isomorphic-ws`. `apps/maker/test/ws-compat.test.ts` checks that every ws consumer resolves a patched version and exercises the SDK's Electrum client and viem's WebSocket transport against a loopback fixture.

The preview uses the direct Uniswap v3 fee-500 pool on Base. A maker selling BTC needs an **exact-output cbBTC purchase**, paid in USDC. A maker buying BTC needs an **exact-input cbBTC sale**, receiving USDC. Both directions and every configured lot use block **65258086**, hash **0x07e13498ed8a6d5e2ab204b2e7311af097e4967fe5b26c24997b509894064253**. These are historical simulated prices, not current market prices or reserved liquidity.

## Start an isolated fork

Use Anvil **1.10.1**, from the official [Foundry release](https://github.com/foundry-rs/foundry/releases/tag/v1.10.1). Download the platform archive, extract it into a private task directory and use its absolute binary path. No global tool upgrade is needed. Verify `anvil --version` and `anvil --help`. Check that your selected loopback port is unused before starting. Do not reuse another demo's node.

First verify the upstream chain ID is 8453 and that `eth_getBlockByNumber("0x3e3c266", false)` returns the required hash. The following uses the public credential-free PublicNode endpoint. Keep throttling enabled and calls bounded; stop on provider denial or rate limiting.

```sh
anvil --fork-url https://base-rpc.publicnode.com \
  --fork-block-number 65258086 --fork-state-by-number --network base \
  --chain-id 31337 --host 127.0.0.1 --port 18547 --accounts 0 \
  --no-fork-node-info --no-storage-caching --compute-units-per-second 30 \
  --retries 1 --timeout 10000
```

`--no-storage-caching` prevents a shared-home fork cache; Anvil still lazily fetches uncached state and retains in-memory state. A public endpoint's historical retention is not guaranteed. If it cannot serve this block, stop. An explicitly selected alternative is `https://base-mainnet.g.alchemy.com/public`, after verifying the same chain and hash; record that selection. The preview itself accepts only loopback HTTP with literal `127.0.0.1` or `[::1]`, checks local Anvil origin metadata, and has no remote endpoint fallback.

## Run the preview

Copy [observe.env.example](./observe.env.example) to an absolute path outside Git, and replace both valuation times with a current UTC ISO interval lasting at most one hour. The ETH/USDC mark and ceiling are explicit manual paper fixtures; they are not fetched from a price feed. They must remain valid through the whole preview. Run from the repository root:

```sh
MAKER_MODE=observe node --env-file=/absolute/path/rehearsal.env --import tsx apps/maker/src/main.ts --json
MAKER_MODE=observe node --env-file=/absolute/path/rehearsal.env --import tsx apps/maker/src/main.ts
npm run maker:preview -- --help
```

The default format is TOON; `--json` emits JSON. All money, quantities, blocks and rates serialize as decimal strings. Failures emit a structured error with exit 1; unsupported arguments exit 2. These commands force observe mode even if your shell has `MAKER_MODE=reference` set. There is no signer configuration in this path.

The default lots are 10,000 and 20,000 **maker sats**, numerically equal to cbBTC raw units only after confirming cbBTC has 8 decimals. USDC has 6 decimals. Demo USD has 8 decimals and is paper-valued at 100 demo raw units per USDC raw unit. No Arkade asset is fetched or substituted for USDC. Each lot is priced independently. No rate or capacity for the interval between sampled sizes is promised, and no inventory balance or spendable capacity is claimed.

Startup checks the exact block and unchanged fork head, origin/execution chains, all six deployment bytecode hashes, factory pointers, factory `getPool`, pool token order, fee, tick spacing, initialization/liquidity, and token decimals. It resolves both token proxy implementations at the pin, requires nonempty bytecode, and records their addresses and code hashes without comparing them to an allowlist. Output includes this manifest and each quote's block, timing, amount, impact and Quoter gas diagnostic. Both quote directions must succeed; the command refuses the entire preview on any failure.

Pricing uses `bigint`. The buy limit rounds up; sale proceeds round down. Minimum ask revenue adds the adverse-price reserve, gas budget and target margin to the executable buy cost. Maximum bid payout subtracts them from executable sale proceeds. Pool fees and price impact are already in the quote and are not charged again. Nonpositive payouts, u63 overflow, mismatched quote quantities/directions/blocks, excessive price impact, insufficient gas budgets, invalid/expired valuation, slow reads, stale reads and clock regression all refuse output.

Fee fields are **manual conservative rehearsal budgets**, not a complete simulated swap estimate. Execution gas includes at least Quoter gas plus a 100,000-unit overhead allowance; configured L1 data and operator fees are added separately. The pinned block must report a base fee, and the configured fee-per-gas ceiling must cover it. Value the total using the manual ETH ceiling, rounding raw USDC up, and enforce the USDC fee cap. This does not establish actual Base L1/operator fee charging or profitable execution. No receipt, realized P&L, allowance, sender funding or inventory reservation exists in step 0.

Default quote read age is 2,000 ms, including RPC duration and the oldest quote's age when the batch completes. Cold public-RPC fork reads may exceed it. The example explicitly selects **10,000 ms** for this historical rehearsal; refusal still applies if exceeded. This does not turn the historical block timestamp into a fresh market observation. Refreshing read time is not a claim that historical liquidity is live.

## Validation and legacy demo

```sh
npm run check
npm test                       # includes maker offline tests and existing core/web units
npm run test:maker:fork         # requires the real pinned Anvil; never silently skips
```

Fork tests exercise both directions at 10,000 and 20,000 units and verify the recorded historical amounts: at 10,000 units, 5.970362 USDC to buy and 5.964390 USDC from sale; at 20,000 units, 11.940725 USDC to buy and 11.928779 USDC from sale. They also run the executable preview (JSON and TOON) end to end on the fork, check every priced lot's units, cost budget and terms, and confirm real-data refusals for the fee cap, base fee ceiling and impact cap. Their valuation window is a test-only paper fixture. They do not sign or send anything. Offline tests cover pricing/direction/rounding, startup mismatches, stale valuation/reads, fee and impact caps, CLI refusals, and the core maker fee/dust allocations. In the bid allocation fixture, a 10,361-sat deposit pays a 31-sat fee and leaves 10,000 maker sats; 1 bp of user slippage accommodates fee rounding, while zero slippage correctly refuses.

The previous reference maker remains available only with explicit `MAKER_MODE=reference npm run start -w apps/maker`. It has the existing funding/signing/publication behavior and is a separate regtest demo, not the hedged maker. Existing demo/test launchers explicitly select reference mode. Observe mode's composition root dynamically loads only the read/simulation adapter and pure pricing modules. Fill discovery, journal, hedging, signing and publication are later steps and are not implemented here.
