-- The offer's cap on what a renewal may pay arkd as fee (sats): a constructor value of the offer
-- covenant, so the address commits to it and a resumed offer must keep it. Rows from before this
-- column hold covenants without it; the maker refuses them (their address no longer matches).
ALTER TABLE offers ADD COLUMN max_fee INTEGER NOT NULL DEFAULT 0;
