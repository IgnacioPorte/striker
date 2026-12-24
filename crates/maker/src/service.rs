//! The standalone maker: rests each configured offer with Striker and keeps it alive.
//!
//! For each offer (one per asset) it resumes the offer from its store ([`crate::store`]) or funds
//! the offer covenant, signs a quote (or reuses the stored one) and submits it (`POST /v1/offers`).
//! Then, every `pollSecs`, it re-signs a quote that is past half its lifetime or whose price
//! changed in the config file, and re-submits an offer Striker's book no longer shows (e.g. after
//! Striker restarted). Progress goes to stdout as JSON lines ([`emit`]).

use crate::api;
use crate::api::Response;
use crate::config::Config;
use crate::config::OfferConfig;
use crate::config::Price;
use crate::reports;
use crate::store::OfferRow;
use crate::store::OfferState;
use crate::store::QuoteRow;
use crate::store::Store;
use crate::verified;
use crate::wallet::Liquidity;
use crate::wallet::Maker;
use crate::SIDE;
use ark_core::asset::AssetId;
use ark_core::server::Info;
use ark_core::ArkAddress;
use bitcoin::secp256k1::schnorr;
use bitcoin::secp256k1::PublicKey;
use bitcoin::OutPoint;
use serde_json::json;
use serde_json::Value;
use std::io::Write;
use std::path::PathBuf;
use std::str::FromStr;
use std::time::Duration;
use std::time::SystemTime;
use striker_common::ark;
use striker_common::error::Context;
use striker_common::indexer::Indexer;
use striker_common::indexer::Query;
use striker_common::wire;
use striker_common::Error;
use striker_common::Result;
use striker_contracts::offer::Offer;
use striker_contracts::offer::Quote;
use tokio::task::JoinSet;

/// Initial wallet funding wait. Once tracking a position, funding is checked each poll.
const FUNDING_LOG_EVERY: Duration = Duration::from_secs(60);

/// One JSON event per stdout line: `wallet`, `resting`, `quote`, `log`, `error`.
pub fn emit(event: &str, body: Value) {
    let mut line = json!({ "event": event });
    if let (Some(l), Value::Object(b)) = (line.as_object_mut(), body) {
        l.extend(b);
    }
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{line}");
    let _ = out.flush();
}

pub(crate) fn log(line: impl Into<String>) {
    emit("log", json!({ "line": line.into() }));
}

pub fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// An offer the maker keeps resting, with its current signed quote.
struct Live {
    asset: AssetId,
    offer: Offer,
    quote: Quote,
    message: Vec<u8>,
    signature: schnorr::Signature,
}

impl Live {
    fn price(&self) -> Price {
        Price {
            rate_num: self.quote.rate_num,
            rate_den: self.quote.rate_den,
            min_fill: self.quote.min_fill,
        }
    }

    fn row(&self) -> QuoteRow {
        QuoteRow {
            quote: self.quote,
            message: self.message.clone(),
            signature: self.signature,
        }
    }

    fn submission(&self) -> wire::OfferSubmission {
        let t = &self.offer.quote_terms;
        wire::OfferSubmission {
            maker: t.maker.to_string(),
            epoch: t.epoch.to_string(),
            asset: t.asset.clone(),
            renew: wire::BookRenew {
                striker: self.offer.renew_terms.striker.to_string(),
                window: self.offer.renew_terms.renew_window.to_string(),
                max_fee: self.offer.renew_terms.max_fee.to_string(),
            },
            quote: wire::BookQuote {
                side: SIDE.function().into(),
                rate: wire::Rate {
                    num: self.quote.rate_num.to_string(),
                    den: self.quote.rate_den.to_string(),
                },
                floor: self.quote.floor.to_string(),
                min_fill: self.quote.min_fill.to_string(),
                expiry: self.quote.expiry.to_string(),
                message: hex::encode(&self.message),
                signature: hex::encode(self.signature.serialize()),
            },
        }
    }
}

/// Tracking outlives a quote. Even expired, depleted and unlisted offers need recovery.
struct Tracked {
    asset: AssetId,
    offer: Offer,
    resumed: bool,
    announced: bool,
    waiting: Option<OutPoint>,
}

