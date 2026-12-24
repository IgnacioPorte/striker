# Harness

Black-box tests for Striker. The harness starts the system under test (SUT) as a process and
reaches it only through external interfaces: the launch contract ([sut.ts](./sut.ts)), Nostr RFQ,
and arkd with its indexer. It imports no Striker code, only the shared contract definitions in
[contracts/](../contracts), so the same suite runs against any implementation. The default SUT is
the Rust Striker ([crates/striker](../crates/striker)); `STRIKER_SUT` names another, e.g. the
historical spike adapter (`spike/serve.ts`: Taker A only, one deposit at a time).

```sh
npm run regtest -- start                  # Ark Labs' arkade-regtest, pinned; arkd ≥ v0.9.27
(cd harness/actors/taker-a && npm ci)     # once: Taker A's own pinned dependencies
npm run harness                           # builds the Rust SUT and striker-maker; starts strfry and Postgres in Docker if needed
STRIKER_SUT='["./target/release/striker-sut"]' npm run harness   # another SUT
STRIKER_DATABASE_URL=postgres://user:pw@host:5432 npm run harness  # another Postgres server
node --conditions=striker-source --import tsx --test harness/tests/40-taker-b.test.ts  # one scenario (after building the SUT)
(cd harness/actors/taker-a && node gen-contracts.mjs)              # after bumping @arkade-os/swap: refresh their deposit contract
```

To include the legacy upgrade regression in 46, set `STRIKER_LEGACY_MAKER_BIN` to the absolute
path of a `striker-maker` built before accounting (e.g. `acc1729`). Only that test starts the old
binary. It restarts it with the post-fill balances, then runs the current maker on the same store
without the reporting feed and finally reconnects for replay.

## Pieces

| File                                     | What                                                                                                                                                                                                                           |
| ---------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| [env.ts](./env.ts)                       | The regtest world: arkd version check, relay, Postgres, faucet, fresh keys, a bank that issues the test asset, indexer views.                                                                                                  |
| [sut.ts](./sut.ts)                       | The launch contract and `launch()`: config in, `wallets` → harness funds them → `ready` with the solver key and each maker's offer address.                                                                                    |
| [actors/maker.ts](./actors/maker.ts)     | The standalone maker (`striker-maker`, [crates/maker](../crates/maker)) as its own process: config file and SQLite store in a test directory, so it can be restarted.                                                          |
| [actors/rfq.ts](./actors/rfq.ts)         | A bare Intents RFQ client (Nostr, NIP-44) that funds nothing itself: the test pays its deposit late, short, or with assets.                                                                                                    |
| [actors/taker-a.ts](./actors/taker-a.ts) | Taker A: Ark Labs' Intents client (`@arkade-os/swap`, own lockfile) on its defaults, so `asset-swap-directed-nonce-v2` with arkd as co-signer. `gen-contracts.mjs` copies their deposit contract and vector into `contracts/`. |
| [process.ts](./process.ts)               | Runs a child process that reports JSON events per line.                                                                                                                                                                        |
| [tx.ts](./tx.ts)                         | Hand-built Arkade transactions (asset packet, covenant witnesses), submitted straight to arkd; `refusedByCovenant`.                                                                                                            |
| [tests/](./tests)                        | Scenarios.                                                                                                                                                                                                                     |

## Postgres

