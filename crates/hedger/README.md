# striker-hedger restart rehearsal

Run `cargo test --locked -p striker-mock-maker --test local_api hedger_restart`. The integration test lives with the mock so Cargo can launch its binary on an ephemeral loopback port. No credentials, chain client or funds are used.

The Rust client calculates one `buyBtc` bid from a fixture quote for selling 21 cbBTC base units. The 28 raw USDC in quoted proceeds already include pool fee and price impact. A 400 bps buffer rounds the minimum output down to 26 raw USDC. Gas and margin round up to 2 raw USDC each, leaving a bid of `(26 - 2 - 2) × 100 = 2,200` Demo USD base units at the preview's paper conversion. The API receives `rate = 21/2200` (sats per asset unit) and `size = minFill = 2200` for this one lot.

The scripted fill names the quote by `(offerId, quoteId)`. On the verified WebSocket event the hedger owes a **sale of 21 cbBTC base units** on fake Base, not a sale of 2,200 units. The SQLite row keyed by `(maker, trade_id)` commits the original event and signed quote, exact sale quantity, minimum USDC output and unique attempt ID before submission. Only insertion of a new row permits submission.

The fake venue logs every call and withholds the first accepted receipt. The test observes acceptance, checks the unfinished row on disk, then discards the client while its submission is suspended. A new client opens the same journal, restores the original quote without signing again and subscribes from the prior checkpoint (the beginning for this first fill). It looks up the saved attempt instead of submitting again. The receipt and exclusive delivery cursor commit together; a missing receipt leaves the outcome unresolved. The test checks the original receipt and exactly one submission, not just a deduplicated order count.

This is one serial client and one surviving mock maker/venue, with a fresh journal per rehearsal. It does not prove maker restart, arkd verification, live price or fee discovery, venue finality, or safe execution on Base/Uniswap. The fault is cancellation at a controlled boundary, not a machine power loss. The fake's lookup is authoritative only for its own recorded sales.
