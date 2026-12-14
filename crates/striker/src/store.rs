//! Striker's Postgres store (sqlx; schema in `migrations/`): the only place with SQL. Rows are
//! plain data; [`crate::persist`] turns the engine's state into rows and back.
//!
//! Every write is one [`Changes`] applied in one transaction, so the database always holds a state
//! the engine was in. Queries are checked at compile time against `.sqlx/` (offline data,
//! committed); regenerate it after changing a query or migration (`scripts/sqlx-prepare.sh`).

use crate::ark;
use crate::error::Context;
use crate::Error;
use crate::Result;
use sqlx::postgres::PgPoolOptions;
use sqlx::PgPool;
use std::time::Duration;

pub struct Store {
    pool: PgPool,
}

/// A resting offer as stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OfferRow {
    pub script: Vec<u8>,
    pub maker: String,
    pub epoch: u64,
    pub asset: String,
    pub renew_striker: String,
    pub renew_window: i64,
    pub max_fee: u64,
    pub rate_num: u64,
    pub rate_den: u64,
    pub floor: u64,
    pub min_fill: u64,
    pub expiry: u64,
    pub message: Vec<u8>,
    pub signature: Vec<u8>,
    /// `txid:vout`.
    pub coin: String,
    pub sats: u64,
    pub units: u64,
    pub prev_tx: Vec<u8>,
    pub expires_at: Option<u64>,
    pub renewing: bool,
}

/// An Intents RFQ swap as stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SwapRow {
    pub rfq_id: String,
    pub client: String,
    pub state: String,
    pub updated_at: u64,
    pub quote: String,
    pub receiver: Vec<u8>,
    pub user_key: String,
    pub taker: String,
    pub asset: String,
    pub nonce: Vec<u8>,
    pub address: String,
    pub script: Vec<u8>,
    pub from_amount: u64,
    pub offer_script: Vec<u8>,
    pub maker_sats: u64,
    pub units: u64,
    pub carrier: u64,
    pub valid_until: u64,
    pub coin: Option<DepositRow>,
    pub round_txid: Option<String>,
    pub fill_txid: Option<String>,
    pub reason: Option<String>,
}

/// A funded deposit as stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DepositRow {
    /// `txid:vout`.
    pub coin: String,
    pub sats: u64,
    pub prev_tx: Option<Vec<u8>>,
}

/// An offer's latest renewal as stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenewalRow {
    pub offer_script: Vec<u8>,
    pub state: String,
    pub coin: String,
    pub expires_at: u64,
    pub deadline: u64,
    pub intent_id: Option<String>,
    pub fee: Option<u64>,
    pub attempts: u32,
    pub retry_at: u64,
    pub error: Option<String>,
    pub renewed: Option<String>,
}

/// One event of the public log (`migrations/0002_events.sql`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventRow {
    /// Its cursor; ignored on insert.
    pub seq: u64,
    pub kind: String,
    pub offer_id: String,
    pub trade_id: Option<String>,
    pub state: Option<String>,
    pub txid: Option<String>,
    /// `txid:vout`.
    pub old_coin: Option<String>,
    pub new_coin: Option<String>,
    pub time: u64,
    pub body: String,
}

/// Which events a replay wants: every trade, and everything about these offers.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct EventFilter {
    pub trades: bool,
    pub offers: Vec<String>,
}

/// What one write changes, applied in one transaction.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Changes {
    pub offers: Vec<OfferRow>,
    /// Scripts of offers that left Striker.
    pub removed_offers: Vec<Vec<u8>>,
    pub swaps: Vec<SwapRow>,
    pub renewals: Vec<RenewalRow>,
    pub removed_renewals: Vec<Vec<u8>>,
    pub vtxo_lifetime: Option<u64>,
}

impl Changes {
    pub fn is_empty(&self) -> bool {
        self == &Self::default()
    }
}

/// Everything [`Store::load`] returns.
#[derive(Debug, Default)]
pub struct Loaded {
    pub offers: Vec<OfferRow>,
    pub swaps: Vec<SwapRow>,
    pub renewals: Vec<RenewalRow>,
    pub vtxo_lifetime: Option<u64>,
}