Striker keeps its state in Postgres (`databaseUrl` in the launch config, [sut.ts](./sut.ts)). The
harness starts its own server, `striker-harness-postgres` (`postgres:17.11-alpine`, data in
tmpfs, `127.0.0.1:55432`), the way it starts strfry: a separate container, not part of the regtest
stack, so `npm run regtest` neither needs nor touches it, and stopping it loses nothing a later run
needs. `STRIKER_DATABASE_URL` names another server instead (a URL without a database name). Every
launch gets a database of its own, `striker_<random>`, which the SUT creates and `stop()` drops
again (on the harness's server only); a test restarts Striker with `stop({ keepDatabase: true })`
and a launch with the same `databaseUrl` and Striker key (80).

## Rules

- **Outcomes are checked on arkd's indexer,** not taken from the SUT: what the client received,
  what each maker's offer sold and was paid, against the maker's own price.
- **Fresh keys every run.** Makers, takers, Striker and the asset issuer get new keys and are funded
  from the faucet; nothing depends on what an earlier run left behind.
- **Goals not met yet are `todo` tests, not skipped ones.** They run and must fail for the stated
  reason (e.g. two fills where one was required), so they turn green when the rewrite gets there.

## Scenarios

| Test                                                                                                           | Status against the default SUT              |
| -------------------------------------------------------------------------------------------------------------- | ------------------------------------------- |
| **10 Taker A**                                                                                                 |                                             |
| Taker A alone: quote over Nostr, deposit, settled by arkd                                                      | passes                                      |
| Two Taker A at once against one maker settle in one transaction                                                | passes                                      |
| Two makers: Taker A is quoted the better price                                                                 | passes                                      |
| **20 Attacks** (a malicious taker holding a genuine maker quote; each refused by arkd on the maker's input)    |                                             |
| The maker's `offerAddress` is `contracts/offer.ark` for its key, epoch and asset                               | passes                                      |
| Control: an honest fill built by the harness settles                                                           | passes                                      |
| Underpaying the maker by one sat                                                                               | refused: price check                        |
| A quote not signed by the maker; a maker quote for another epoch                                               | refused: `OP_CHECKSIGFROMSTACK`             |
| An expired quote; below `min_fill`; below the floor                                                            | refused: each at its own check              |
| The maker's change sent anywhere but the offer                                                                 | refused: `OP_TUNNEL` (script not preserved) |
| Two coins of one offer counting one change output (index pairing)                                              | refused on input 1                          |
| **30 Renew** (the harness plays Striker; arkd is the only co-signer)                                           |                                             |
| Striker renews an offer through a batch: same script, value and assets, later expiry                           | passes                                      |
| A renewal that pays arkd `maxFee` sats (renewed output that much short): same script and assets, later expiry  | passes                                      |
| Striker asks arkd for the renewal fee and deletes a registered renewal; an unsigned deletion is refused        | passes                                      |
| Renewal with an extra output for Striker, within `maxFee`                                                      | refused at registration: two outputs only   |
| Renewal paying `maxFee` + 1                                                                                    | refused at registration: the value check    |
| Renewal to another script, assets − 1                                                                          | refused at registration: `OP_TUNNEL`        |
| An onchain output; another cosigner; an extra cosigner; before the window                                      | refused: each at its own check              |
| A renewal proof Striker did not sign                                                                           | refused: no signature                       |
| An offchain spend through the renew leaf                                                                       | refused: no intent message                  |
| **35 Striker renews** (the SUT renews by itself, its window opened to a week; outcomes on the indexer)         |                                             |
| Striker renews a resting offer: new outpoint, same script and assets, value − fee (0 on regtest), later expiry | passes                                      |
| The renewed coin stays fillable: the book shows it and Taker B's fill spends it                                | passes                                      |
| An order placed while the offer renews (out of the book) fills after the renewal, on the renewed coin          | passes                                      |
| **40 Taker B** (the TypeScript taker SDK over the Striker API, docs/api.md)                                    |                                             |
| Taker B alone: order, the SDK checks and signs, arkd settles                                                   | passes                                      |
| Taker A and Taker B at once against one maker, in one transaction                                              | passes                                      |
| Two makers: Taker B fills at the better price                                                                  | passes                                      |
| A taker that never signs is dropped; the round settles without it                                              | passes                                      |
| **45 Maker** (`striker-maker` against the API, `POST /v1/offers`)                                              |                                             |
| A restarted maker resumes its offer from its store (new Striker, empty wallet); a new price is re-signed       | passes                                      |
| **46 Maker accounting** (ordinary maker, read-only SQLite assertions and an independent indexer)               |                                             |
| Partial fill; restart between submission and settlement; delayed evidence and timeout without the book         | passes                                      |
| Inconsistent synthetic report stops quoting across restart; a failed attempt cannot hide a later sale          | passes                                      |
| Two missed fills under an unacknowledged quote; offline renewal fee, depletion and late replay                 | passes                                      |
| **50 Failures** (Taker A as a bare RFQ client, `actors/rfq.ts`, so it can misfund deposits)                    |                                             |
| An RFQ beyond the liquidity is refused; a live quote reserves its units; control: a bare deposit settles       | passes                                      |
| A deposit funded after `valid_until` is not filled; its reservation is released                                | passes                                      |
| A deposit below the quote, or carrying assets, is not filled; Striker keeps serving                            | passes                                      |
| An overpaid deposit is filled; the excess goes back to the client on its payout                                | passes                                      |
| A maker quote lapses (round held by a silent taker) before a funded deposit fills: it fails, unfilled          | passes                                      |
| A taker double-spends its coin after signing: arkd refuses, Striker drops it and rebuilds; later rounds settle | passes                                      |
| A maker's offer spent elsewhere leaves the book; Taker B fills and Taker A is quoted at the other maker        | passes                                      |
| **60 Malicious Striker** (the SUT's test-only `malicious` flag, [sut.ts](./sut.ts); Taker B via the SDK)       |                                             |
| Underpays the asset 10 %; change 1 000 sats short; payout redirected to Striker; no taker output               | the SDK refuses; coin unspent; then honest  |
| Control per mode: a taker that signs without checking is shortchanged by arkd                                  | passes (the attack is real)                 |
| **70 Covenant paths** (the harness holds the maker key and builds the offers; no SUT)                          |                                             |
| sellBtc fills a pure-sats offer (no units of the asset), then change that holds some                           | passes                                      |
| sellBtc: one unit under the price; below `min_fill`; below the floor; an expired quote                         | refused: each at its own `OP_VERIFY`        |
| sellBtc: a quote signed for the buyBtc side                                                                    | refused: `OP_CHECKSIGFROMSTACK`             |
| sellBtc: change sent elsewhere, or at another output index                                                     | refused: `OP_TUNNEL` (script not preserved) |
| sellBtc: two coins of one offer counting one change output                                                     | refused on input 1                          |
| buyBtc with `sold × rate_num` > 2^64: one sat short refused, exact fill settles                                | passes                                      |
| Owner leaf: the maker withdraws with arkd co-signing; without the maker's signature                            | passes; refused                             |
| **80 Restart** (Striker launched again with the same key and database, without its makers)                     |                                             |
| Offers come back; deposits settled before, funded just before, during and after the stop all fill              | passes                                      |
| A live quote's reservation and its status survive the restart                                                  | passes                                      |
| **Exit** (`npm run harness:exit`, [slow/exit.test.ts](./slow/exit.test.ts): ~30 min of wall clock)             |                                             |
| An offer coin unrolled to L1; the exit leaf refused before the delay, spent by the maker alone after it        | passes                                      |

`HARNESS_DEBUG=1` prints each refusal arkd returned (opcode and position).

The exit test is not part of `npm run harness`: the exit delay is BIP68 time (1536 s), judged by
the median time of past blocks, so it waits in real time and mines a block a minute. On a shared
stack run it as `HARNESS_LOCK=/tmp/striker-harness.lock npm run harness:exit` (not under an outer
`flock`): it then holds the lock only while it broadcasts and mines.

The SDK's refusals of a malicious Striker are tested offline (`sdk/ts/test/check.test.ts`) and end
to end (60) through the `malicious` launch flag, which only the SUT built with the test-only cargo
feature `misbehave` accepts (`npm run harness` builds it so). Unhappy Taker A paths are
scenarios in 50.
