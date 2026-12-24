-- Old makers copied book outpoints but kept funding amounts. Anchor these once, on arkd.
ALTER TABLE offers ADD COLUMN needs_anchor INTEGER NOT NULL DEFAULT 0;
UPDATE offers SET needs_anchor = 1 WHERE state = 'resting';

-- The journal is also the subscription checkpoint: MAX(cursor) for this offer.
-- Report time is not a clock for either timeout or verification.
CREATE TABLE offer_reports (
    offer_id TEXT NOT NULL,
    cursor INTEGER NOT NULL,
    received_at_ms INTEGER NOT NULL,
    trade_id TEXT,
    old_coin TEXT,
    state TEXT NOT NULL,
    report TEXT NOT NULL,
    dispute TEXT,
    PRIMARY KEY (offer_id, cursor)
);
CREATE INDEX reports_by_trade ON offer_reports (offer_id, trade_id, cursor);
CREATE INDEX reports_by_coin ON offer_reports (offer_id, old_coin);
CREATE INDEX disputed_reports ON offer_reports (dispute) WHERE dispute IS NOT NULL;

-- One successor per predecessor. Amounts here are observed, not copied from a report.
CREATE TABLE movements (
    offer_id TEXT NOT NULL,
    old_coin TEXT PRIMARY KEY NOT NULL,
    new_coin TEXT NOT NULL UNIQUE,
    txid TEXT NOT NULL,
    remaining_sats INTEGER NOT NULL,
    remaining_units INTEGER NOT NULL,
    verified_at_ms INTEGER NOT NULL,
    trade_id TEXT UNIQUE,
    quote_id INTEGER REFERENCES quotes (id),
    sats INTEGER,
    units INTEGER,
    fee INTEGER,
    CHECK ((trade_id IS NOT NULL AND quote_id IS NOT NULL AND sats IS NOT NULL AND units IS NOT NULL AND fee IS NULL)
        OR (trade_id IS NULL AND quote_id IS NULL AND sats IS NULL AND units IS NULL AND fee IS NOT NULL))
);
CREATE VIEW verified_trades AS SELECT * FROM movements WHERE trade_id IS NOT NULL;
CREATE VIEW renewals AS SELECT * FROM movements WHERE fee IS NOT NULL;

-- Only the latest report reserves exposure. A dispute survives subsequent reports;
-- a late replay cannot reserve an already accounted sale a second time.
CREATE VIEW trades AS
    SELECT r.offer_id, r.trade_id, r.cursor,
        CASE WHEN EXISTS (SELECT 1 FROM offer_reports d WHERE d.offer_id=r.offer_id
                        AND d.trade_id=r.trade_id AND d.dispute IS NOT NULL) THEN 'disputed'
             WHEN v.trade_id IS NOT NULL THEN 'verified'
             -- A different finalized spend precludes this submitted transaction. An
             -- unspent coin or an unavailable indexer cannot prove the same thing.
             WHEN r.state='submitted' AND EXISTS (SELECT 1 FROM movements m
                 WHERE m.offer_id=r.offer_id AND m.old_coin=r.old_coin
                   AND m.txid<>json_extract(r.report, '$.txid')) THEN 'failed'
             ELSE r.state END AS state,
        COALESCE(v.sats, CAST(json_extract(r.report, '$.sats') AS INTEGER)) AS sats,
        COALESCE(v.units, CAST(json_extract(r.report, '$.units') AS INTEGER)) AS units
    FROM offer_reports r LEFT JOIN verified_trades v ON v.offer_id=r.offer_id AND v.trade_id=r.trade_id
    WHERE r.trade_id IS NOT NULL AND r.cursor=(SELECT MAX(cursor) FROM offer_reports
        WHERE offer_id=r.offer_id AND trade_id=r.trade_id)
    UNION ALL
    SELECT offer_id, trade_id, NULL, 'verified', sats, units FROM verified_trades v
    WHERE NOT EXISTS (SELECT 1 FROM offer_reports WHERE offer_id=v.offer_id AND trade_id=v.trade_id);
CREATE VIEW pending_trades AS SELECT * FROM trades WHERE state NOT IN ('failed','verified');