fn int(v: u64, what: &str) -> Result<i64> {
    i64::try_from(v).map_err(|_| Error(format!("store: {what} out of range")))
}

fn uint(v: i64, what: &str) -> Result<u64> {
    u64::try_from(v).map_err(|_| Error(format!("store: {what} negative")))
}

fn opt_int(v: Option<u64>, what: &str) -> Result<Option<i64>> {
    v.map(|v| int(v, what)).transpose()
}

fn opt_uint(v: Option<i64>, what: &str) -> Result<Option<u64>> {
    v.map(|v| uint(v, what)).transpose()
}

fn now() -> i64 {
    i64::try_from(ark::now_ms() / 1000).unwrap_or(i64::MAX)
}

impl Store {
    /// Connects to `url` (e.g. `postgres://striker@localhost/striker`) and brings the schema up to
    /// date. No TLS: the database is local or on a private network.
    pub async fn connect(url: &str) -> Result<Self> {
        let pool = PgPoolOptions::new()
            .max_connections(4)
            .acquire_timeout(Duration::from_secs(10))
            .connect(url)
            .await
            .context("store: connect")?;
        sqlx::migrate!("./migrations")
            .run(&pool)
            .await
            .context("store: migrations")?;
        Ok(Self { pool })
    }

    /// Binds the database to Striker's key on first use; refuses one that belongs to another key.
    pub async fn claim(&self, pubkey: &str) -> Result<()> {
        let created = now();
        sqlx::query!(
            "INSERT INTO striker (id, pubkey, created_at) VALUES (1, $1, $2) ON CONFLICT (id) DO NOTHING",
            pubkey,
            created
        )
        .execute(&self.pool)
        .await
        .context("store: claim")?;
        let owner = sqlx::query_scalar!("SELECT pubkey FROM striker WHERE id = 1")
            .fetch_one(&self.pool)
            .await
            .context("store: claim")?;
        if owner != pubkey {
            return Err(Error(format!(
                "this database belongs to Striker {owner}, not {pubkey}"
            )));
        }
        Ok(())
    }

