# Maker local API v1 (draft)

The hedger and maker run as separate processes on the same host. The hedger sends HTTP commands
and receives verified fills over WebSocket. This is not [Striker's taker API](api.md). Only the
Rust mock serves this draft; it never contacts Striker, arkd, a wallet, or a hedge venue.

Use `http://127.0.0.1:8081` and `ws://127.0.0.1:8081` by default. The mock accepts only loopback
IP literals, with no authentication. Do not proxy or expose it beyond the local host. Amounts,
rates, and times are canonical decimal strings, not JSON numbers. Times are Unix seconds, asset
amounts are Arkade base units and BTC amounts are sats. `assetId` is an Arkade asset ID;
`offerId` is the lowercase hex of the offer's scriptPubKey, stable across fills and renewals.

## Quotes and control

`POST /v1/quotes/<offerId>` requests one new `buyBtc` quote:

```json
{
  "rate": { "num": "1", "den": "100" },
  "size": "10000",
  "minFill": "2000",
  "ttlSecs": "3"
}
```

From the maker's side, `buyBtc` means selling the asset and receiving sats. The rate is a
minimum: `receivedSats × den >= soldUnits × num`. Both size and minimum fill are asset units.
The size is the maximum currently offered, not an instruction to move wallet funds. It becomes
the signed `floor` (`remaining units at signing - size`), the minimum asset balance the
covenant must retain. Fills consume the units above that floor, so each successive fill can use
less of the original size. Quotes on one offer share its liquidity; their sizes are not additive.

`200` returns the signed quote reference. For example, with 1,000,000 units on the offer and
mock time `1800000000`, it returns quote A (`<offer-script>` and `<signature-a>` stand for hex):

```json
{
  "offerId": "<offer-script>",
  "quoteId": "<signature-a>",
  "side": "buyBtc",
  "rate": { "num": "1", "den": "100" },
  "floor": "990000",
  "minFill": "2000",
  "expiry": "1800000003"
}
```

`quoteId` is the lowercase 64-byte Schnorr signature, also the identity used by the current
maker store to mark a signed quote accepted. The mock signs with the shared `striker/quote/v2`
encoding and a deterministic test key. The signed `expiry` doubles as the quote's revision:
it must advance strictly for each asset. It is not a trade ID or cursor. The mock rejects a
command whose `now + ttlSecs` is not later than the last signed expiry (`409 stale_quote`),
rather than silently lengthening the requested risk window. A retry is not necessarily a no-op.

For example, advance one second and request rate `2/100` with the same lifetime. The new quote
B has a different `quoteId` and expiry `1800000004`. B supersedes A for new quoting, but does
not invalidate A. A can still be used for a fill before expiry, and that trade always names A
even if B would have rejected its price.

`POST /v1/pause` and `POST /v1/resume` have empty request bodies and return `200` with
`{"paused":true}` or `{"paused":false}` respectively. Both are idempotent. While paused,
quote updates return `409 paused`. Pause does not revoke any signature, withdraw liquidity,
stop fills against valid old quotes, or stop delivery of verified trades. Resume permits the
next explicit quote command; it does not sign anything itself. This mock has no automatic
refresh.

HTTP command errors use `{ "error": { "code": "…", "message": "…" } }`. For quotes,
`404 unknown_offer` means the offer does not exist, and `400 invalid_request`, `invalid_amount`,
or `invalid_quote` means the input cannot be used (including `minFill > size` or size above the
offer balance).

## Inventory and exposure

`GET /v1/inventory` returns wallet balances separately from offer balances. Before the example
fill the mock returns:

```json
{
  "wallet": {
    "sats": "50000",
    "assets": [
      {
        "assetId": "01010101010101010101010101010101010101010101010101010101010101010000",
        "units": "250000"
      }
    ]
  },
  "offers": [
    {
      "offerId": "<offer-script>",
      "assetId": "01010101010101010101010101010101010101010101010101010101010101010000",
      "sats": "100000",
      "units": "1000000"
    }
  ]
}
```

`GET /v1/exposure` returns the pause flag, snapshot time, all outstanding signed quote
references in signing order, and pending trades. For example, paused with just A signed:

```json
{
  "paused": true,
  "asOf": "1800000002",
  "outstandingQuotes": [
    {
      "offerId": "<offer-script>",
      "quoteId": "<signature-a>",
      "side": "buyBtc",
      "rate": { "num": "1", "den": "100" },
      "floor": "990000",
      "minFill": "2000",
      "expiry": "1800000003"
    }
  ],
  "pendingTrades": []
}
```

Both A and B would be listed while unexpired, including after pause. A stops appearing (and
can no longer be filled) at `asOf >= 1800000003`. The snapshot is conservative: a still-valid
quote may have insufficient remaining liquidity to fill. Expiry ends quote exposure, not
exposure from trades already in flight or verified fills the hedger has not hedged. Pending
trades are proposed to include `tradeId`, `offerId`, `assetId`, `side`, `sats`, `units`, `quote`,
and `state` (`matched` or `submitted`). The mock scripts fills directly as `verified`, so
`pendingTrades` is always empty here.

## Verified trades and reconnect

`GET /v1/ws` upgrades to a WebSocket. Send one subscription per connection, for example:

```json
{
  "type": "subscribe",
  "topics": ["trades", "offer:<offer-script>"],
  "since": "<last-durable-cursor>"
}
```

The `trades` topic selects this maker's verified trades. `offer:<offerId>` selects the same
stream restricted to that offer. Each event is delivered once per subscription even if both
topics match. A valid subscription receives `{ "type": "subscribed" }`, followed by replay in
stream order and then live delivery, with no gap between them. Omit `since` (or pass `null`) to
replay from the start; a supplied cursor is **exclusive**. Cursors are opaque and global to
this maker's stream, not per topic. Reuse a checkpoint for the same subscriptions; if adding a
topic requires its older history, replay from the start. An invalid or foreign cursor produces
`{ "type": "error", "error": { "code": "invalid_cursor", "message": "…" } }` and closes
the socket. A client must handle this explicitly rather than silently skipping history.

Here is the verified trade that sold 2,000 units for 21 sats using A after B was signed. It
meets A's 20-sat minimum, not B's 40-sat minimum:

```json
{
  "type": "trade",
  "state": "verified",
  "tradeId": "fill-a",
  "cursor": "<cursor-after-a>",
  "offerId": "<offer-script>",
  "assetId": "01010101010101010101010101010101010101010101010101010101010101010000",
  "side": "buyBtc",
  "sats": "21",
  "units": "2000",
  "quote": {
    "offerId": "<offer-script>",
    "quoteId": "<signature-a>",
    "side": "buyBtc",
    "rate": { "num": "1", "den": "100" },
    "floor": "990000",
    "minFill": "2000",
    "expiry": "1800000003"
  },
  "remaining": { "sats": "100021", "units": "998000" },
  "verifiedAt": "1800000001"
}
```

If the client disconnects before checkpointing `fill-a`, subscribing again from its previous
cursor (or from the start) delivers the same event, with the same `tradeId`, cursor, A quote,
amounts and verification time. Reconnecting with `since` set to that event's cursor skips A and
delivers only later events. Replay does not re-check the quote against the current time. The
hedger must use the stable `tradeId` to deduplicate and durably record the hedge obligation
before advancing its cursor. Replay alone cannot guarantee an exactly-once external hedge.

## Run and script the mock

```sh
cargo run -p striker-mock-maker -- 127.0.0.1:8081
# Or run the two complete loopback scenarios and the bind check:
cargo test -p striker-mock-maker --test local_api
```

The mock prints a JSON `ready` event with the HTTP `api` base URL. Use port `0` for an ephemeral
port. It starts with one offer (discover its ID through inventory), no quotes or trades, and a
manual clock at `1800000000`. Only the following test-driver commands affect time or settlement.
They are **not** on the proposed real API:

- `POST /mock/advance` with `{"seconds":"1"}` advances the monotonic fixture clock and returns
  `{"now":"1800000001"}`. Wall-clock sleeps do not move it.
- `POST /mock/fill` with
  `{"tradeId":"fill-a","quoteId":"<signature-a>","sats":"21","units":"2000"}`
  applies a synthetic fill to that signed quote, not the latest quote. It updates the offer,
  returns the event and appends it to the stream. The supplied trade ID must be unique in the
  fixture. Unknown signatures, expired quotes, reused trade IDs, and amounts outside the signed
  conditions are rejected without changing balances or emitting an event.
- `POST /mock/disconnect` with no body closes existing WebSockets and returns `204`; it does
  not reset the log or block reconnects. New clients can subscribe immediately.

State is in memory for the lifetime of the mock process. Restarting the client is supported;
restarting the mock starts a fresh fixture and rejects cursors from the old one. Stop the
process with Ctrl-C. The network tests start separate mock processes on ephemeral loopback
ports, exercise the API without sleeps, and stop the processes when complete.

## Before the real maker can serve it

- [Issues #10](https://github.com/satoraHQ/striker/issues/10) and
  [#11](https://github.com/satoraHQ/striker/issues/11) supply reported trades and arkd
  verification. The real maker needs a durable verified-trade log and stable cursor namespace
  across maker restarts. This mock does not make any claim that a scripted fill happened on arkd.
- The real maker currently requires `quoteTtlSecs >= 180` with refresh, or `>= 120` without it.
  Striker's book and matcher require more than 60 seconds of remaining lifetime (on top of
  applicable matching validity windows). A 3-second quote here is not evidence it can be rested
  or filled through Striker today. The real maker also currently raises expiry as needed for
  monotonicity; a short-TTL API must not silently extend the caller's requested window.
- The signed floor implements the proposed size mechanism without changing the covenant. The
  current maker signs `floor = 0` and its config sizes _fund_ the offer rather than bound a
  quote. This draft does not change real signing, funding, or refresh behavior. A real maker
  must account for every potentially usable signature it produced, not only the latest book
  quote or only those for which it received acceptance.
