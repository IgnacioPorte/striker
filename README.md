# Striker

The headless exchange for Bitcoin: one matching engine for any market, with every trade settled
non-custodially on Arkade. Striker has no app and no frontend; wallets, brokers and trading venues
integrate it, own their users and keep the fees. Makers rest liquidity in offer covenants with signed
quotes; Striker matches takers against the book and settles many takers against many makers in one
atomic Arkade transaction. Striker never holds funds and cannot change trade terms. It also acts as
a solver for Arkade Intents (`asset-swap-directed-nonce-v2` over Nostr RFQ).

See [DESIGN.md](./DESIGN.md) for the design, [AGENTS.md](./AGENTS.md) for the standing engineering
decisions, and [spike/](./spike) for the covenant spike and its findings.

## Status: rewrite

The TypeScript PoC is archived (below). The rewrite, in order:

1. **Harness** (TypeScript): a regtest stack as close to Ark Labs' own as possible, driving Striker
   only through its external interfaces (its API, Nostr RFQ, arkd and the indexer). Proven green
   against the spike before new code exists. Done: [harness/](./harness).
2. **Contracts** in Arkade Language (`.ark`), compiled to artifacts that Rust and TypeScript both
   load, checked against golden vectors. Done: [contracts/](./contracts) (fill, renew, owner,
   exit) and the Rust loader in [crates/contracts](./crates/contracts).
3. **Striker API spec**, then the **TypeScript taker SDK**.
4. **Striker server and maker in Rust**, built against the harness.

## Run the spike

```sh
npm install
(cd spike/intents-client && npm ci)  # Ark Labs' Intents client, for the Nostr end-to-end test
npm run regtest -- start             # arkd v0.9.27 + emulator + explorer (pinned arkade-regtest)
npm run spike                        # covenant spike suite
npm run check                        # types
npm test && cargo test               # contracts: artifact, TypeScript and Rust loaders vs vectors
npm run harness                      # black-box suite (see harness/README.md)
```

## History

- The TypeScript v2 PoC (`apps/striker`, `apps/maker`, `apps/web`, `packages/core`) and the spike
  as merged are archived at the `archive/poc-v2` tag (`git switch --detach archive/poc-v2`).
- The first TypeScript PoC is archived at `archive/poc-v1`. Earlier milestones remain tagged
  (`poc-three-message-baseline`, `poc-intent-v1-working`, …).
