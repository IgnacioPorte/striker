-- Striker's state that must outlive a restart (crates/striker/src/store.rs): the offers resting
-- with it, the Intents RFQ swaps (whose live quotes and unsettled deposits reserve the makers'
-- units), and the latest renewal per offer. Taker B's orders and the round being signed stay in
-- memory: a restart ends them.
--
-- Amounts, quote fields and unix times are u64 below 2^63 (the covenant's range), stored as
-- BIGINT. Outpoints are 'txid:vout'; transactions are consensus-encoded.

-- Whose database this is: Striker's key (compressed hex). It refuses to start on another's.
CREATE TABLE striker (
    id SMALLINT PRIMARY KEY CHECK (id = 1),
    pubkey TEXT NOT NULL,
    -- How long a fresh batch's coins live (seconds), learned from a renewal.
    vtxo_lifetime BIGINT,
    created_at BIGINT NOT NULL
);

-- A maker's offer resting with Striker: its covenant terms (the script is derived from them and
-- the operator, and checked against `script` on load), the signed quote, and its current coin.
CREATE TABLE offers (
    script BYTEA PRIMARY KEY,
    maker TEXT NOT NULL,
    epoch BIGINT NOT NULL,
    asset TEXT NOT NULL,
    -- The renew terms the address commits to: Striker's key (compressed hex), window, fee cap.
    renew_striker TEXT NOT NULL,
    renew_window BIGINT NOT NULL,
    max_fee BIGINT NOT NULL,
    rate_num BIGINT NOT NULL,
    rate_den BIGINT NOT NULL,
    floor BIGINT NOT NULL,
    min_fill BIGINT NOT NULL,
    expiry BIGINT NOT NULL,
    message BYTEA NOT NULL,
    signature BYTEA NOT NULL,
    coin TEXT NOT NULL,
    sats BIGINT NOT NULL,
    units BIGINT NOT NULL,
    -- The transaction that created `coin`.
    prev_tx BYTEA NOT NULL,
    expires_at BIGINT,
    -- A renewal intent holds the coin: out of the book.
    renewing BOOLEAN NOT NULL,
    updated_at BIGINT NOT NULL
);

-- One Intents RFQ from quote to settlement. While quoted, funded or filling it reserves `units`
-- of the offer at `offer_script`.
CREATE TABLE swaps (
    rfq_id TEXT PRIMARY KEY,
    -- The client's Nostr key: only it may ask for the status.
    client TEXT NOT NULL,
    state TEXT NOT NULL CHECK (state IN ('quoted', 'funded', 'filling', 'settled', 'failed')),
    updated_at BIGINT NOT NULL,
    -- The rfq_quote message as sent (JSON), repeated to a client that asks again.
    quote TEXT NOT NULL,
    -- The deposit contract's terms (asset-swap-directed-nonce-v2); `units` is its amount.
    receiver BYTEA NOT NULL,
    user_key TEXT NOT NULL,
    taker TEXT NOT NULL,
    asset TEXT NOT NULL,
    nonce BYTEA NOT NULL,
    address TEXT NOT NULL,
    script BYTEA NOT NULL,
    from_amount BIGINT NOT NULL,
    -- The allocation: the offer that fills it, the sats its maker receives, the units sold.
    offer_script BYTEA NOT NULL,
    maker_sats BIGINT NOT NULL,
    units BIGINT NOT NULL,
    carrier BIGINT NOT NULL,
    valid_until BIGINT NOT NULL,
    -- The funded deposit.
    coin TEXT,
    coin_sats BIGINT,
    coin_prev_tx BYTEA,
    -- The round transaction it was last put in, recorded before Striker submits it: a deposit
    -- found spent by it after a restart was settled.
    round_txid TEXT,
    fill_txid TEXT,
    reason TEXT
);

CREATE INDEX swaps_open ON swaps (state) WHERE state IN ('quoted', 'funded', 'filling');
CREATE INDEX swaps_by_update ON swaps (updated_at);

-- The latest renewal of each offer, by the offer's script.
CREATE TABLE renewals (
    offer_script BYTEA PRIMARY KEY,
    state TEXT NOT NULL CHECK (
        state IN ('registering', 'registered', 'forfeiting', 'unknown', 'renewed', 'failed', 'refused')
    ),
    coin TEXT NOT NULL,
    expires_at BIGINT NOT NULL,
    deadline BIGINT NOT NULL,
    intent_id TEXT,
    fee BIGINT,
    attempts INTEGER NOT NULL,
    retry_at BIGINT NOT NULL,
    error TEXT,
    renewed TEXT,
    updated_at BIGINT NOT NULL
);
