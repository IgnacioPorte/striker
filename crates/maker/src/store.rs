//! The maker's SQLite store (sqlx; schema in `migrations/`): whose store it is, the offers it
//! rests and every quote it signed, so a restarted maker resumes its offers and keeps each new
//! quote's expiry above the last one.
//!
//! Queries are checked at compile time against `.sqlx/` (offline data, committed); regenerate it
//! after changing a query or migration (crates/maker/README.md).

mod accounting;

use crate::SIDE;
use bitcoin::secp256k1::schnorr;
use bitcoin::XOnlyPublicKey;
use sqlx::sqlite::SqliteConnectOptions;
use sqlx::sqlite::SqliteJournalMode;
use sqlx::sqlite::SqlitePoolOptions;
use sqlx::sqlite::SqliteSynchronous;
use sqlx::SqlitePool;
use std::path::Path;
use striker_common::error::Context;
use striker_common::Error;
use striker_common::Result;
use striker_contracts::offer::Quote;

#[derive(Clone)]
pub struct Store {
    pool: SqlitePool,
}

/// An offer as stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OfferRow {
    pub asset: String,
    pub epoch: u64,
    /// Striker's cosigner key (compressed hex) the offer pins for renewal.
    pub striker: String,
    pub renew_window: i64,
    /// The renewal's fee cap (sats) the address commits to.
    pub max_fee: u64,
    pub address: String,
    pub sats: u64,
    pub units: u64,
    pub state: OfferState,
    pub coin: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OfferState {
    /// About to move liquidity into the covenant; the funding may or may not have landed.
    Funding,
    Resting,
}

impl OfferState {
    fn as_str(self) -> &'static str {
        match self {
            Self::Funding => "funding",
            Self::Resting => "resting",
        }
    }

    fn parse(s: &str) -> Result<Self> {
        match s {
            "funding" => Ok(Self::Funding),
            "resting" => Ok(Self::Resting),
            other => Err(Error(format!("store: unknown offer state {other}"))),
        }
    }
}

/// A signed quote as stored.
#[derive(Debug, Clone)]
pub struct QuoteRow {
    pub quote: Quote,
    pub message: Vec<u8>,
    pub signature: schnorr::Signature,
}

fn int(v: u64, what: &str) -> Result<i64> {
    i64::try_from(v).map_err(|_| Error(format!("store: {what} out of range")))
}

fn uint(v: i64, what: &str) -> Result<u64> {
    u64::try_from(v).map_err(|_| Error(format!("store: {what} negative")))
}

fn now() -> i64 {
    i64::try_from(crate::service::now_secs()).unwrap_or(i64::MAX)
}

impl Store {
    /// Opens (or creates) the store at `path` and brings its schema up to date.
    pub async fn open(path: &Path) -> Result<Self> {
        let options = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .synchronous(SqliteSynchronous::Full)
            .foreign_keys(true);
        // One connection: the maker is the only writer, and every step is short.
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .context(format!("open {}", path.display()))?;
        sqlx::migrate!("./migrations")
            .run(&pool)
            .await
            .context("store migrations")?;
        Ok(Self { pool })
    }

    /// Binds the store to `maker` on first use; refuses a store that belongs to another key.
    pub async fn claim(&self, maker: &XOnlyPublicKey) -> Result<()> {
        let pubkey = maker.to_string();
        let created = now();
        sqlx::query!(
            "INSERT INTO maker (id, pubkey, created_at) VALUES (1, ?, ?) ON CONFLICT (id) DO NOTHING",
            pubkey,
            created
        )
        .execute(&self.pool)
        .await
        .context("store: maker")?;
        let owner = sqlx::query_scalar!("SELECT pubkey FROM maker WHERE id = 1")
            .fetch_one(&self.pool)
            .await
            .context("store: maker")?;
        if owner != pubkey {
            return Err(Error(format!(
                "this store belongs to maker {owner}, not {pubkey}"
            )));
        }
        Ok(())
    }

    pub async fn offer(&self, asset: &str) -> Result<Option<OfferRow>> {
        let row = sqlx::query!(
            r#"SELECT asset, epoch, striker, renew_window, max_fee, address, sats, units, state, coin
               FROM offers WHERE asset = ?"#,
            asset
        )
        .fetch_optional(&self.pool)
        .await
        .context("store: offer")?;
        row.map(|r| {
            Ok(OfferRow {
                asset: r.asset,
                epoch: uint(r.epoch, "epoch")?,
                striker: r.striker,
                renew_window: r.renew_window,
                max_fee: uint(r.max_fee, "max_fee")?,
                address: r.address,
                sats: uint(r.sats, "sats")?,
                units: uint(r.units, "units")?,
                state: OfferState::parse(&r.state)?,
                coin: r.coin,
            })
        })
        .transpose()
    }