pub struct Service {
    config_path: PathBuf,
    config: Config,
    maker: Maker,
    client: ark_grpc::Client,
    info: Info,
    indexer: Indexer,
    striker: api::Striker,
    /// Striker's tree-signer key, which every offer pins for renewal.
    cosigner: PublicKey,
    /// Striker's renew window (seconds), which every offer pins too.
    renew_window: i64,
    store: Store,
    tracked: Vec<Tracked>,
    feeds: JoinSet<()>,
}

impl Service {
    pub async fn start(config_path: PathBuf) -> Result<Self> {
        let config = Config::load(&config_path)?;
        let (client, info) = ark::connect(&config.ark_url).await?;
        let striker = api::Striker::new(&config.striker_url)?;
        let sinfo = striker.info().await?;
        if sinfo.network != info.network.to_string() {
            return Err(Error(format!(
                "Striker runs on {}, arkd on {}",
                sinfo.network, info.network
            )));
        }
        if sinfo.operator.pubkey != info.signer_pk.x_only_public_key().0.to_string() {
            return Err(Error::msg(
                "Striker works with another operator than arkUrl",
            ));
        }
        let cosigner =
            PublicKey::from_str(&sinfo.striker.cosigner).context("Striker cosigner key")?;
        let renew_window =
            i64::from_str(&sinfo.striker.renew_window).context("Striker renew window")?;
        let maker = Maker::new(config.keypair, &info)?;
        let store = Store::open(&config.db).await?;
        store.claim(&maker.keypair.x_only_public_key().0).await?;
        Ok(Self {
            store,
            config_path,
            config,
            maker,
            indexer: Indexer::new(client.clone()),
            client,
            info,
            striker,
            cosigner,
            renew_window,
            tracked: vec![],
            feeds: JoinSet::new(),
        })
    }

    /// Rests every configured offer, then keeps them alive until the process is stopped.
    pub async fn run(mut self) -> Result<()> {
        emit(
            "wallet",
            json!({
                "address": self.maker.address().encode(),
                "pubkey": self.maker.keypair.x_only_public_key().0.to_string(),
            }),
        );
        // Restore every predecessor before signing anything, even if configuration order
        // changed or an asset is no longer being quoted.
        for asset in self.store.resting_assets().await? {
            let row = self
                .store
                .offer(&asset)
                .await?
                .context("missing resting offer")?;
            let asset = asset.parse().context("stored asset")?;
            let offer = self.covenant(asset, Some(&row), row.max_fee)?;
            self.track(asset, offer, true);
        }
        let mut unfunded = self.config.offers.clone();
        unfunded.retain(|o| !self.tracked.iter().any(|t| t.asset == o.asset));
        loop {
            for o in std::mem::take(&mut unfunded) {
                match self.prepare(&o).await {
                    Ok((offer, resumed)) => self.track(o.asset, offer, resumed),
                    Err(e) => {
                        log(format!("offer {}: {e}", o.asset));
                        unfunded.push(o);
                    }
                }
            }
            if let Err(e) = self.tick().await {
                log(format!("quoting stopped: {e}"));
            }
            tokio::time::sleep(Duration::from_secs(self.config.poll_secs)).await;
            match Config::load(&self.config_path) {
                Ok(c) => self.config = c,
                Err(e) => log(format!("config not reloaded: {e}")),
            }
        }
    }

    fn track(&mut self, asset: AssetId, offer: Offer, resumed: bool) {
        self.feeds.spawn(reports::watch(
            self.store.clone(),
            self.config.striker_url.clone(),
            hex::encode(offer.instance.script_pubkey().as_bytes()),
        ));
        self.tracked.push(Tracked {
            asset,
            offer,
            resumed,
            announced: false,
            waiting: None,
        });
    }

    fn covenant(&self, asset: AssetId, row: Option<&OfferRow>, max_fee: u64) -> Result<Offer> {
        let cosigner = self.cosigner.to_string();
        let (epoch, max_fee) = match row {
            Some(r) if r.striker != cosigner => {
                return Err(Error(format!(
                    "offer {asset} pins Striker key {}, but this Striker is {cosigner}",
                    r.striker
                )));
            }
            Some(r) if r.renew_window != self.renew_window => {
                return Err(Error(format!(
                    "offer {asset} pins renew window {}, but this Striker renews within {}",
                    r.renew_window, self.renew_window
                )));
            }
            Some(r) => (r.epoch, r.max_fee),
            None => (0, max_fee),
        };
        let offer = self.maker.offer(
            &self.info,
            asset,
            epoch,
            self.cosigner,
            self.renew_window,
            max_fee,
        )?;
        if let Some(r) = row.filter(|r| r.address != offer.instance.address().encode()) {
            return Err(Error(format!(
                "offer {asset}: the store's address {} is not this covenant's {} (stored under \
                 another contract version?)",
                r.address,
                offer.instance.address().encode()
            )));
        }
        Ok(offer)
    }