    /// Every offer and renewal, the swaps still open, and those that ended at or after
    /// `ended_since` (unix seconds), so their clients can still ask for the status.
    pub async fn load(&self, ended_since: u64) -> Result<Loaded> {
        let ended_since = int(ended_since, "ended_since")?;
        let mut tx = self.pool.begin().await.context("store: load")?;
        let vtxo_lifetime = sqlx::query_scalar!("SELECT vtxo_lifetime FROM striker WHERE id = 1")
            .fetch_optional(&mut *tx)
            .await
            .context("store: load striker")?
            .flatten();
        let offers = sqlx::query!(
            r#"SELECT script, maker, epoch, asset, renew_striker, renew_window, max_fee, rate_num,
                      rate_den, floor, min_fill, expiry, message, signature, coin, sats, units,
                      prev_tx, expires_at, renewing
               FROM offers ORDER BY maker, epoch, asset"#
        )
        .fetch_all(&mut *tx)
        .await
        .context("store: load offers")?
        .into_iter()
        .map(|r| {
            Ok(OfferRow {
                script: r.script,
                maker: r.maker,
                epoch: uint(r.epoch, "epoch")?,
                asset: r.asset,
                renew_striker: r.renew_striker,
                renew_window: r.renew_window,
                max_fee: uint(r.max_fee, "max_fee")?,
                rate_num: uint(r.rate_num, "rate_num")?,
                rate_den: uint(r.rate_den, "rate_den")?,
                floor: uint(r.floor, "floor")?,
                min_fill: uint(r.min_fill, "min_fill")?,
                expiry: uint(r.expiry, "expiry")?,
                message: r.message,
                signature: r.signature,
                coin: r.coin,
                sats: uint(r.sats, "sats")?,
                units: uint(r.units, "units")?,
                prev_tx: r.prev_tx,
                expires_at: opt_uint(r.expires_at, "expires_at")?,
                renewing: r.renewing,
            })
        })
        .collect::<Result<Vec<_>>>()?;
        let swaps = sqlx::query!(
            r#"SELECT rfq_id, client, state, updated_at, quote, receiver, user_key, taker, asset,
                      nonce, address, script, from_amount, offer_script, maker_sats, units,
                      carrier, valid_until, coin, coin_sats, coin_prev_tx, round_txid, fill_txid,
                      reason
               FROM swaps
               WHERE state IN ('quoted', 'funded', 'filling') OR updated_at >= $1
               ORDER BY updated_at, rfq_id"#,
            ended_since
        )
        .fetch_all(&mut *tx)
        .await
        .context("store: load swaps")?
        .into_iter()
        .map(|r| {
            let coin = match (r.coin, r.coin_sats) {
                (Some(coin), Some(sats)) => Some(DepositRow {
                    coin,
                    sats: uint(sats, "coin_sats")?,
                    prev_tx: r.coin_prev_tx,
                }),
                _ => None,
            };
            Ok(SwapRow {
                rfq_id: r.rfq_id,
                client: r.client,
                state: r.state,
                updated_at: uint(r.updated_at, "updated_at")?,
                quote: r.quote,
                receiver: r.receiver,
                user_key: r.user_key,
                taker: r.taker,
                asset: r.asset,
                nonce: r.nonce,
                address: r.address,
                script: r.script,
                from_amount: uint(r.from_amount, "from_amount")?,
                offer_script: r.offer_script,
                maker_sats: uint(r.maker_sats, "maker_sats")?,
                units: uint(r.units, "units")?,
                carrier: uint(r.carrier, "carrier")?,
                valid_until: uint(r.valid_until, "valid_until")?,
                coin,
                round_txid: r.round_txid,
                fill_txid: r.fill_txid,
                reason: r.reason,
            })
        })
        .collect::<Result<Vec<_>>>()?;
        let renewals = sqlx::query!(
            r#"SELECT offer_script, state, coin, expires_at, deadline, intent_id, fee, attempts,
                      retry_at, error, renewed
               FROM renewals ORDER BY offer_script"#
        )
        .fetch_all(&mut *tx)
        .await
        .context("store: load renewals")?
        .into_iter()
        .map(|r| {
            Ok(RenewalRow {
                offer_script: r.offer_script,
                state: r.state,
                coin: r.coin,
                expires_at: uint(r.expires_at, "expires_at")?,
                deadline: uint(r.deadline, "deadline")?,
                intent_id: r.intent_id,
                fee: opt_uint(r.fee, "fee")?,
                attempts: u32::try_from(r.attempts)
                    .map_err(|_| Error::msg("store: attempts negative"))?,
                retry_at: uint(r.retry_at, "retry_at")?,
                error: r.error,
                renewed: r.renewed,
            })
        })
        .collect::<Result<Vec<_>>>()?;
        tx.commit().await.context("store: load")?;
        Ok(Loaded {
            offers,
            swaps,
            renewals,
            vtxo_lifetime: opt_uint(vtxo_lifetime, "vtxo_lifetime")?,
        })
    }

