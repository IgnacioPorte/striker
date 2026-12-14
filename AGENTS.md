# Instructions for agents working on Striker

These are standing decisions. Follow them in every change, and raise a conflict with the user
instead of working around one.

## Keep external dependencies to a minimum (TypeScript and Rust)

Every dependency is attack surface, upgrade work and supply-chain risk, and Striker moves money.

- Before adding a package or crate, check whether the standard library, a dependency we already
  have, or a few lines of our own code would do. Add one only when it saves real, risky work
  (cryptography, Bitcoin/Ark primitives, protocol clients), not for convenience.
- When a new dependency is warranted, name it in the commit message or PR description with the
  reason and the alternatives considered.
- Prefer small, audited, low-dependency libraries (e.g. `@noble/*`, `@scure/*`) over frameworks,
  and check what a candidate pulls in transitively, not just the package itself.
- Pin exact versions (no `^`/`~` ranges in `package.json`; commit lockfiles: `package-lock.json`,
  `Cargo.lock`).
- Exception: Ark Labs' and our own Ark SDKs (`arkade-os/rust-sdk` crates such as `ark-core`,
  `ark-rest`, `ark-script`) are our code too, so a crate may depend on a git commit of them
  (`git` + full `rev`, never a branch) to pick up a fix before it is released. Pin all of them to
  the same commit once, in `[workspace.dependencies]`, use only commits merged to `master`, and
  move back to a crates.io release once one contains what we need.
- Removing a dependency is always welcome; mention it when you do.

## Architecture

- **Striker (server) and the maker are written in Rust.** The taker side is a TypeScript SDK;
  SDKs in other languages may follow.
- **arkd co-signs covenants directly; the separate Arkade emulator is out of scope.** Build and
  test for arkd only (`[server, server⊕script]` leaves) and serve only
  `asset-swap-directed-nonce-v2` to Intents clients. Ark Labs is retiring the emulator: their
  solver serves nonce-v2 since intent-solver v0.8.0, and ts-sdk #1359 removes the emulator-era
  `asset-swap-directed` / `-nonce` contracts once their wallet drops its emulator pin. Do not add
  emulator support or emulator-only tests; the emulator paths in `spike/` (incl. the `'both'`
  offer tree) are historical and are not to be carried into new code.
- Covenant scripts must not diverge between Rust and TypeScript: one definition, shared by both,
  checked against golden vectors.
- Test through external interfaces (Striker's API, Nostr, arkd/indexer), so tests survive
  rewrites. Each test run starts from fresh keys and does not rely on regtest wallet leftovers.

## Code quality

Every change leaves these green; CI (`.github/workflows/ci.yml`) checks all but the harness.

- **Formatting is dprint's** (`dprint.json`): TypeScript, Rust (nightly rustfmt via
  `scripts/rustfmt-nightly.sh`, options in `rustfmt.toml`), JSON, Markdown, TOML. Run
  `npm run fmt` before committing; never hand-format against it. Generated files
  (`contracts/offer.json`, `contracts/vectors/`) and the historical `spike/` are excluded.
- **Lints:** `npm run lint` (dprint check, `tsc`, `cargo clippy --all-targets --all-features -- -D warnings`). The workspace lints in `Cargo.toml` deny `unwrap` outside tests; library code returns
  errors. Don't silence a lint without a comment saying why.
- **TypeScript is strict** (`strict`, `noUncheckedIndexedAccess`); no `any` in new library code
  except at a documented SDK boundary.
- **Tests:** `npm test` and `cargo test` (offline, both loaders against the vectors), and
  `npm run harness` against regtest for anything touching covenants, settlement or the API.
