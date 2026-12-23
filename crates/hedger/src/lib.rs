//! One priced bid and one synthetic Base sale, driven serially by the loopback rehearsal.

mod maker;
mod pricing;

pub use pricing::value_gas;
pub use pricing::Bid;
pub use pricing::BidInput;
use serde_json::Value;
use sqlx::sqlite::SqliteConnectOptions;
use sqlx::sqlite::SqliteSynchronous;
use sqlx::ConnectOptions;
use sqlx::SqliteConnection;
use std::future::Future;
use std::net::SocketAddr;
use std::path::Path;
use striker_common::wire::parse_amount;

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

#[derive(Debug, PartialEq, Eq, Clone)]
pub struct SellCbBtc {
    pub attempt_id: String,
    /// cbBTC has eight decimals: sell one base unit per sat actually received on Arkade.
    pub units: u64,
    /// Minimum proceeds in six-decimal USDC base units, after the slippage buffer.
    pub min_output_usdc_raw: u64,
}

/// The only executor used by this rehearsal is the test's independently observable fake.
pub trait FakeBaseVenue {
    fn sell_cb_btc(&mut self, sale: &SellCbBtc) -> impl Future<Output = Result<String>>;
    fn receipt(&mut self, attempt_id: &str) -> Result<Option<String>>;
}

pub struct Hedger {
    db: SqliteConnection,
    maker: String,
    quote: Value,
    // Present only for a new lot. A replay must use the obligation already in the journal.
    bid: Option<Bid>,
    stream: maker::Stream,
}