    /// Applies `changes` in one transaction: all of them or none.
    pub async fn apply(&self, changes: &Changes) -> Result<()> {
        let updated = now();
        let mut tx = self.pool.begin().await.context("store: begin")?;
        if let Some(l) = changes.vtxo_lifetime {
            let l = int(l, "vtxo_lifetime")?;
            sqlx::query!("UPDATE striker SET vtxo_lifetime = $1 WHERE id = 1", l)
                .execute(&mut *tx)
                .await
                .context("store: vtxo lifetime")?;
        }
        for script in &changes.removed_offers {
            sqlx::query!("DELETE FROM offers WHERE script = $1", script)
                .execute(&mut *tx)
                .await
                .context("store: remove offer")?;
        }
        for o in &changes.offers {
            sqlx::query!(
                r#"INSERT INTO offers
                     (script, maker, epoch, asset, renew_striker, renew_window, max_fee, rate_num,
                      rate_den, floor, min_fill, expiry, message, signature, coin, sats, units,
                      prev_tx, expires_at, renewing, updated_at)
                   VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16,
                           $17, $18, $19, $20, $21)
                   ON CONFLICT (script) DO UPDATE SET
                     maker = EXCLUDED.maker, epoch = EXCLUDED.epoch, asset = EXCLUDED.asset,
                     renew_striker = EXCLUDED.renew_striker,
                     renew_window = EXCLUDED.renew_window, max_fee = EXCLUDED.max_fee,
                     rate_num = EXCLUDED.rate_num, rate_den = EXCLUDED.rate_den,
                     floor = EXCLUDED.floor, min_fill = EXCLUDED.min_fill,
                     expiry = EXCLUDED.expiry, message = EXCLUDED.message,
                     signature = EXCLUDED.signature, coin = EXCLUDED.coin,
                     sats = EXCLUDED.sats, units = EXCLUDED.units, prev_tx = EXCLUDED.prev_tx,
                     expires_at = EXCLUDED.expires_at, renewing = EXCLUDED.renewing,
                     updated_at = EXCLUDED.updated_at"#,
                o.script,
                o.maker,
                int(o.epoch, "epoch")?,
                o.asset,
                o.renew_striker,
                o.renew_window,
                int(o.max_fee, "max_fee")?,
                int(o.rate_num, "rate_num")?,
                int(o.rate_den, "rate_den")?,
                int(o.floor, "floor")?,
                int(o.min_fill, "min_fill")?,
                int(o.expiry, "expiry")?,
                o.message,
                o.signature,
                o.coin,
                int(o.sats, "sats")?,
                int(o.units, "units")?,
                o.prev_tx,
                opt_int(o.expires_at, "expires_at")?,
                o.renewing,
                updated
            )
            .execute(&mut *tx)
            .await
            .context("store: put offer")?;
        }
        for s in &changes.swaps {
            let (coin, coin_sats, coin_prev_tx) = match &s.coin {
                Some(c) => (
                    Some(c.coin.as_str()),
                    Some(int(c.sats, "coin_sats")?),
                    c.prev_tx.as_deref(),
                ),
                None => (None, None, None),
            };
            sqlx::query!(
                r#"INSERT INTO swaps
                     (rfq_id, client, state, updated_at, quote, receiver, user_key, taker, asset,
                      nonce, address, script, from_amount, offer_script, maker_sats, units,
                      carrier, valid_until, coin, coin_sats, coin_prev_tx, round_txid, fill_txid,
                      reason)
                   VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16,
                           $17, $18, $19, $20, $21, $22, $23, $24)
                   ON CONFLICT (rfq_id) DO UPDATE SET
                     state = EXCLUDED.state, updated_at = EXCLUDED.updated_at,
                     offer_script = EXCLUDED.offer_script, coin = EXCLUDED.coin,
                     coin_sats = EXCLUDED.coin_sats, coin_prev_tx = EXCLUDED.coin_prev_tx,
                     round_txid = EXCLUDED.round_txid, fill_txid = EXCLUDED.fill_txid,
                     reason = EXCLUDED.reason"#,
                s.rfq_id,
                s.client,
                s.state,
                int(s.updated_at, "updated_at")?,
                s.quote,
                s.receiver,
                s.user_key,
                s.taker,
                s.asset,
                s.nonce,
                s.address,
                s.script,
                int(s.from_amount, "from_amount")?,
                s.offer_script,
                int(s.maker_sats, "maker_sats")?,
                int(s.units, "units")?,
                int(s.carrier, "carrier")?,
                int(s.valid_until, "valid_until")?,
                coin,
                coin_sats,
                coin_prev_tx,
                s.round_txid,
                s.fill_txid,
                s.reason
            )
            .execute(&mut *tx)
            .await
            .context("store: put swap")?;
        }
        for script in &changes.removed_renewals {
            sqlx::query!("DELETE FROM renewals WHERE offer_script = $1", script)
                .execute(&mut *tx)
                .await
                .context("store: remove renewal")?;
        }
        for r in &changes.renewals {
            sqlx::query!(
                r#"INSERT INTO renewals
                     (offer_script, state, coin, expires_at, deadline, intent_id, fee, attempts,
                      retry_at, error, renewed, updated_at)
                   VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)
                   ON CONFLICT (offer_script) DO UPDATE SET
                     state = EXCLUDED.state, coin = EXCLUDED.coin,
                     expires_at = EXCLUDED.expires_at, deadline = EXCLUDED.deadline,
                     intent_id = EXCLUDED.intent_id, fee = EXCLUDED.fee,
                     attempts = EXCLUDED.attempts, retry_at = EXCLUDED.retry_at,
                     error = EXCLUDED.error, renewed = EXCLUDED.renewed,
                     updated_at = EXCLUDED.updated_at"#,
                r.offer_script,
                r.state,
                r.coin,
                int(r.expires_at, "expires_at")?,
                int(r.deadline, "deadline")?,
                r.intent_id,
                opt_int(r.fee, "fee")?,
                i32::try_from(r.attempts)
                    .map_err(|_| Error::msg("store: attempts out of range"))?,
                int(r.retry_at, "retry_at")?,
                r.error,
                r.renewed,
                updated
            )
            .execute(&mut *tx)
            .await
            .context("store: put renewal")?;
        }
        tx.commit().await.context("store: commit")?;
        Ok(())
    }
}

