# Striker API v1 (draft)

How a taker trades through Striker by signing the settlement itself (DESIGN.md §2 "direct
fill"). This is Taker B's protocol: the TypeScript taker SDK implements the client, the Rust
Striker the server, and the harness tests the two against each other. Taker A (Ark Labs'
Intents client) uses their Nostr RFQ protocol instead (`crates/striker/src/rfq.rs`) and is not
described here; both kinds of taker settle in the same transaction.

Status: draft. The Rust Striker (`crates/striker`) serves it for exact-in orders selling sats;
breaking changes are fine until it ships. Makers (`crates/maker`) rest their offers through it
(§3.1). The separate localhost interface from a maker to its hedger is in
[Maker local API](maker-api.md).

## Principles

- **Striker is never trusted with terms.** The taker signs the final Arkade transaction only after
  checking it itself (§5). A malicious Striker can make a round fail, never make a taker lose
  funds beyond the terms it signed.
- **Makers are protected by their covenants,** not by this API. Their quotes are public.
- **One round, one transaction.** A round opens when the first order (or funded Intents deposit)
  arrives and collects for `round.windowMs`; then Striker matches everything it holds against
  the best quotes and settles every taker and maker of the round in one Arkade transaction.

## 1. Conventions

- Base URL `https://<host>/v1`. JSON bodies, UTF-8. Round updates over one WebSocket (`/v1/ws`).
- **Amounts** are decimal strings of non-negative integers (sats or asset base units), never JSON
  numbers. **Rates** are `{ "num": "…", "den": "…" }`, both positive: _buy ≥ sell × num / den_.
- **Assets:** `"btc"`, or an Arkade asset id as hex (txid ‖ group index u16 LE, 68 hex chars).
- **Keys** are hex: x-only (64 chars) unless noted. **Transactions** are base64 PSBTs.
- **Errors:** HTTP 4xx/5xx with `{ "error": { "code": "…", "message": "…" } }`. Codes are stable
  identifiers (`invalid_order`, `unknown_coin`, `coin_locked`, `insufficient_liquidity`,
  `limit_not_met`, `rate_limited`, …); messages are for humans.

## 2. Info

`GET /v1/info`

```json
{
  "version": "1",
  "network": "regtest",
  "operator": { "pubkey": "…", "url": "http://localhost:7070" },
  "striker": { "pubkey": "…", "cosigner": "02…", "renewWindow": "43200" },
  "fee": { "bps": 10, "sats": "500", "address": "tark1…" },
  "round": { "windowMs": 2000, "signTimeoutMs": 5000 },
  "markets": [{ "base": "btc", "quote": "<asset id>", "minOrder": "10000" }]
}
```

- `striker.cosigner` is the compressed tree-signer key that resting offers pin for renewal; a
  maker checks it before resting an offer with Striker.
- `striker.renewWindow` is the renew window, in seconds, that this Striker renews within and
  books offers with (`renew.window`, §3.1).
- The fee is charged to takers only, in sats: `sats` per order plus `ceil(sats notional × bps / 10 000)`.
  It is paid to `address` in the round's transaction.

## 3. Book

`GET /v1/book?base=btc&quote=<asset id>`

```json
{
  "offers": [
    {
      "maker": "<x-only key>",
      "epoch": "0",
      "asset": "<asset id>",
      "renew": { "striker": "02…", "window": "43200", "maxFee": "1000" },
      "coin": { "txid": "…", "vout": 0, "sats": "100000", "units": "100000000000" },
      "quotes": [
        {
          "side": "buyBtc",
          "rate": { "num": "1", "den": "100000" },
          "floor": "0",
          "minFill": "100000000",
          "expiry": "1800000000",
          "message": "<40-byte quote, hex>",
          "signature": "<BIP340, hex>"
        }
      ]
    }
  ]
}
```

Everything needed to check an offer independently: the offer's address is
`contracts/offer.ark` instantiated with `maker`, `epoch`, `asset` and `renew` under the operator
key, and `coin` is visible on arkd's indexer at that address. While Striker renews an offer's coin
(DESIGN.md §8) the offer is out of the book; it comes back on the renewed coin with the same
quotes, or on the old coin if the renewal fails. The same data streams over the
WebSocket (§6, topic `book`) so clients can keep the top of the book locally.

### 3.1 Resting an offer (makers)

`POST /v1/offers`

A maker that has moved its liquidity into its offer covenant (`contracts/offer.ark` for its key,
`epoch`, `asset`, Striker's `cosigner` key, the renew window and its `maxFee`) rests it with Striker, or
replaces its quote:

```json
{
  "maker": "<x-only key>",
  "epoch": "0",
  "asset": "<asset id>",
  "renew": { "striker": "02…", "window": "43200", "maxFee": "1000" },
  "quote": {
    "side": "buyBtc",
    "rate": { "num": "1", "den": "100000" },
    "floor": "0",
    "minFill": "1",
    "expiry": "1800000000",
    "message": "<40-byte quote, hex>",
    "signature": "<BIP340, hex>"
  }
}
```

- **Authenticated by the quote:** the signature must verify under `maker` for these terms
  (DESIGN.md §3, tag `striker/quote/v2`), and `message` must encode the quote's fields. Nobody
  else can rest or re-quote a maker's offer.
- `renew.striker` must be this Striker's `cosigner` and `renew.window` its `renewWindow` (§2,
  `43200` by default): Striker only books offers it can renew.
- `renew.maxFee` is the maker's cap, in sats, on what a renewal may take from the offer's coin as
  arkd's intent fee (at most 2 100 000 000 000 000). It is a constructor value of the covenant, so
  it is part of the address; the renew function refuses a renewed coin worth less than the input
  minus `maxFee`. With `0`, renewal works only while arkd charges nothing for it.
- Only `buyBtc` quotes are served (the side taker orders fill). The quote must outlive the
  matching margin (60 s) or it is refused with `quote_expired`.
- **Striker finds the coin itself:** the largest unspent coin at the offer's address on the
  indexer (`404 unknown_coin` if there is none). From then on Striker tracks the coin through its
  own fills; a later submission for the same offer only replaces the quote, and only with one
  that **expires later** than the current one (`409 stale_quote` otherwise), so an old quote
  cannot be replayed over a newer one. A maker re-prices by signing a new quote with a later
  expiry. The old quote stays fillable by anyone who holds it until it expires (the covenant
  checks only the signature), so makers keep quotes short-lived; an epoch bump voids them all.
- Response `201` (new offer) or `200` (quote replaced) with the offer as the book shows it (§3).
  Errors: `invalid_offer`, `unsupported`, `quote_expired`, `unauthorized`, `unknown_coin`,
  `stale_quote`.
- Striker keeps resting offers in its database: after a restart they are back on the book, each
  on its coin as the indexer then shows it (an offer whose coin is gone leaves the book). The
  maker (`crates/maker`) still re-submits whenever its offer is missing from `GET /v1/book`. An
  offer under renewal is missing too; re-submitting the quote it already rests with returns `200`
  and changes nothing.

## 4. Orders

`POST /v1/orders`

```json
{
  "market": { "base": "btc", "quote": "<asset id>" },
  "sell": "btc",
  "amount": { "exact": "in", "value": "50000" },
  "limit": { "num": "1", "den": "1010" },
  "minFill": "50000",
  "coins": [
    { "txid": "…", "vout": 1, "tapTree": "<hex>", "leaf": "<tapleaf script hex>" }
  ],
  "payout": "tark1…",
  "change": "tark1…",
  "ttlMs": 10000,
  "key": "<x-only key>",
  "nonce": "<16 random bytes, hex>",
  "signature": "<BIP340 over the order digest, hex>"
}
```

- `amount.exact`: `"in"` sells exactly `value` of `sell` (fee included); `"out"` buys exactly
  `value` of the other asset. `minFill` (same unit as `value`, default `value`) allows a partial
  fill; below it the order expires unfilled.
- `limit` is net of the fee and dust, from the taker's side: _units received × den ≥ sats spent ×
  num_ (or the mirror for selling the asset). It is the only price the taker's check (§5) uses.
- `coins`: plain Ark wallet VTXOs, each with its taproot tree and the leaf it is spent through
  (the wallet's forfeit leaf `[key, operator]`). Striker checks on the indexer that each coin is
  unspent, has the script the tree commits to, and that `key` is in `leaf`. Coins are locked to
  the order until it settles, expires or is cancelled.
- The signature is BIP340 by `key` over `SHA256("striker/order/v1" ‖ canonical JSON of the order without signature)`, so nobody can submit orders with someone else's coins. `nonce` makes each
  order unique.
- Response `201 { "orderId": "…" }`. Then follow the order on the WebSocket (§6).

`DELETE /v1/orders/<orderId>` with header `Striker-Signature: <BIP340 by key over SHA256("striker/cancel/v1" ‖ orderId)>` cancels an order not yet in a signing round.

## 5. Rounds and the taker's check

Each round Striker matches the open orders against the book (best rate first, across makers),
builds one Arkade transaction and its checkpoints with the operator's checkpoint script, and asks
every taker in it to sign:

```json
{
  "type": "sign",
  "roundId": "…",
  "orderId": "…",
  "arkTx": "<base64 PSBT>",
  "checkpoints": { "3": "<base64 PSBT>" },
  "fill": { "sold": "50000", "received": "4950000000", "fee": "50", "makers": ["<maker key>"] },
  "deadline": 1765251234567
}
```

`checkpoints` holds the checkpoint of each of this taker's inputs, by input index; `fill` is
informational. Before signing, the SDK checks, from `arkTx` alone:

1. **Only its own coins, signed as intended:** it rebuilds each coin's checkpoint itself, from
   the coin, the order's `leaf` and the operator's checkpoint script read from arkd (never from
   Striker), and signs only the `arkTx` inputs that spend one of those checkpoints. Each such
   input must carry exactly the order's `leaf`, the checkpoint as its prevout, and
   SIGHASH_DEFAULT or ALL: any other sighash would let the transaction change after signing.
2. **Its net result:** over the outputs to `payout` and `change` (scripts, plus assets from the
   asset packet) minus its inputs, the sold amount is within the order (`exact` / `minFill`) and
   the received amount meets `limit`. Dust on its outputs is its own and counts as returned.
3. **Nothing else lost:** every other asset on its coins comes back to `payout` or `change`.

The `checkpoints` Striker sends are informational: the SDK signs its own rebuilt ones. Validity
beyond the taker's own interest (weight, the asset packet against other inputs) is arkd's to
enforce; a transaction it rejects moves no funds.

It does not need to understand makers' covenants: arkd runs them. If every check passes, it signs
its inputs of `arkTx` and its rebuilt checkpoints (SIGHASH_DEFAULT) and answers on the WebSocket:

```json
{
  "type": "signature",
  "roundId": "…",
  "orderId": "…",
  "arkTx": "<signed PSBT>",
  "checkpoints": { "3": "<signed PSBT>" }
}
```

or `{ "type": "refuse", "roundId": "…", "orderId": "…", "reason": "…" }`. A refusal is not
authenticated, so it is advisory (logged); an order that does not sign is dropped at the deadline.

Striker then submits to arkd, finalizes, and reports
`{ "type": "settled", "orderId": "…", "arkTxid": "…" }`. A taker that does not sign by `deadline`
(`round.signTimeoutMs`) is dropped; Striker rebuilds the round without it and the others sign
the new transaction (`{ "type": "rebuilt", "roundId": "…" }`, then a new `sign`). Its order is
cancelled (`{ "type": "error", "orderId": "…", "error": { "code": "dropped", … } }`) and its key
rate-limited (not yet implemented). A coin spent elsewhere before the round settles (a double
spend; Striker checks the indexer before each build and when arkd refuses a round) drops its order
the same way with code `coin_spent`, and a maker's offer whose coin is gone leaves the book.
`{ "type": "expired", "orderId": "…" }` ends an order that found no fill before `ttlMs`.

Orders live only as long as the Striker process and the taker's WebSocket: a restart closes the
socket and forgets open orders and the round being signed (nothing of it was submitted, or arkd
settled it and the payout is on the indexer). The taker places the order again. Resting offers and
Intents RFQ swaps survive a restart.

## 6. WebSocket

`GET /v1/ws` upgrades to a WebSocket. Client → server:

- `{ "type": "subscribe", "topics": ["book:<base>/<quote>", "order:<orderId>"] }`
- `signature` and `refuse` (§5).

Server → client: `book` (a full snapshot on subscribe, then changed offers), and the round
messages of §5 for the subscribed orders. Subscribing to an order replays its pending `sign`, if
any, so a round that starts before the client subscribes is not missed. A dropped connection
does not cancel an order; reconnect and subscribe again before the signing deadline.

## 7. Harness

The launch contract (`harness/sut.ts`) adds `api` (the base URL) to the `ready` event. Scenarios
for this API, each checked on arkd's indexer:

- Taker B alone; Taker A and Taker B in one round against one maker, settled in **one
  transaction**; two makers, best price wins; a partial fill down to `minFill`.
- A malicious Striker: a transaction that underpays the taker, sells more than ordered, sends
  its payout elsewhere, keeps another asset of its coin, signs under a weaker sighash, spends a
  coin through another leaf, or misses its limit by one unit. Each refused by the SDK before
  signing (offline, `sdk/ts/test/check.test.ts`); end to end once the Rust Striker has a test
  flag for it.
- Liveness: one taker never signs; the round is rebuilt and the other taker settles.

## Open

- Exact-out orders, orders selling the asset (makers' `sellBtc` quotes) and partial fills:
  specified, not served yet (`unsupported`); the Rust Striker fills exact-in orders for sats, whole.
- Authenticated `refuse` (signed by the order key), so a refusal can end the round early.
- Swap-covenant orders (DESIGN.md §5, the "pay this address" flow) get their own endpoint later.
- Order authentication for browser wallets without raw key access (depends on the wallet
  signing API, DESIGN.md §14).
