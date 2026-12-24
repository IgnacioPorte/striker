//! Reports and observations can arrive in either order. Both writers check the other side
//! inside the same SQLite transaction. No network I/O while holding the writer.

use super::int;
use super::now;
use super::uint;
use super::OfferRow;
use super::Store;
use crate::verified::Funding;
use crate::verified::Movement;
use crate::verified::Spend;
use crate::SIDE;
use bitcoin::hashes::sha256;
use bitcoin::hashes::Hash;
use bitcoin::OutPoint;
use sqlx::Acquire;
use sqlx::SqliteConnection;
use striker_common::ark::now_ms;
use striker_common::error::Context;
use striker_common::wire;
use striker_common::wire::Event;
use striker_common::wire::TradeState;
use striker_common::Error;
use striker_common::Result;

/// Allow the terminal event to arrive first. Elapsed time is never evidence of a fill.
const SUBMISSION_TIMEOUT_MS: i64 = 10_000;

fn point(coin: &wire::CoinRef) -> String {
    format!("{}:{}", coin.txid, coin.vout)
}

impl Store {
    pub(crate) async fn resting_assets(&self) -> Result<Vec<String>> {
        sqlx::query_scalar!("SELECT asset FROM offers WHERE state = 'resting'")
            .fetch_all(&self.pool)
            .await
            .context("store: resting assets")
    }

    pub(crate) async fn needs_anchor(&self, asset: &str) -> Result<bool> {
        Ok(
            sqlx::query_scalar!("SELECT needs_anchor FROM offers WHERE asset = ?", asset)
                .fetch_one(&self.pool)
                .await
                .context("store: funding anchor")?
                != 0,
        )
    }

    pub(crate) async fn anchor(&self, asset: &str, funding: Funding) -> Result<()> {
        let coin = funding.coin.to_string();
        let sats = int(funding.sats, "funding sats")?;
        let units = int(funding.units, "funding units")?;
        sqlx::query!(
            "UPDATE offers SET coin = ?, sats = ?, units = ?, needs_anchor = 0
             WHERE asset = ? AND needs_anchor = 1",
            coin,
            sats,
            units,
            asset
        )
        .execute(&self.pool)
        .await
        .context("store: restore funding anchor")?;
        Ok(())
    }

    pub(crate) async fn cursor(&self, offer: &str) -> Result<u64> {
        let cursor = sqlx::query_scalar!(
            "SELECT MAX(cursor) FROM offer_reports WHERE offer_id = ?",
            offer
        )
        .fetch_one(&self.pool)
        .await
        .context("store: offer cursor")?;
        uint(cursor.unwrap_or(0), "cursor")
    }

    /// A failed attempt releases just that reservation. Settlement without evidence and
    /// disputes remain exposure. This gate is global, including on startup and repricing.
    pub(crate) async fn can_quote(&self) -> Result<()> {
        if let Some(reason) = sqlx::query_scalar!(
            r#"SELECT dispute AS "reason!: String" FROM offer_reports WHERE dispute IS NOT NULL
               UNION ALL SELECT 'trade pending reconciliation' FROM pending_trades
               UNION ALL SELECT 'renewal pending reconciliation' FROM offer_reports r
               WHERE trade_id IS NULL AND NOT EXISTS
                 (SELECT 1 FROM renewals m WHERE m.old_coin=r.old_coin AND m.offer_id=r.offer_id)
               LIMIT 1"#
        )
        .fetch_optional(&self.pool)
        .await
        .context("store: dispute")?
        {
            return Err(Error(reason));
        }
        Ok(())
    }

    /// Positive evidence contradicting the signed terms is different from a missing RPC.
    /// If there is no report yet, keep the predecessor and retry; never synthesize a trade.
    pub(crate) async fn reject_fill(&self, offer: &str, new: OutPoint, why: &str) -> Result<Error> {
        let id = wire::trade_id(new);
        let reason = format!("DISPUTED offer {offer} trade {id}: {why}; quoting stopped");
        sqlx::query!(
            "UPDATE offer_reports SET dispute = ? WHERE offer_id = ? AND trade_id = ? AND dispute IS NULL",
            reason, offer, id
        )
        .execute(&self.pool)
        .await
        .context("store: disputed fill")?;
        Ok(Error(reason))
    }