impl Store {
    /// Appends `events` in one transaction, in order; returns their cursors.
    pub async fn append_events(&self, events: &[EventRow]) -> Result<Vec<u64>> {
        let mut tx = self.pool.begin().await.context("store: begin")?;
        let mut seqs = Vec::with_capacity(events.len());
        for e in events {
            let seq = sqlx::query_scalar!(
                r#"INSERT INTO events
                     (kind, offer_id, trade_id, state, txid, old_coin, new_coin, time, body)
                   VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
                   RETURNING seq"#,
                e.kind,
                e.offer_id,
                e.trade_id,
                e.state,
                e.txid,
                e.old_coin,
                e.new_coin,
                int(e.time, "time")?,
                e.body
            )
            .fetch_one(&mut *tx)
            .await
            .context("store: append event")?;
            seqs.push(uint(seq, "seq")?);
        }
        tx.commit().await.context("store: commit events")?;
        Ok(seqs)
    }

    /// The events after cursor `since` that `filter` wants, oldest first, at most `limit`.
    pub async fn events_since(
        &self,
        since: u64,
        filter: &EventFilter,
        limit: u32,
    ) -> Result<Vec<EventRow>> {
        let rows = sqlx::query!(
            r#"SELECT seq, kind, offer_id, trade_id, state, txid, old_coin, new_coin, time, body
               FROM events
               WHERE seq > $1 AND (($2 AND kind = 'trade') OR offer_id = ANY($3))
               ORDER BY seq
               LIMIT $4"#,
            int(since, "since")?,
            filter.trades,
            &filter.offers,
            i64::from(limit)
        )
        .fetch_all(&self.pool)
        .await
        .context("store: events")?;
        rows.into_iter()
            .map(|r| {
                Ok(EventRow {
                    seq: uint(r.seq, "seq")?,
                    kind: r.kind,
                    offer_id: r.offer_id,
                    trade_id: r.trade_id,
                    state: r.state,
                    txid: r.txid,
                    old_coin: r.old_coin,
                    new_coin: r.new_coin,
                    time: uint(r.time, "time")?,
                    body: r.body,
                })
            })
            .collect()
    }

    /// The latest event of every trade that has not settled or failed.
    pub async fn open_trades(&self) -> Result<Vec<EventRow>> {
        let rows = sqlx::query!(
            r#"SELECT seq, kind, offer_id, trade_id, state, txid, old_coin, new_coin, time, body
               FROM events e
               WHERE state IN ('matched', 'submitted')
                 AND NOT EXISTS (
                   SELECT 1 FROM events f WHERE f.trade_id = e.trade_id AND f.seq > e.seq
                 )
               ORDER BY seq"#
        )
        .fetch_all(&self.pool)
        .await
        .context("store: open trades")?;
        rows.into_iter()
            .map(|r| {
                Ok(EventRow {
                    seq: uint(r.seq, "seq")?,
                    kind: r.kind,
                    offer_id: r.offer_id,
                    trade_id: r.trade_id,
                    state: r.state,
                    txid: r.txid,
                    old_coin: r.old_coin,
                    new_coin: r.new_coin,
                    time: uint(r.time, "time")?,
                    body: r.body,
                })
            })
            .collect()
    }
}

