# striker-maker

A standalone Striker maker. It holds a plain Ark wallet, moves liquidity into one offer covenant
per asset (`contracts/offer.ark`), signs quotes on it and rests them with Striker over its API
(`POST /v1/offers`, [docs/api.md §3.1](../../docs/api.md)). It depends on `striker-common`, never on
the server crate. The hedger-facing [local API draft](../../docs/maker-api.md) is currently
served only by the standalone mock maker.

```sh
cargo build -p striker-maker
./target/debug/striker-maker maker.json
```

## Config

One JSON file. It holds the maker key, so keep it owner-only (`chmod 600`).

```json
{
  "arkUrl": "http://localhost:7070",
  "strikerUrl": "http://127.0.0.1:8080",
  "secretHex": "<32-byte secret key, hex>",
  "db": "maker.sqlite",
  "quoteTtlSecs": 600,
  "pollSecs": 5,
  "offers": [
    {
      "assetId": "<asset id, hex>",
      "rate": { "num": "1", "den": "100000" },
      "minFill": "1",
      "sats": "100000",
      "units": "100000000000",
      "maxFee": "1000"
    }
  ]
}
```

| Field           | Meaning                                                                                                                                                                                                         |
| --------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `arkUrl`        | arkd's gRPC URL; must be the operator Striker works with.                                                                                                                                                       |
| `strikerUrl`    | Striker's API base URL. Plain `http://`: TLS terminates in a proxy (nginx) in front of either side.                                                                                                             |
| `secretHex`     | The maker key. Its wallet address is printed at start (`wallet` event); fund it there.                                                                                                                          |
| `db`            | The SQLite store, created if missing; relative to the config file's directory.                                                                                                                                  |
| `quoteTtlSecs`  | Lifetime of each signed quote (default 600, at least 180). Re-signed at half its life.                                                                                                                          |
| `refreshQuotes` | Re-sign quotes at half their lifetime (default `true`). `false`: a quote stands until it expires (then at least 120 s TTL); a price change still re-signs.                                                      |
| `pollSecs`      | How often quotes, Striker's book and this file are checked (default 5).                                                                                                                                         |
| `offers[]`      | One per asset (`assetId`).                                                                                                                                                                                      |
| `.rate`         | The price: at least `num/den` sats per asset base unit sold.                                                                                                                                                    |
| `.minFill`      | Smallest fill, in asset base units.                                                                                                                                                                             |
| `.sats/.units`  | What moves from the wallet into the offer when it is first rested.                                                                                                                                              |
| `.maxFee`       | The most sats a renewal may take from the offer's coin as arkd's intent fee (default 1000, as Ark Labs' wallet). Part of the offer's address: a change applies when the offer is next rested anew (next epoch). |

Amounts are decimal strings, as in the API. Unknown fields are refused.

## What it does

1. Connects to arkd and Striker (`GET /v1/info`: network, operator, Striker's `cosigner` key and
   `renewWindow`, which every offer pins for renewal; a stored offer with another window stops the
   maker).
2. Resumes every resting offer from its **stored predecessor**, including offers no longer
   configured for quoting. A stored address that the terms no longer give stops the maker. Only
   new offers and interrupted funding look for an unspent coin at the address or move funds from
   the wallet. Missing history never starts a fresh epoch.
3. For each offer it follows `offer:<script>` ([public reports](../../docs/api.md#61-trades-renewals-and-withdrawals))
   and independently checks arkd at startup and every `pollSecs`, before quoting. The book only
   tells the maker whether it needs to resubmit, never what was filled.
4. When reconciled, it submits a stored or fresh `buyBtc` quote. Every poll it reloads the file,
   re-signs when due or when `rate`/`minFill` changed (always with a later expiry), and resubmits
   missing listings. Depleted offers and expired, unrefreshed quotes are still observed. Changing
   `sats`/`units`/`maxFee` of an offer that is already resting has no effect.

A re-priced quote does not revoke the old one: anyone holding it can fill against it until it
expires, so keep `quoteTtlSecs` short.

## Verification and recovery

For a sale, the tracked coin must match the stored balances and lead through its spending
checkpoint to the Ark transaction's input and same-index change on the offer script. The maker
requires the indexed change VTXO **and** its transaction chain, not just a spent flag. arkd
v0.9.27 projects inputs on acceptance but adds outputs on finalization, which can happen at
submission in one-shot mode. A later `FinalizeTx` call does not necessarily mark that boundary.
The maker checks the fill witness against the exact locally signed quote, even if the rest reply
was lost or the price has since changed. It checks the indexed deltas, rate, minimum, floor,
creation time and any reports. Only then does it advance the position and record the fill in
one commit. A batch renewal instead needs a unique same-script leaf in the spending commitment,
later expiry, unchanged units and a sats reduction within `maxFee`.

A missing report gets one poll for replay. A match or submission without a terminal report gets
10 seconds from local receipt. After that the same independent checks can resolve the movement,
even without the book or feed; **time alone proves nothing**. Missing indexer data, unknown
spends or missing local terms retain the predecessor and stop quoting until reconciliation.
Observation continues. A confirmed contradiction logs `DISPUTED` and persistently stops new
signatures and submissions across all offers. A late contradictory report cannot erase an
already recorded movement. Inspect the reports, original quote and arkd history; restarting or
editing the price does not clear a dispute. There is no automatic dispute override or revocation
of already signed quotes.

## Store

SQLite through sqlx, schema in [migrations/](./migrations), applied at start:

- `maker`: the maker's public key. The store refuses to open under another key; the secret stays in
  the config.
- `offers`: per asset, the epoch, the Striker key, renew window and `maxFee` the address commits
  to, the address, the last confirmed balances, and whether the funding is still `funding` or `resting` (recorded
  before the funding transaction goes out, so a maker stopped halfway finds the coin on restart).
- `quotes`: every quote signed and whether Striker accepted it. A new quote always expires later
  than the last one stored, which Striker requires, also across restarts.
- `offer_reports`: append each public report with its local receipt time. `MAX(cursor)` per
  offer is the exclusive resume point. No fabricated cursor for an unreported spend.
- `trades` and `pending_trades` (views): latest state and exposure per attempt. Matches,
  submissions, settlements awaiting evidence and disputes remain pending; a failure releases
  only that attempt. A different finalized spend also rules out a competing submission.
- `movements`: one verified transition per old coin. `verified_trades` and `renewals` separate
  sales (stable public trade ID, quote row, actual sats and units) from batch fees. Both include
  remaining balances and immutable first `verified_at_ms` (Unix milliseconds).

On upgrade, neither the old book pointer nor the stored balances prove funding: a legacy
restart could overwrite the balances from config. The maker looks for a unique funding output
in arkd's history, excluding transactions that spent an earlier offer coin and requiring a
spend from the maker wallet. It restores that outpoint and both indexed amounts together, then
verifies each subsequent movement as usual. Missing or ambiguous funding evidence stops quoting
until the maker can establish the starting point.

Queries are checked at compile time against the offline data in [.sqlx/](./.sqlx), committed, so
`cargo clippy` and `cargo test` need no database. After changing a query or a migration,
regenerate it (needs the `sqlite3` CLI) and commit the result:

```sh
./scripts/sqlx-prepare.sh maker
```

## Events

One JSON object per stdout line, as the harness's other processes:

| Event     | Fields                                                                                              |
| --------- | --------------------------------------------------------------------------------------------------- |
| `wallet`  | `address`, `pubkey`                                                                                 |
| `resting` | `asset`, `pubkey`, `epoch`, `striker`, `renewWindow`, `maxFee`, `offerAddress`, `expiry`, `resumed` |
| `quote`   | `asset`, `rate`, `expiry`: a quote was re-signed and accepted by Striker                            |
| `log`     | `line`                                                                                              |
| `error`   | `name`, `message`: fatal                                                                            |

SIGTERM or Ctrl-C stops it.

## Not yet

- Withdrawing, topping up or re-sizing an offer, and epoch bumps on demand.
