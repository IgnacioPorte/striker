-- The public event log (docs/api.md §6.1): every trade state and renewal Striker reported, in the
-- order it reported them. `seq` is the event's cursor; clients that reconnect replay from it.
-- Events are written before they are sent, so a cursor a client saw is never reused.
CREATE TABLE events (
    seq BIGSERIAL PRIMARY KEY,
    kind TEXT NOT NULL CHECK (kind IN ('trade', 'renewal')),
    -- The offer's script, hex: the `offer:<offerId>` topic.
    offer_id TEXT NOT NULL,
    -- Trades only: the trade, its state, and (internal, not in `body`) the round transaction, the
    -- offer coin it spends and the coin it creates, so a restart can settle or fail a trade it
    -- left open.
    trade_id TEXT,
    state TEXT CHECK (state IN ('matched', 'submitted', 'settled', 'failed')),
    txid TEXT,
    old_coin TEXT,
    new_coin TEXT,
    time BIGINT NOT NULL,
    -- The event as sent (JSON), its cursor left out.
    body TEXT NOT NULL
);

CREATE INDEX events_by_offer ON events (offer_id, seq);
CREATE INDEX events_by_trade ON events (trade_id, seq) WHERE trade_id IS NOT NULL;
CREATE INDEX events_open_trades ON events (seq) WHERE state IN ('matched', 'submitted');
