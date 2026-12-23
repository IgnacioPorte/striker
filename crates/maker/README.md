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
2. For each offer: it looks up the offer in its store (epoch, Striker key, `maxFee`; a stored
   address that these no longer give, e.g. from an older covenant, stops the maker) and, if the
   covenant holds a coin, resumes it; otherwise it waits until the wallet holds `sats` and
   `units`, then moves them into the covenant (an offer whose coin is gone is rested anew at the
   next epoch, with the configured `maxFee`). It
   reuses the stored quote if it still has the configured price and more than half its lifetime,
   else signs a new `buyBtc` quote, and submits it.
3. Every `pollSecs`: re-reads the config file; re-signs a quote that is past half its lifetime or
   whose `rate`/`minFill` changed (always with a later expiry, which Striker requires), and
   re-submits an offer that Striker's book no longer shows (e.g. after Striker restarted, or while
   Striker renews its coin). Striker renews the offer's coin before it expires (DESIGN.md §8); the
   maker follows the coin Striker's book shows and records it in its store.
   Changing `sats`/`units`/`maxFee` of an offer that is already resting has no effect.

A re-priced quote does not revoke the old one: anyone holding it can fill against it until it
expires, so keep `quoteTtlSecs` short.

## Store

SQLite through sqlx, schema in [migrations/](./migrations), applied at start:

- `maker`: the maker's public key. The store refuses to open under another key; the secret stays in
  the config.
- `offers`: per asset, the epoch, the Striker key, renew window and `maxFee` the address commits
  to, the address, the liquidity rested, and whether the funding is still `funding` or `resting` (recorded
  before the funding transaction goes out, so a maker stopped halfway finds the coin on restart).
- `quotes`: every quote signed and whether Striker accepted it. A new quote always expires later
  than the last one stored, which Striker requires, also across restarts.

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