impl Hedger {
    /// The fixture must outlive both clients. Its loopback address scopes this rehearsal's IDs;
    /// it is not an authenticated maker identity or evidence of continuity after a maker reset.
    /// Provide a priced lot for a new quote, or `None` to restore a journaled quote only.
    pub async fn open(
        addr: SocketAddr,
        offer: &str,
        journal: &Path,
        bid: Option<Bid>,
    ) -> Result<Self> {
        if !addr.ip().is_loopback() {
            return Err("rehearsal requires a loopback maker".into());
        }
        let mut db = SqliteConnectOptions::new()
            .filename(journal)
            .create_if_missing(true)
            .synchronous(SqliteSynchronous::Full)
            .connect()
            .await?;
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS hedge (
            maker TEXT NOT NULL, trade_id TEXT NOT NULL, offer_id TEXT NOT NULL, fill TEXT NOT NULL,
            attempt_id TEXT NOT NULL UNIQUE, sell_cbbtc_units TEXT NOT NULL,
            min_output_usdc_raw TEXT NOT NULL, receipt TEXT, checkpoint TEXT,
            PRIMARY KEY (maker, trade_id),
            CHECK ((receipt IS NULL) = (checkpoint IS NULL)))",
        )
        .execute(&mut db)
        .await?;
        let maker = addr.to_string();
        // Restore the original quote without issuing a quote command during reconciliation.
        // Prefer the last completed row's checkpoint. With only an unfinished first fill,
        // that fill has the original quote and its NULL checkpoint means replay from the start.
        let saved: Option<(String, Option<String>)> = sqlx::query_as(
            "SELECT fill, checkpoint FROM hedge WHERE maker = ? AND offer_id = ?
             ORDER BY checkpoint IS NOT NULL DESC, rowid DESC LIMIT 1",
        )
        .bind(&maker)
        .bind(offer)
        .fetch_optional(&mut db)
        .await?;
        let (quote, since, bid) = match saved {
            Some((fill, cursor)) => {
                let fill: Value = serde_json::from_str(&fill)?;
                (
                    fill.get("quote").ok_or("missing journaled quote")?.clone(),
                    cursor,
                    None,
                )
            }
            None => {
                let bid = bid.ok_or("no journaled quote and no bid for a new lot")?;
                (maker::post_bid(addr, offer, &bid).await?, None, Some(bid))
            }
        };
        let stream = maker::subscribe(addr, offer, since).await?;
        Ok(Self {
            db,
            maker,
            quote,
            bid,
            stream,
        })
    }

    pub fn quote(&self) -> &Value {
        &self.quote
    }

    /// Hedge the first trade, waiting for a live trade if replay is empty.
    pub async fn hedge_next(mut self, venue: &mut impl FakeBaseVenue) -> Result<String> {
        loop {
            if let maker::Event::Fill(fill) = maker::next_event(&mut self.stream).await? {
                return self.hedge_fill(fill, venue).await;
            }
        }
    }

    /// Handle the one scripted trade during catch-up, without waiting for a live trade.
    /// `None` means replay was empty, not that a new delivery checkpoint was committed.
    pub async fn hedge_replay(mut self, venue: &mut impl FakeBaseVenue) -> Result<Option<String>> {
        match maker::next_event(&mut self.stream).await? {
            maker::Event::Fill(fill) => self.hedge_fill(fill, venue).await.map(Some),
            maker::Event::ReplayComplete => Ok(None),
        }
    }

    // A replay reconciles the durable attempt by ID. A negative lookup is not permission
    // to sell again after an uncertain submission.
    async fn hedge_fill(mut self, fill: Value, venue: &mut impl FakeBaseVenue) -> Result<String> {
        if fill["side"] != "buyBtc"
            || fill["offerId"] != self.quote["offerId"]
            || fill["quote"] != self.quote
        {
            return Err("verified fill is not for our original buyBtc quote".into());
        }
        let field = |name: &str| {
            fill[name]
                .as_str()
                .filter(|s| !s.is_empty())
                .ok_or_else(|| format!("missing fill {name}"))
        };
        let trade = field("tradeId")?;
        let cursor = field("cursor")?;
        let sats = field("sats")?;
        let units = parse_amount(sats)
            .filter(|n| *n > 0)
            .ok_or("invalid received sats")?;

        // The quote prices one exact-input lot, not a curve that can be scaled to other sizes.
        // Journal the verified fill, both sale bounds and a unique attempt before submitting.
        let inserted = if let Some(bid) = self.bid {
            if units != bid.quantity_sats
                || parse_amount(field("units")?) != Some(bid.max_payout_demo_raw)
            {
                return Err("verified fill does not match the priced lot".into());
            }
            sqlx::query(
                "INSERT INTO hedge (
                    maker, trade_id, offer_id, fill, attempt_id, sell_cbbtc_units, min_output_usdc_raw
                 ) VALUES (?, ?, ?, ?, lower(hex(randomblob(16))), ?, ?)
                 ON CONFLICT(maker, trade_id) DO NOTHING",
            )
            .bind(&self.maker)
            .bind(trade)
            .bind(field("offerId")?)
            .bind(fill.to_string())
            .bind(sats)
            .bind(bid.min_output_usdc_raw.to_string())
            .execute(&mut self.db)
            .await?
            .rows_affected()
        } else {
            0
        };
        let (original, id, amount, min_output, receipt): (
            String,
            String,
            String,
            String,
            Option<String>,
        ) = sqlx::query_as(
            "SELECT fill, attempt_id, sell_cbbtc_units, min_output_usdc_raw, receipt FROM hedge
                 WHERE maker = ? AND trade_id = ?",
        )
        .bind(&self.maker)
        .bind(trade)
        .fetch_one(&mut self.db)
        .await?;
        if serde_json::from_str::<Value>(&original)? != fill || amount != sats {
            return Err("replay conflicts with the journaled fill or sale".into());
        }
        if let Some(receipt) = receipt {
            return Ok(receipt);
        }
        let sale = SellCbBtc {
            attempt_id: id,
            units,
            min_output_usdc_raw: parse_amount(&min_output)
                .filter(|&n| n > 0)
                .ok_or("invalid journaled minimum USDC output")?,
        };
        let receipt = if inserted == 1 {
            venue.sell_cb_btc(&sale).await?
        } else {
            venue
                .receipt(&sale.attempt_id)?
                .ok_or("sale outcome unknown; reconciliation required")?
        };
        sqlx::query("UPDATE hedge SET receipt = ?, checkpoint = ? WHERE attempt_id = ?")
            .bind(&receipt)
            .bind(cursor)
            .bind(&sale.attempt_id)
            .execute(&mut self.db)
            .await?;
        Ok(receipt)
    }
}