/// Against a real Postgres, only when `STRIKER_TEST_DATABASE_URL` names a server (e.g.
/// `postgres://postgres:pw@127.0.0.1:5432`); without it these pass vacuously, as in CI. Each test
/// runs in a database of its own, created and dropped here.
#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::migrate::MigrateDatabase;

    async fn fresh(test: &str) -> Option<(Store, String)> {
        let server = std::env::var("STRIKER_TEST_DATABASE_URL").ok()?;
        let name = format!(
            "striker_test_{test}_{}_{}",
            std::process::id(),
            ark::now_ms() % 1_000_000_000
        );
        let url = format!("{}/{name}", server.trim_end_matches('/'));
        sqlx::Postgres::create_database(&url)
            .await
            .expect("create database");
        Some((Store::connect(&url).await.expect("connect"), url))
    }

    async fn drop_db(store: Store, url: &str) {
        store.pool.close().await;
        sqlx::Postgres::drop_database(url)
            .await
            .expect("drop database");
    }

    fn offer(script: u8) -> OfferRow {
        OfferRow {
            script: vec![0x51, 0x20, script],
            maker: "maker".into(),
            epoch: 3,
            asset: "asset".into(),
            renew_striker: "02ab".into(),
            renew_window: 43_200,
            max_fee: 1_000,
            rate_num: 1,
            rate_den: 100_000,
            floor: 0,
            min_fill: 1,
            expiry: u64::try_from(i64::MAX).expect("max"),
            message: vec![1, 2, 3],
            signature: vec![4; 64],
            coin: "txid:0".into(),
            sats: 100_000,
            units: 5,
            prev_tx: vec![9, 9],
            expires_at: Some(1_800_000_000),
            renewing: false,
        }
    }

    fn swap(id: &str, state: &str, updated_at: u64) -> SwapRow {
        SwapRow {
            rfq_id: id.into(),
            client: "client".into(),
            state: state.into(),
            updated_at,
            quote: "{}".into(),
            receiver: vec![1; 32],
            user_key: "user".into(),
            taker: "taker".into(),
            asset: "asset".into(),
            nonce: vec![2; 32],
            address: "tark1".into(),
            script: vec![3],
            from_amount: 10_830,
            offer_script: vec![0x51, 0x20, 1],
            maker_sats: 10_000,
            units: 1_000,
            carrier: 330,
            valid_until: 1_700_000_030,
            coin: None,
            round_txid: None,
            fill_txid: None,
            reason: None,
        }
    }

    #[tokio::test]
    async fn applies_and_loads_every_kind_of_row() {
        let Some((store, url)) = fresh("apply").await else {
            return;
        };
        store.claim("02aa").await.expect("claim");
        store.claim("02aa").await.expect("the same key again");
        assert!(
            store.claim("02bb").await.is_err(),
            "another Striker's database"
        );

        let mut funded = swap("b", "funded", 100);
        funded.coin = Some(DepositRow {
            coin: "dep:1".into(),
            sats: 10_830,
            prev_tx: Some(vec![7]),
        });
        funded.round_txid = Some("round".into());
        let renewal = RenewalRow {
            offer_script: vec![0x51, 0x20, 1],
            state: "registered".into(),
            coin: "txid:0".into(),
            expires_at: 10,
            deadline: 9,
            intent_id: Some("intent".into()),
            fee: Some(0),
            attempts: 1,
            retry_at: 0,
            error: None,
            renewed: None,
        };
        let changes = Changes {
            offers: vec![offer(1), offer(2)],
            swaps: vec![
                swap("a", "quoted", 100),
                funded.clone(),
                swap("old", "settled", 50),
                swap("new", "failed", 150),
            ],
            renewals: vec![renewal.clone()],
            vtxo_lifetime: Some(86_400),
            ..Changes::default()
        };
        store.apply(&changes).await.expect("apply");

        let l = store.load(100).await.expect("load");
        assert_eq!(l.offers, vec![offer(1), offer(2)]);
        assert_eq!(l.renewals, vec![renewal.clone()]);
        assert_eq!(l.vtxo_lifetime, Some(86_400));
        let ids: Vec<&str> = l.swaps.iter().map(|s| s.rfq_id.as_str()).collect();
        assert_eq!(
            ids,
            vec!["a", "b", "new"],
            "open ones, and those ended since 100"
        );
        assert_eq!(l.swaps[1], funded);

        // Updates replace, removals delete; one transaction.
        let mut moved = offer(1);
        moved.coin = "next:1".into();
        moved.renewing = true;
        let mut settled = funded;
        settled.state = "settled".into();
        settled.updated_at = 200;
        settled.fill_txid = Some("round".into());
        let mut renewed = renewal;
        renewed.state = "renewed".into();
        renewed.renewed = Some("next:1".into());
        store
            .apply(&Changes {
                offers: vec![moved.clone()],
                removed_offers: vec![offer(2).script],
                swaps: vec![settled.clone()],
                renewals: vec![renewed.clone()],
                ..Changes::default()
            })
            .await
            .expect("apply");
        let l = store.load(200).await.expect("load");
        assert_eq!(l.offers, vec![moved]);
        assert_eq!(l.renewals, vec![renewed]);
        assert_eq!(l.swaps.len(), 2, "quoted a, and b settled at 200");
        assert_eq!(l.swaps[1], settled);

        drop_db(store, &url).await;
    }

    fn event(kind: &str, offer: &str, trade: Option<(&str, &str)>) -> EventRow {
        EventRow {
            seq: 0,
            kind: kind.into(),
            offer_id: offer.into(),
            trade_id: trade.map(|(t, _)| t.into()),
            state: trade.map(|(_, s)| s.into()),
            txid: Some("tx".into()),
            old_coin: Some("old:0".into()),
            new_coin: Some("tx:0".into()),
            time: 5,
            body: format!("{kind}-{offer}-{trade:?}"),
        }
    }

    #[tokio::test]
    async fn appends_replays_and_finds_open_trades() {
        let Some((store, url)) = fresh("events").await else {
            return;
        };
        let rows = vec![
            event("trade", "a", Some(("t1", "matched"))),
            event("trade", "a", Some(("t1", "submitted"))),
            event("renewal", "b", None),
            event("trade", "b", Some(("t2", "matched"))),
            event("trade", "a", Some(("t1", "settled"))),
        ];
        let seqs = store.append_events(&rows).await.expect("append");
        assert!(seqs.windows(2).all(|w| w[0] < w[1]), "{seqs:?}");

        let all = EventFilter {
            trades: true,
            offers: vec!["b".into()],
        };
        let got = store.events_since(0, &all, 100).await.expect("replay");
        assert_eq!(got.len(), 5);
        assert_eq!(got[2].seq, seqs[2]);
        assert_eq!(got[2].body, rows[2].body);
        let after = store
            .events_since(seqs[2], &all, 100)
            .await
            .expect("replay");
        assert_eq!(
            after.iter().map(|e| e.seq).collect::<Vec<_>>(),
            seqs[3..].to_vec()
        );
        let offer_a = EventFilter {
            trades: false,
            offers: vec!["a".into()],
        };
        assert_eq!(
            store.events_since(0, &offer_a, 100).await.expect("a").len(),
            3
        );
        assert_eq!(
            store.events_since(0, &all, 2).await.expect("limit").len(),
            2
        );

        let open = store.open_trades().await.expect("open");
        assert_eq!(open.len(), 1, "t1 settled; t2 is open");
        assert_eq!(open[0].trade_id.as_deref(), Some("t2"));
        assert_eq!(open[0].old_coin.as_deref(), Some("old:0"));
        drop_db(store, &url).await;
    }

    #[tokio::test]
    async fn a_failed_change_writes_nothing() {
        let Some((store, url)) = fresh("atomic").await else {
            return;
        };
        store.claim("02aa").await.expect("claim");
        let bad = swap("bad", "nonsense", 1);
        let err = store
            .apply(&Changes {
                offers: vec![offer(1)],
                swaps: vec![bad],
                ..Changes::default()
            })
            .await;
        assert!(err.is_err(), "the state check refuses it");
        assert!(store.load(0).await.expect("load").offers.is_empty());
        drop_db(store, &url).await;
    }
}
