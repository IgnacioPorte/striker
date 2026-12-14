# striker-hedger restart rehearsal

Run `cargo test --locked -p striker-mock-maker --test local_api hedger_restart`. The integration test lives with the mock so Cargo can launch its binary on an ephemeral loopback port. No credentials, chain client or funds are used.

The Rust client sends one fixed `buyBtc` quote command over HTTP. The maker sells 2,000 Arkade asset units for 21 sats in a scripted fill. On the verified WebSocket event the hedger owes a **sale of 21 cbBTC base units** on fake Base, not a sale of 2,000 units. The SQLite row keyed by `(maker, trade_id)` commits the original event and signed quote, sale quantity and unique attempt ID before submission. Only insertion of a new row permits submission.

The fake venue logs every call and withholds the first accepted receipt. The test observes acceptance, checks the unfinished row on disk, then discards the client while its submission is suspended. A new client opens the same journal, restores the original quote without signing again and subscribes from the prior checkpoint (the beginning for this first fill). It looks up the saved attempt instead of submitting again. The receipt and exclusive delivery cursor commit together; a missing receipt leaves the outcome unresolved. The test checks the original receipt and exactly one submission, not just a deduplicated order count.

This is one serial client and one surviving mock maker/venue. It does not prove maker restart or journal continuity, arkd verification, hedge pricing, venue finality, or safe execution on Base/Uniswap. The fault is cancellation at a controlled boundary, not a machine power loss. The fake's lookup is authoritative only for its own recorded sales.