    /// Inserts or replaces the offer for its asset.
    pub async fn put_offer(&self, o: &OfferRow) -> Result<()> {
        let (epoch, max_fee, sats, units) = (
            int(o.epoch, "epoch")?,
            int(o.max_fee, "max_fee")?,
            int(o.sats, "sats")?,
            int(o.units, "units")?,
        );
        let state = o.state.as_str();
        let updated = now();
        sqlx::query!(
            r#"INSERT INTO offers
                 (asset, epoch, striker, renew_window, max_fee, address, sats, units, state, coin,
                  updated_at)
               VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
               ON CONFLICT (asset) DO UPDATE SET
                 epoch = excluded.epoch, striker = excluded.striker,
                 renew_window = excluded.renew_window, max_fee = excluded.max_fee,
                 address = excluded.address,
                 sats = excluded.sats, units = excluded.units, state = excluded.state,
                 coin = excluded.coin, updated_at = excluded.updated_at"#,
            o.asset,
            epoch,
            o.striker,
            o.renew_window,
            max_fee,
            o.address,
            sats,
            units,
            state,
            o.coin,
            updated
        )
        .execute(&self.pool)
        .await
        .context("store: put offer")?;
        Ok(())
    }

    /// Records a quote the maker signed, before it is submitted.
    pub async fn add_quote(&self, asset: &str, epoch: u64, q: &QuoteRow) -> Result<()> {
        let epoch = int(epoch, "epoch")?;
        let (rate_num, rate_den, floor, min_fill, expiry) = (
            int(q.quote.rate_num, "rate_num")?,
            int(q.quote.rate_den, "rate_den")?,
            int(q.quote.floor, "floor")?,
            int(q.quote.min_fill, "min_fill")?,
            int(q.quote.expiry, "expiry")?,
        );
        let message = hex::encode(&q.message);
        let signature = hex::encode(q.signature.serialize());
        let created = now();
        sqlx::query!(
            r#"INSERT INTO quotes
                 (asset, epoch, rate_num, rate_den, floor, min_fill, expiry, message, signature,
                  created_at)
               VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)"#,
            asset,
            epoch,
            rate_num,
            rate_den,
            floor,
            min_fill,
            expiry,
            message,
            signature,
            created
        )
        .execute(&self.pool)
        .await
        .context("store: add quote")?;
        Ok(())
    }

    /// Marks the quote with this signature as accepted by Striker.
    pub async fn accepted(&self, q: &QuoteRow) -> Result<()> {
        let signature = hex::encode(q.signature.serialize());
        sqlx::query!(
            "UPDATE quotes SET accepted = 1 WHERE signature = ?",
            signature
        )
        .execute(&self.pool)
        .await
        .context("store: accept quote")?;
        Ok(())
    }

    /// The newest quote signed for this offer, if any.
    pub async fn latest_quote(&self, asset: &str, epoch: u64) -> Result<Option<QuoteRow>> {
        self.quote(asset, epoch, None).await
    }

    /// A signature can be used even if the rest reply was lost. Never substitute today's price.
    pub(crate) async fn quote(
        &self,
        asset: &str,
        epoch: u64,
        signature: Option<&[u8]>,
    ) -> Result<Option<QuoteRow>> {
        let epoch = int(epoch, "epoch")?;
        let signature = signature.map(hex::encode);
        let row = sqlx::query!(
            r#"SELECT rate_num, rate_den, floor, min_fill, expiry, message, signature
               FROM quotes WHERE asset = ? AND epoch = ? AND (? IS NULL OR signature = ?)
               ORDER BY id DESC LIMIT 1"#,
            asset,
            epoch,
            signature,
            signature
        )
        .fetch_optional(&self.pool)
        .await
        .context("store: latest quote")?;
        row.map(|r| {
            let signature = hex::decode(&r.signature)
                .ok()
                .and_then(|b| schnorr::Signature::from_slice(&b).ok())
                .context("store: quote signature")?;
            Ok(QuoteRow {
                quote: Quote {
                    side: SIDE,
                    rate_num: uint(r.rate_num, "rate_num")?,
                    rate_den: uint(r.rate_den, "rate_den")?,
                    floor: uint(r.floor, "floor")?,
                    min_fill: uint(r.min_fill, "min_fill")?,
                    expiry: uint(r.expiry, "expiry")?,
                },
                message: hex::decode(&r.message).context("store: quote message")?,
                signature,
            })
        })
        .transpose()
    }

    /// The latest expiry of any quote signed for this asset, across epochs (0 if none).
    pub async fn last_expiry(&self, asset: &str) -> Result<u64> {
        let max: Option<i64> =
            sqlx::query_scalar!("SELECT MAX(expiry) FROM quotes WHERE asset = ?", asset)
                .fetch_one(&self.pool)
                .await
                .context("store: last expiry")?;
        uint(max.unwrap_or(0), "expiry")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bitcoin::key::Keypair;
    use bitcoin::secp256k1::Secp256k1;
    use bitcoin::secp256k1::SecretKey;

    fn key(b: u8) -> Keypair {
        Keypair::from_secret_key(
            &Secp256k1::new(),
            &SecretKey::from_slice(&[b; 32]).expect("key"),
        )
    }

    fn temp_db(name: &str) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!(
            "striker-maker-test-{}-{name}.sqlite",
            std::process::id()
        ));
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", p.display()));
        }
        p
    }

    #[tokio::test]
    async fn renewal_fee_is_not_exposure_and_late_reports_cannot_rewrite_it() {
        use crate::verified::Movement;
        use crate::verified::Spend;
        use bitcoin::OutPoint;
        use striker_common::wire::CoinRef;
        use striker_common::wire::Event;
        use striker_common::wire::RenewalEvent;

        let path = temp_db("renewal");
        let old = OutPoint::new("11".repeat(32).parse().expect("txid"), 1);
        let new = OutPoint::new("22".repeat(32).parse().expect("txid"), 2);
        let offer = OfferRow {
            asset: "aa".into(),
            epoch: 0,
            striker: "02bb".into(),
            renew_window: 43_200,
            max_fee: 1000,
            address: "tark1x".into(),
            sats: 100_000,
            units: 5,
            state: OfferState::Resting,
            coin: Some(old.to_string()),
        };
        let commitment = "33".repeat(32).parse().expect("txid");
        let movement = Movement {
            old,
            new,
            remaining_sats: 99_980,
            remaining_units: 5,
            spend: Spend::Renewal {
                commitment,
                fee: 20,
            },
        };
        let coin = |p: OutPoint| CoinRef {
            txid: p.txid.to_string(),
            vout: p.vout,
        };
        let report = |cursor, fee: &str| {
            Event::Renewal(RenewalEvent {
                offer_id: "offer".into(),
                cursor,
                time: 1,
                old_coin: coin(old),
                new_coin: coin(new),
                fee: fee.into(),
                txid: commitment.to_string(),
            })
        };
        {
            let store = Store::open(&path).await.expect("open");
            store.put_offer(&offer).await.expect("put");
            store
                .record("offer", &offer, &movement, true)
                .await
                .expect("unreported renewal");
            assert_eq!(store.cursor("offer").await.expect("cursor"), 0);
            store
                .remember(&report(8, "20"))
                .await
                .expect("matching replay");
            store.can_quote().await.expect("no exposure");
            assert!(store.remember(&report(10, "22")).await.is_err());
            store
                .remember(&report(12, "20"))
                .await
                .expect("another matching report");
        }
        let store = Store::open(&path).await.expect("reopen");
        assert_eq!(store.cursor("offer").await.expect("cursor"), 12);
        assert_eq!(store.cursor("another").await.expect("cursor"), 0);
        assert!(store
            .can_quote()
            .await
            .expect_err("sticky dispute")
            .to_string()
            .contains("DISPUTED"));
        let current = store.offer("aa").await.expect("read").expect("offer");
        assert_eq!(current.sats, 99_980);
        assert_eq!(current.units, 5);
        assert_eq!(current.coin, Some(new.to_string()));
    }

    #[tokio::test]
    async fn keeps_offers_and_quotes_across_reopen() {
        let path = temp_db("reopen");
        let maker = key(1);
        let offer = OfferRow {
            asset: "aa".into(),
            epoch: 2,
            striker: "02bb".into(),
            renew_window: 43_200,
            max_fee: 1000,
            address: "tark1x".into(),
            sats: 100_000,
            units: 5,
            state: OfferState::Funding,
            coin: None,
        };
        let quote = |expiry| {
            let q = Quote {
                side: SIDE,
                rate_num: 1,
                rate_den: 100_000,
                floor: 0,
                min_fill: 1,
                expiry,
            };
            QuoteRow {
                quote: q,
                message: vec![expiry as u8; 40],
                signature: Secp256k1::new().sign_schnorr_no_aux_rand(
                    &bitcoin::secp256k1::Message::from_digest([expiry as u8; 32]),
                    &maker,
                ),
            }
        };
        {
            let s = Store::open(&path).await.expect("opens");
            s.claim(&maker.x_only_public_key().0).await.expect("claims");
            s.put_offer(&offer).await.expect("puts");
            s.put_offer(&OfferRow {
                state: OfferState::Resting,
                coin: Some("t:0".into()),
                ..offer.clone()
            })
            .await
            .expect("updates");
            s.add_quote("aa", 2, &quote(10)).await.expect("quote");
            s.add_quote("aa", 2, &quote(20)).await.expect("quote");
            s.accepted(&quote(20)).await.expect("accepted");
        }
        let s = Store::open(&path).await.expect("reopens");
        s.claim(&maker.x_only_public_key().0)
            .await
            .expect("same maker");
        assert!(
            s.claim(&key(2).x_only_public_key().0).await.is_err(),
            "another maker's store"
        );
        let o = s.offer("aa").await.expect("reads").expect("offer");
        assert_eq!(o.state, OfferState::Resting);
        assert_eq!(o.coin.as_deref(), Some("t:0"));
        let q = s
            .latest_quote("aa", 2)
            .await
            .expect("reads")
            .expect("quote");
        assert_eq!(q.quote.expiry, 20);
        assert_eq!(q.signature, quote(20).signature);
        assert!(s.latest_quote("aa", 3).await.expect("reads").is_none());
        assert_eq!(s.last_expiry("aa").await.expect("reads"), 20);
        assert_eq!(s.last_expiry("bb").await.expect("reads"), 0);
    }
}