    pub(crate) async fn remember(&self, event: &Event) -> Result<()> {
        let mut tx = self.pool.begin().await.context("begin report")?;
        let cursor = int(event.cursor(), "cursor")?;
        let offer = event.offer_id();
        let ms = int(now_ms(), "report time")?;
        let body = serde_json::to_string(event).context("encode offer report")?;
        let (id, old, state) = match event {
            Event::Trade(t) => (
                Some(t.trade_id.as_str()),
                t.old_coin.as_ref().map(point),
                t.state.as_str(),
            ),
            Event::Renewal(r) => (None, Some(point(&r.old_coin)), "renewal"),
        };
        sqlx::query!(
            "INSERT INTO offer_reports (offer_id, cursor, received_at_ms, trade_id, old_coin, state, report)
               VALUES (?, ?, ?, ?, ?, ?, ?)",
            offer, cursor, ms, id, old, state, body
        )
        .execute(&mut *tx)
        .await
        .context("store: offer report")?;
        let dispute = contradiction(&mut tx, event).await?;
        if let Some(reason) = &dispute {
            dispute_report(&mut tx, offer, cursor, reason).await?;
        }
        tx.commit().await.context("commit report")?;
        if let Some(reason) = dispute {
            return Err(Error(reason));
        }
        Ok(())
    }

    /// Publish the movement and the new balance together or neither. A savepoint lets us
    /// check the exact same columns as a late report, without ever publishing a bad row.
    pub(crate) async fn record(
        &self,
        offer: &str,
        row: &OfferRow,
        movement: &Movement,
        allow_unreported: bool,
    ) -> Result<()> {
        let old = movement.old.to_string();
        let new = movement.new.to_string();
        let remaining_sats = int(movement.remaining_sats, "remaining sats")?;
        let remaining_units = int(movement.remaining_units, "remaining units")?;
        let epoch = int(row.epoch, "epoch")?;
        let mut tx = self.pool.begin().await.context("begin movement")?;
        let (txid, id, signature, sats, units, fee) = match &movement.spend {
            Spend::Fill { quote, sats, units } => (
                movement.new.txid.to_string(),
                Some(wire::trade_id(movement.new)),
                Some(hex::encode(quote.signature.serialize())),
                Some(int(*sats, "fill sats")?),
                Some(int(*units, "fill units")?),
                None,
            ),
            Spend::Renewal { commitment, fee } => (
                commitment.to_string(),
                None,
                None,
                None,
                None,
                Some(int(*fee, "renewal fee")?),
            ),
        };
        // A distinct failed attempt may carry this same oldCoin, including on its prior
        // submitted report. Wait for a *current* submission, never a superseded one.
        let reports = sqlx::query!(
            "SELECT report, cursor, state, received_at_ms FROM offer_reports r
             WHERE offer_id = ? AND (trade_id = ? OR (old_coin = ? AND
               (state IN ('settled', 'renewal') OR (state = 'submitted' AND NOT EXISTS
                 (SELECT 1 FROM offer_reports n WHERE n.offer_id = r.offer_id
                  AND n.trade_id = r.trade_id AND n.cursor > r.cursor)))))
             ORDER BY cursor",
            offer,
            id,
            old
        )
        .fetch_all(&mut *tx)
        .await
        .context("store: movement reports")?;
        let ms = int(now_ms(), "verification time")?;
        match reports.last() {
            Some(last)
                if matches!(last.state.as_str(), "matched" | "submitted")
                    && ms - last.received_at_ms < SUBMISSION_TIMEOUT_MS =>
            {
                return Err(Error::msg("awaiting settlement report"))
            }
            None if !allow_unreported => return Err(Error::msg("awaiting offer replay")),
            _ => {}
        }
        let mut candidate = tx.begin().await.context("stage movement")?;
        sqlx::query!(
            "INSERT INTO movements (offer_id, old_coin, new_coin, txid, remaining_sats,
                remaining_units, verified_at_ms, trade_id, quote_id, sats, units, fee)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?,
                (SELECT id FROM quotes WHERE asset = ? AND epoch = ? AND signature = ?), ?, ?, ?)",
            offer,
            old,
            new,
            txid,
            remaining_sats,
            remaining_units,
            ms,
            id,
            row.asset,
            epoch,
            signature,
            sats,
            units,
            fee
        )
        .execute(&mut *candidate)
        .await
        .context("store: verified movement")?;
        for report in reports {
            let event: Event = serde_json::from_str(&report.report).context("decode report")?;
            if let Some(reason) = contradiction(&mut candidate, &event).await? {
                candidate.rollback().await.context("discard movement")?;
                dispute_report(&mut tx, offer, report.cursor, &reason).await?;
                tx.commit().await.context("commit dispute")?;
                return Err(Error(reason));
            }
        }
        candidate.commit().await.context("checked movement")?;
        let secs = now();
        let advanced = sqlx::query!(
            "UPDATE offers SET coin = ?, sats = ?, units = ?, updated_at = ?
             WHERE asset = ? AND epoch = ? AND state = 'resting' AND coin = ?",
            new,
            remaining_sats,
            remaining_units,
            secs,
            row.asset,
            epoch,
            old
        )
        .execute(&mut *tx)
        .await
        .context("advance offer")?;
        if advanced.rows_affected() != 1 {
            return Err(Error::msg("verified predecessor is not current"));
        }
        tx.commit().await.context("commit verified movement")
    }
}