    /// Only a new or interrupted funding may discover its coin by address. Never reset a
    /// resting position to the book, a later unspent coin, or configured funding amounts.
    async fn prepare(&self, o: &OfferConfig) -> Result<(Offer, bool)> {
        let asset = o.asset.to_string();
        let row = self.store.offer(&asset).await?;
        let offer = self.covenant(o.asset, row.as_ref(), o.max_fee)?;
        let coin = self.find_coin(&offer).await?;
        let mut stored = OfferRow {
            asset,
            epoch: offer.quote_terms.epoch,
            striker: self.cosigner.to_string(),
            renew_window: offer.renew_terms.renew_window,
            max_fee: offer.renew_terms.max_fee,
            address: offer.instance.address().encode(),
            sats: o.sats,
            units: o.units,
            state: OfferState::Funding,
            coin: None,
        };
        let resumed = coin.is_some();
        let coin = match coin {
            Some(c) => c,
            None => {
                // Recorded before the funding goes out: a maker that stops halfway finds the coin
                // at the same address when it starts again.
                self.store.put_offer(&stored).await?;
                self.fund(o, &offer).await?
            }
        };
        stored.state = OfferState::Resting;
        stored.coin = Some(coin.to_string());
        self.store.put_offer(&stored).await?;

        Ok((offer, resumed))
    }

    async fn fund(&self, o: &OfferConfig, offer: &Offer) -> Result<OutPoint> {
        // Once tracking a position, never let an unfunded offer stall reconciliation.
        let timeout = if self.tracked.is_empty() {
            FUNDING_LOG_EVERY
        } else {
            Duration::ZERO
        };
        let coins = self
            .maker
            .wait_funded(&self.indexer, o.sats, o.asset, o.units, timeout)
            .await?;
        let coin = self
            .maker
            .fund(
                &self.client,
                &self.info,
                offer,
                Liquidity {
                    asset: o.asset,
                    sats: o.sats,
                    units: o.units,
                },
                &coins,
            )
            .await?;
        log(format!("offer {} funded at {coin}", o.asset));
        Ok(coin)
    }

    /// The offer's coin on the indexer, if it holds one.
    async fn find_coin(&self, offer: &Offer) -> Result<Option<OutPoint>> {
        let script = offer.instance.script_pubkey();
        Ok(self
            .indexer
            .vtxos(Query::Addresses(&[offer.instance.address()]))
            .await?
            .iter()
            .filter(|c| c.script == script && !c.is_spent && !c.is_swept)
            .max_by_key(|c| c.amount)
            .map(|c| c.outpoint))
    }

    /// Whether a quote expiring at `expiry` is due for renewal (past half its lifetime).
    fn due(&self, expiry: u64) -> bool {
        self.config.refresh_quotes && expiry <= now_secs() + self.config.quote_ttl_secs / 2
    }

    /// Signs and stores a fresh quote at `price`, expiring later than any quote signed before for
    /// this asset: Striker accepts only a later quote than the one it holds.
    async fn sign(&self, asset: AssetId, offer: Offer, price: Price) -> Result<Live> {
        let previous = self.store.last_expiry(&asset.to_string()).await?;
        let quote = Quote {
            side: SIDE,
            rate_num: price.rate_num,
            rate_den: price.rate_den,
            floor: 0,
            min_fill: price.min_fill,
            expiry: (now_secs() + self.config.quote_ttl_secs).max(previous + 1),
        };
        self.store.can_quote().await?;
        let (message, signature) = self.maker.sign(&offer, &quote)?;
        let live = Live {
            asset,
            offer,
            quote,
            message,
            signature,
        };
        self.store
            .add_quote(
                &asset.to_string(),
                live.offer.quote_terms.epoch,
                &live.row(),
            )
            .await?;
        Ok(live)
    }

