# Maker local API v1 (draft)

The hedger and maker run as separate processes on the same host. The hedger sends HTTP commands
and receives verified fills over WebSocket. This is not [Striker's taker API](api.md). Only the
Rust mock serves this draft; it never contacts Striker, arkd, a wallet, or a hedge venue.

Use `http://127.0.0.1:8081` and `ws://127.0.0.1:8081` by default. The mock accepts only loopback
IP literals, with no authentication. Do not proxy or expose it beyond the local host. Amounts,
rates, and times are canonical decimal strings, not JSON numbers. Times are Unix seconds, asset
amounts are Arkade base units and BTC amounts are sats. `assetId` is an Arkade asset ID;
`offerId` is the lowercase hex of the offer's scriptPubKey, stable across fills and renewals.

Loopback binding alone is not a security boundary against a local browser. Before implementing
this API on the real maker, require validation of the HTTP `Host` against the configured local
listener and reject untrusted browser `Origin` values, including on WebSocket upgrades. Protect
state-changing commands (including pause, resume and quoting) from unauthorized requests.
The real authentication and request-authorization design is still open; the mock does not
implement these protections and must not be used with real keys, data or funds.

## Quotes and control

`POST /v1/quotes/<offerId>` requests one new `buyBtc` quote:

```json
{
  "commandId": "quote-a",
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

If an older trade is `matched` or `submitted`, the balance used to sign still includes those
pending units. For example, with 1,000,000 units, a pending sale of 2,000 and a new quote of
size 10,000, the floor is 990,000. If the earlier trade settles, at most 8,000 units remain
fillable under the new quote. If it fails, up to 10,000 can still fill, never more. Do not
lower the floor in anticipation of settlement. Treat size as an upper bound, not guaranteed
capacity: when a match becomes known, account for pending units before re-quoting. Use
`remaining.units` from the latest verified fill or refresh inventory for the settled balance,
and check pending exposure separately. The verified stream does not publish matches.

`200` acknowledges that Striker accepted **this exact signature**. It does not guarantee the
quote is still on the book, current, or unexpired. The mock simulates acceptance by default;
it does not submit anything. For example, with 1,000,000 units on the offer and mock time
`1800000000`, it returns quote A (`<offer-script>` and `<signature-a>` stand for hex):

```json
{
  "rest": "accepted",
  "quote": {
    "offerId": "<offer-script>",
    "quoteId": "bc9a8b8d5202f6e3f4c73f1112303373726265a98c3761ac846fe9b18c899b32",
    "signature": "<signature-a>",
    "side": "buyBtc",
    "rate": { "num": "1", "den": "100" },
    "floor": "990000",
    "minFill": "2000",
    "expiry": "1800000003"
  }
}
```

Set a new, nonempty `commandId` for each intended update. For a known offer the maker binds
that ID to the decoded request and its outcome, including rejections before signing. On a
lost response, retry the same ID **on the same offer with the same payload**. The maker
returns or reconciles the original outcome and, if signed, the original signature and expiry;
it must not sign again, even if time advanced, the maker is paused, or another quote replaced
it. Reusing an ID with different terms returns `409 command_conflict`. A new ID is a new
instruction, not a retry. Serialize new instructions for an offer: the ID is not an ordering
mechanism. The real maker must keep this binding and the original signature across ordinary
restarts, recording it before submitting the signed quote to Striker.

A quote reference is the pair `(offerId, quoteId)`. `quoteId` is the lowercase hex SHA-256 of
exactly the canonical 40-byte quote message: `rate.num`, `rate.den`, `floor`, `minFill` and
`expiry`, each an unsigned 64-bit little-endian integer. This matches the [upstream trade feed proposal](https://github.com/satoraHQ/striker/pull/13). It is not a hash of JSON, of the
signature, or the tagged BIP340 signing digest. Identical messages on different offers share
one hash, so never use `quoteId` alone to find a quote.

`signature` separately carries the lowercase hex of the original 64-byte Schnorr signature.
The mock signs with the shared `striker/quote/v2` encoding and a deterministic test key. The
existing real maker uses the signature to record Striker's acceptance; this draft does not
change that store. The signed `expiry` advances strictly for each asset and is the quote's
revision, not a trade ID or cursor. The mock rejects `now + ttlSecs` above `i64::MAX` before
signing (`400 invalid_quote`). It also rejects an expiry that is not later than the last
signed expiry (`409 stale_quote`), rather than extending the risk window.

For example, advance one second and request rate `2/100` with `commandId: "quote-b"` and the
same lifetime. The new quote B has a different `quoteId` and expiry `1800000004`. B supersedes A for new quoting, but does
not invalidate A. A can still be used for a fill before expiry, and that trade always names A
even if B would have rejected its price.

HTTP command errors use `{ "error": { "code": "…", "message": "…" } }`. A pre-sign
rejection has no `quote` or `rest`: examples include `404 unknown_offer`, `409 paused`,
`409 stale_quote`, and `400 invalid_request`, `invalid_amount`, or `invalid_quote`. If the
maker signed but Striker rejected it (`502 rest_rejected`) or acknowledgement is uncertain
(`503 rest_unknown`), the error response also contains `quote` and `rest` (`rejected` or
`unknown` respectively). Neither establishes that the signature is unusable. Both signatures
remain in exposure through expiry. A real maker may learn a previously unknown outcome later;
the mock returns the scripted outcome unchanged on retry.

`POST /v1/pause` and `POST /v1/resume` have empty request bodies and return `200` with
`{"paused":true}` or `{"paused":false}` respectively on success. Both are idempotent. A
pause acknowledgement is a barrier for **all** new signing, including HTTP commands, refresh,
config reload, and startup. While paused, a new quote command returns `409 paused`. Reading an
old command outcome does not sign again. Already signed or in-flight signatures remain risk;
pause does not withdraw liquidity, block their valid fills, or stop verification or trade
delivery. The real maker must preserve the barrier across ordinary restarts or start paused.
Resume permits the next explicit quote command; it does not sign itself and must not clear an
unresolved verification dispute. The mock has no automatic refresh or dispute workflow.

## Inventory and exposure

`GET /v1/inventory` returns wallet balances separately from actual remaining offer balances,
without subtracting pending projected deltas. Before the example fill the mock returns:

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
    },
    {
      "offerId": "<second-offer-script>",
      "assetId": "02020202020202020202020202020202020202020202020202020202020202020000",
      "sats": "100000",
      "units": "1000000"
    }
  ]
}
```

`GET /v1/exposure` returns the pause flag, snapshot time, outstanding signed quotes in signing
order, pending trades, and `verifiedHead` (the verified journal head at the same snapshot, or
`null` if empty). For example, paused with just A signed:

```json
{
  "paused": true,
  "asOf": "1800000002",
  "outstandingQuotes": [
    {
      "offerId": "<offer-script>",
      "quoteId": "bc9a8b8d5202f6e3f4c73f1112303373726265a98c3761ac846fe9b18c899b32",
      "signature": "<signature-a>",
      "side": "buyBtc",
      "rate": { "num": "1", "den": "100" },
      "floor": "990000",
      "minFill": "2000",
      "expiry": "1800000003"
    }
  ],
  "pendingTrades": [],
  "verifiedHead": null
}
```

Both A and B would be listed while unexpired, including after pause and regardless of rest
outcome. At `asOf >= 1800000003` the mock stops listing A and rejects new matches against it.
This does not erase a previously matched fill or prove arkd cannot still report a spend that
used A while valid. The snapshot reflects what the maker knows at the read, not proof that
the indexer has caught up or that there are no unhedged trades.

Each pending trade has `tradeId`, `offerId`, `assetId`, `side`, projected `sats` and `units`,
the original signed `quote` reference, and `state` (`matched` or `submitted`). Match and
submission retain the same ID and quote. Pending trades remain visible even after the quote
expires, including settled fills awaiting verification. Pending deltas are separate from
inventory, and a live quote and a match against it are not independent pools of liquidity.

Failure releases the pending trade without notifying the verified stream. Verification
atomically removes the pending row and appends the verified event at a new cursor, so a
snapshot cannot count the trade as pending once its event is in the journal. Consume the
journal through `verifiedHead` to account for that handoff; an empty pending list alone is not
permission to resume. `verifiedAt` may be later than the original expiry. A disputed fill
must not emit a verified event, silently release risk, or clear the safety stop. Keep its
exposure pending (normally `submitted`) and quoting stopped until reconciled. The mock covers
matched and submitted trades and their verified/failed outcomes, not disputes.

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
topics match. A valid subscription receives, in order:

1. `{ "type": "subscribed" }`, acknowledging the subscription, **not** readiness to resume.
2. Replay in stream order up to the journal head captured before that acknowledgement.
3. `{ "type": "replayComplete", "cursor": "<captured-head>" }`, followed by live events strictly
   after that head. The marker is sent even if there were no replayed events. Its `cursor` is
   `null` for an empty journal, or the captured global head even if no replay event matched a
   topic. Appends during replay appear after the marker, without a gap.

Omit `since` (or pass `null`) to replay from the start; a supplied cursor is **exclusive**.
Cursors are opaque and global to this maker's verified stream, not per topic and not the
upstream Striker cursor. Reuse a checkpoint for the same subscriptions; if adding a topic
requires older history, replay from the start with the deduplication ledger intact and only
when continuity is known. An invalid or foreign cursor produces
`{ "type": "error", "error": { "code": "invalid_cursor", "message": "…" } }` and closes
the socket without an acknowledgement or replay marker. Protocol-level Ping and Pong are
allowed before and after subscription. A binary frame before subscription returns
`invalid_subscription`; any text or binary frame after subscription returns
`unexpected_message`. Both errors use the same envelope and are followed by a Close frame.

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
    "quoteId": "bc9a8b8d5202f6e3f4c73f1112303373726265a98c3761ac846fe9b18c899b32",
    "signature": "<signature-a>",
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
cursor (or from the start) delivers the same event, with the same `tradeId`, cursor, A's
`(offerId, quoteId)` and signature, amounts and verification time. Reconnecting with `since` set to that event's cursor skips A and
delivers only later events. Replay does not re-check the quote against the current time.

One immutable `tradeId` identifies one offer fill within a maker's durable history, not one
taker, quote, delivery position, or entire multi-offer transaction. Distinct partial fills
against the same quote get different IDs. If arkd reconciliation and a Striker report find
the same fill, the real maker must use the same ID, first verification time, original quote
and actual amounts. IDs and the local verified journal must survive ordinary maker restarts.
The hedger must atomically record or deduplicate each obligation by maker and `tradeId` in the
same durable transaction that checkpoints delivery. It must reconcile an external hedge with
an unknown outcome, not send it again merely because a fill was replayed.

On `invalid_cursor` or any uncertainty about continuity, keep quoting paused and retain the
existing checkpoint and deduplication ledger. Replay from the start with that ledger only when
the client can establish it is the same maker and the verified history covers the missing
interval. If a database reset, switch, or pruned interval prevents that proof, reconcile history
before resuming. Inventory is not a trade history. A `replayComplete` marker proves catch-up to
that head within the current journal, not continuity with a lost journal or that hedges are
complete. Neither a quiet socket nor an empty exposure snapshot proves it is safe to resume.

## Run and script the mock

```sh
cargo run -p striker-mock-maker -- 127.0.0.1:8081
# Or run the loopback contract tests:
cargo test -p striker-mock-maker --test local_api
```

The mock prints a JSON `ready` event with the HTTP `api` base URL. Use port `0` for an ephemeral
port. It starts with two offers on distinct assets (discover their IDs through inventory), no
quotes or trades, and a manual clock at `1800000000`. These deterministic test-driver commands are **not** on the
proposed real API:

- `POST /mock/advance` with `{"seconds":"1"}` advances the monotonic fixture clock and returns
  `{"now":"1800000001"}`. Wall-clock sleeps do not move it.
- `POST /mock/next-rest` with `{"rest":"unknown"}` or `{"rest":"rejected"}` sets the simulated
  rest outcome for the next newly signed quote only. `{"rest":"accepted"}` restores the default.
- `POST /mock/match` with
  `{"tradeId":"fill-a","offerId":"<offer-script>","quoteId":"<quote-message-hash>","sats":"21","units":"2000"}`
  records a match against that offer's signed quote. The fixture allows one pending match per
  offer and does not change actual balances at match or submission. Trade IDs must be unique
  within the fixture, even after failure. New matches reject an unknown offer, a quote hash
  not signed for that offer, an expired quote, or amounts outside the signed conditions.
- `POST /mock/trades/fill-a` with `{"state":"submitted"}` advances that match. Use
  `{"state":"verified"}` after submission to apply the fill and append the event, or
  `{"state":"failed"}` from either pending state to release it without a verified event.
  Expiry is checked at match, not at resolution. The response is the resulting trade record.
- `POST /mock/fill` with the same body as `/mock/match` is a shortcut that records a valid new
  match and verifies it immediately, returning the event.
- `POST /mock/disconnect` with no body closes existing WebSockets and returns `204`; it does
  not reset the log or block reconnects. New clients can subscribe immediately.

State is in memory for the lifetime of the mock process. Restarting the client is supported;
restarting the mock loses command bindings, pending trades, pause state, and the verified
journal. The fresh fixture rejects cursors from the old one and cannot prove continuity. It
is not a test of real-maker restart durability. Stop the process with Ctrl-C. The network tests start separate mock processes on ephemeral loopback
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