async fn dispute_report(
    db: &mut SqliteConnection,
    offer: &str,
    cursor: i64,
    reason: &str,
) -> Result<()> {
    sqlx::query!(
        "UPDATE offer_reports SET dispute = ? WHERE offer_id = ? AND cursor = ?",
        reason,
        offer,
        cursor
    )
    .execute(db)
    .await
    .context("store: dispute")?;
    Ok(())
}

/// No indexed movement yet is a retry, not a contradiction. Match a trade by its stable
/// identity even at `matched` (no coins), or a claimed spend by the predecessor it names.
async fn contradiction(db: &mut SqliteConnection, event: &Event) -> Result<Option<String>> {
    let offer = event.offer_id();
    let (id, old) = match event {
        Event::Trade(t) => (
            Some(t.trade_id.as_str()),
            t.old_coin
                .as_ref()
                .filter(|_| matches!(t.state, TradeState::Submitted | TradeState::Settled))
                .map(point),
        ),
        Event::Renewal(r) => (None, Some(point(&r.old_coin))),
    };
    let movement = sqlx::query!(
        r#"SELECT m.*, q.asset AS "asset?", q.message AS "message?", q.rate_num AS "num?",
                  q.rate_den AS "den?", q.expiry AS "expiry?"
           FROM movements m LEFT JOIN quotes q ON q.id = m.quote_id
           WHERE m.offer_id = ? AND (m.trade_id = ? OR m.old_coin = ?)"#,
        offer,
        id,
        old
    )
    .fetch_optional(db)
    .await
    .context("store: check movement")?;
    let Some(m) = movement else {
        return Ok(None);
    };
    let matches = match event {
        Event::Trade(t) if m.trade_id.as_ref() == Some(&t.trade_id) => {
            let msg = hex::decode(m.message.context("missing quote")?).context("quote message")?;
            t.state != TradeState::Failed
                && t.side == SIDE.function()
                && m.asset.as_ref() == Some(&t.asset_id)
                && t.quote.quote_id == sha256::Hash::hash(&msg).to_string()
                && t.quote.rate.num == m.num.context("missing rate")?.to_string()
                && t.quote.rate.den == m.den.context("missing rate")?.to_string()
                && t.quote.expiry == m.expiry.context("missing expiry")?.to_string()
                && t.sats == m.sats.context("missing sats")?.to_string()
                && t.units == m.units.context("missing units")?.to_string()
                && t.remaining.sats == m.remaining_sats.to_string()
                && t.remaining.units == m.remaining_units.to_string()
                && (t.state == TradeState::Matched
                    || (t.txid.as_ref() == Some(&m.txid)
                        && t.old_coin.as_ref().map(point).as_ref() == Some(&m.old_coin)
                        && t.new_coin.as_ref().map(point).as_ref() == Some(&m.new_coin)))
        }
        Event::Renewal(r) => {
            r.txid == m.txid
                && point(&r.new_coin) == m.new_coin
                && m.fee.is_some_and(|fee| r.fee == fee.to_string())
        }
        // Another submitted transaction can have lost the race. A settled claim, or
        // a different ID for this very transaction on this offer, is inconsistent.
        Event::Trade(t) => {
            t.state == TradeState::Submitted && t.txid.as_ref().is_some_and(|id| *id != m.txid)
        }
    };
    Ok((!matches).then(|| {
        format!("DISPUTED offer {offer} report {} ({}) differs from arkd and signed terms; quoting stopped",
            event.cursor(), id.unwrap_or("renewal"))
    }))
}