    async fn submit(&self, live: &Live) -> Result<()> {
        self.store.can_quote().await?;
        match self.striker.submit(&live.submission()).await? {
            Response::Ok(b) => {
                self.store.accepted(&live.row()).await?;
                log(format!(
                    "offer {} resting with Striker at {}:{}, quote until {}",
                    live.asset, b.coin.txid, b.coin.vout, live.quote.expiry
                ));
                Ok(())
            }
            Response::Err(e) => Err(Error(format!(
                "POST /v1/offers: {} {}: {}",
                e.status, e.code, e.message
            ))),
        }
    }

    /// Always run every observer. One missing link stops new quotes, not recovery of other fills.
    async fn tick(&mut self) -> Result<()> {
        let mut complete = true;
        let wallet = self.maker.address();
        for t in &mut self.tracked {
            if let Err(e) = t
                .reconcile(&self.store, &self.client, &self.indexer, wallet)
                .await
            {
                log(format!("offer {} reconciliation: {e}", t.asset));
                complete = false;
            }
        }
        self.store.can_quote().await?;
        if !complete {
            return Err(Error::msg("incomplete offer history"));
        }
        for i in 0..self.tracked.len() {
            let t = &self.tracked[i];
            let asset = t.asset;
            let Some(o) = self.config.offers.iter().find(|o| o.asset == asset) else {
                continue;
            };
            let row = self
                .store
                .offer(&asset.to_string())
                .await?
                .context("missing offer")?;
            if row.units < o.price.min_fill {
                continue;
            }
            let latest = self
                .store
                .latest_quote(&row.asset, row.epoch)
                .await?
                .map(|q| Live {
                    asset,
                    offer: t.offer.clone(),
                    quote: q.quote,
                    message: q.message,
                    signature: q.signature,
                });
            let (live, signed) = match latest {
                Some(live) if live.price() == o.price && !self.due(live.quote.expiry) => {
                    if live.quote.expiry <= now_secs()
                        || (t.announced && self.listed(&live).await?)
                    {
                        continue;
                    }
                    (live, false)
                }
                _ => (self.sign(asset, t.offer.clone(), o.price).await?, true),
            };
            self.submit(&live).await?;
            if !t.announced {
                emit(
                    "resting",
                    json!({
                        "asset": row.asset,
                        "pubkey": live.offer.quote_terms.maker.to_string(),
                        "epoch": row.epoch.to_string(),
                        "striker": row.striker,
                        "renewWindow": row.renew_window.to_string(),
                        "maxFee": row.max_fee.to_string(),
                        "offerAddress": row.address,
                        "expiry": live.quote.expiry.to_string(),
                        "resumed": t.resumed,
                    }),
                );
                self.tracked[i].announced = true;
            } else if signed {
                emit(
                    "quote",
                    json!({
                        "asset": row.asset,
                        "rate": { "num": o.price.rate_num.to_string(), "den": o.price.rate_den.to_string() },
                        "expiry": live.quote.expiry.to_string(),
                    }),
                );
            }
        }
        Ok(())
    }

    /// The book only tells us whether to resubmit. It never moves a balance.
    async fn listed(&self, live: &Live) -> Result<bool> {
        let book = self.striker.book(&live.asset.to_string()).await?;
        let t = &live.offer.quote_terms;
        let (maker, epoch) = (t.maker.to_string(), t.epoch.to_string());
        let sig = hex::encode(live.signature.serialize());
        Ok(book.offers.iter().any(|o| {
            o.maker == maker && o.epoch == epoch && o.quotes.iter().any(|q| q.signature == sig)
        }))
    }
}

impl Tracked {
    async fn reconcile(
        &mut self,
        store: &Store,
        client: &ark_grpc::Client,
        indexer: &Indexer,
        wallet: ArkAddress,
    ) -> Result<()> {
        let asset = self.asset.to_string();
        let offer = hex::encode(self.offer.instance.script_pubkey().as_bytes());
        if store.needs_anchor(&asset).await? {
            let funding = verified::funding_coin(client, &self.offer, self.asset, wallet).await?;
            store.anchor(&asset, funding).await?;
        }
        loop {
            let row = store
                .offer(&asset)
                .await?
                .context("missing tracked offer")?;
            let Some(change) =
                verified::observe(store, client, indexer, &self.offer, self.asset, &row).await?
            else {
                self.waiting = None;
                return Ok(());
            };
            // Give replay a poll to arrive before recovering a completely unreported hop.
            let previous = self.waiting.replace(change.old);
            store
                .record(&offer, &row, &change, previous == Some(change.old))
                .await?;
        }
    }
}
