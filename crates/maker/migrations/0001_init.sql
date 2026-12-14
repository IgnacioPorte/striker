-- The maker's own state, so a restarted maker resumes its offers instead of forgetting them.
-- Amounts and quote fields are u64 below 2^63 (the covenant's range), stored as INTEGER.

-- Whose store this is: the maker key's x-only public key. The secret stays in the config.
CREATE TABLE maker (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    pubkey TEXT NOT NULL,
    created_at INTEGER NOT NULL
);

-- One offer covenant per asset: its terms, and what was moved into it.
CREATE TABLE offers (
    asset TEXT PRIMARY KEY NOT NULL,
    epoch INTEGER NOT NULL,
    -- Striker's cosigner key (compressed hex) and the renew window the address commits to.
    striker TEXT NOT NULL,
    renew_window INTEGER NOT NULL,
    address TEXT NOT NULL,
    sats INTEGER NOT NULL,
    units INTEGER NOT NULL,
    -- 'funding' until the funding transaction is known to have landed, then 'resting'.
    state TEXT NOT NULL CHECK (state IN ('funding', 'resting')),
    -- The coin the maker funded or last found at the address (txid:vout).
    coin TEXT,
    updated_at INTEGER NOT NULL
);

-- Every quote the maker signed, newest last. A new quote always expires later than the last one.
CREATE TABLE quotes (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    asset TEXT NOT NULL REFERENCES offers (asset),
    epoch INTEGER NOT NULL,
    rate_num INTEGER NOT NULL,
    rate_den INTEGER NOT NULL,
    floor INTEGER NOT NULL,
    min_fill INTEGER NOT NULL,
    expiry INTEGER NOT NULL,
    message TEXT NOT NULL,
    signature TEXT NOT NULL,
    -- Set once Striker accepted it.
    accepted INTEGER NOT NULL DEFAULT 0,
    created_at INTEGER NOT NULL
);

CREATE INDEX quotes_by_offer ON quotes (asset, epoch, id);
