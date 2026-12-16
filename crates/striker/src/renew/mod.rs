//! Striker renews every resting offer coin before it expires (DESIGN.md §8), as Ark Labs'
//! Executor does for delegated covenants: [`planner`] decides when, [`driver`] takes one coin
//! through one arkd batch, [`tree`] checks the batch before Striker co-signs it.
//!
//! Book interplay. While an offer's renewal intent is registered its coin cannot be filled (arkd
//! holds it for the batch), so the offer leaves matching, RFQ pricing and the published book
//! (`RestingOffer::renewing`) until the batch ends. A renewal never starts on an offer that is in
//! a round being built, signed or settled, or that an RFQ quote or deposit is reserved on; a round
//! never takes an offer under renewal (its funded deposits wait for it). After a renewal the offer
//! rests on the new coin with the same quote; after a failure on its old coin, if unspent.
//!
//! One [`Renewal`] record per offer (keyed by the offer's script), persisted with the rest of the
//! state ([`crate::persist`]). The intent is recorded before it is registered; a renewal in flight
//! when Striker stopped is resolved from the indexer after a restart.

pub mod driver;
pub mod planner;
pub mod tree;

use crate::ark;
use crate::indexer::Query;
use crate::round::lock;
use crate::round::State;
use crate::round::Striker;
use crate::Result;
use bitcoin::OutPoint;
use bitcoin::ScriptBuf;
use std::sync::Arc;
use std::time::Duration;

/// When and how Striker renews offers.
#[derive(Debug, Clone)]
pub struct RenewConfig {
    /// Whether Striker renews at all (the harness turns it off where a test does not want it).
    pub enabled: bool,
    /// The `renewWindow` every offer Striker accepts carries, in seconds: renewal opens this long
    /// before a coin expires.
    pub window_secs: i64,
    /// A coin's deadline is this long before its expiry (the Executor's default: 15 minutes).
    pub reserve: Duration,
    /// A renewal must move a coin's expiry out by at least this much.
    pub min_gain: Duration,
    /// Renewal intents in flight at once.
    pub max_concurrent: usize,
    /// How often the planner runs.
    pub poll: Duration,
    /// Wait after a failed attempt before the next.
    pub retry_after: Duration,
    /// How long a batch may take to pick the intent up, and to finish after the forfeits.
    pub batch_timeout: Duration,
}

impl Default for RenewConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            window_secs: striker_common::RENEW_WINDOW,
            reserve: Duration::from_secs(15 * 60),
            min_gain: Duration::from_secs(3_600),
            max_concurrent: 16,
            poll: Duration::from_secs(5),
            retry_after: Duration::from_secs(30),
            batch_timeout: Duration::from_secs(120),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RenewalState {
    /// Off the book; the intent is being built and registered.
    Registering,
    /// arkd holds the intent; waiting for a batch.
    Registered,
    /// The forfeits are out; the batch may commit.
    Forfeiting,
    /// The forfeits went out but the outcome was not seen: resolved from the indexer.
    Unknown,
    Renewed,
    Failed,
    /// arkd's fee is above the offer's `maxFee`.
    Refused,
}

impl RenewalState {
    pub fn as_str(self) -> &'static str {
        match self {
            RenewalState::Registering => "registering",
            RenewalState::Registered => "registered",
            RenewalState::Forfeiting => "forfeiting",
            RenewalState::Unknown => "unknown",
            RenewalState::Renewed => "renewed",
            RenewalState::Failed => "failed",
            RenewalState::Refused => "refused",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        [
            RenewalState::Registering,
            RenewalState::Registered,
            RenewalState::Forfeiting,
            RenewalState::Unknown,
            RenewalState::Renewed,
            RenewalState::Failed,
            RenewalState::Refused,
        ]
        .into_iter()
        .find(|x| x.as_str() == s)
    }

    /// Whether the offer is out of the book for it.
    pub fn active(self) -> bool {
        matches!(
            self,
            RenewalState::Registering
                | RenewalState::Registered
                | RenewalState::Forfeiting
                | RenewalState::Unknown
        )
    }
}

/// The latest renewal of one offer.
#[derive(Debug, Clone)]
pub struct Renewal {
    pub state: RenewalState,
    /// The coin being renewed.
    pub coin: OutPoint,
    pub expires_at: u64,
    pub deadline: u64,
    pub intent_id: Option<String>,
    pub fee: Option<u64>,
    /// Attempts on this coin.
    pub attempts: u32,
    /// Not before (unix seconds): the next attempt after a failure; resolving an `Unknown` one.
    pub retry_at: u64,
    pub error: Option<String>,
    pub renewed: Option<OutPoint>,
}

fn now_secs() -> u64 {
    ark::now_ms() / 1000
}

impl Striker {
    fn policy(&self) -> planner::Policy {
        let r = &self.config.renew;
        planner::Policy {
            window: Duration::from_secs(u64::try_from(r.window_secs).unwrap_or(0)),
            reserve: r.reserve,
            min_gain: r.min_gain,
            max_concurrent: r.max_concurrent,
        }
    }

    /// Renews resting offers until the process ends (if renewal is enabled).
    pub async fn renew_offers(self: Arc<Self>) {
        if !self.config.renew.enabled {
            return;
        }
        loop {
            if let Err(e) = self.renew_tick().await {
                self.log(format!("renew: {e}"));
            }
            tokio::time::sleep(self.config.renew.poll).await;
        }
    }

    async fn renew_tick(self: &Arc<Self>) -> Result<()> {
        self.resolve_unknown().await;
        self.refresh_expiries().await?;
        let now = now_secs();
        let policy = self.policy();
        let plan = {
            let st = lock(&self.state);
            let reserved = crate::rfq::reserved_units(
                &st.offers,
                st.swaps.values().map(|s| (s.state, s.allocation)),
            );
            let candidates: Vec<planner::Candidate<ScriptBuf>> = st
                .offers
                .iter()
                .zip(&reserved)
                .filter(|(o, _)| !o.renewing)
                .filter_map(|(o, r)| {
                    let key = o.offer.instance.script_pubkey();
                    let retry_at = st
                        .renewals
                        .get(&key)
                        .filter(|x| x.coin == o.coin)
                        .map_or(0, |x| x.retry_at);
                    Some(planner::Candidate {
                        busy: *r > 0 || st.round_offers.contains(&key),
                        key,
                        expires_at: o.expires_at?,
                        retry_at,
                    })
                })
                .collect();
            let active = st.renewals.values().filter(|r| r.state.active()).count();
            planner::plan(
                &candidates,
                active,
                st.vtxo_lifetime.map(Duration::from_secs),
                &policy,
                now,
            )
        };
        for key in &plan.late {
            self.report(key, "missed its renewal deadline", now);
        }
        for key in &plan.expired {
            self.report(key, "EXPIRED unrenewed: arkd sweeps it", now);
        }
        for key in plan.start {
            if let Some(target) = self.begin_renewal(&key, now) {
                let s = self.clone();
                tokio::spawn(async move { s.run_renewal(key, target).await });
            }
        }
        Ok(())
    }

    /// Logs a problem with an offer's coin, once per coin and problem.
    fn report(&self, key: &ScriptBuf, what: &str, now: u64) {
        let mut st = lock(&self.state);
        let Some(o) = st
            .offers
            .iter()
            .find(|o| &o.offer.instance.script_pubkey() == key)
        else {
            return;
        };
        let line = format!(
            "renew: offer of maker {} coin {} {what} (expires {}, now {now})",
            o.offer.quote_terms.maker,
            o.coin,
            o.expires_at.unwrap_or(0)
        );
        let coin = o.coin;
        if st.reported.insert((coin, what.to_string())) {
            drop(st);
            self.log(line);
        }
    }

    /// Learns the expiry of every offer coin not known yet (new offers, coins changed by fills).
    async fn refresh_expiries(&self) -> Result<()> {
        let unknown: Vec<OutPoint> = lock(&self.state)
            .offers
            .iter()
            .filter(|o| !o.renewing && o.expires_at.is_none())
            .map(|o| o.coin)
            .collect();
        if unknown.is_empty() {
            return Ok(());
        }
        let coins = self.indexer.vtxos(Query::Outpoints(&unknown)).await?;
        let mut st = lock(&self.state);
        for c in coins {
            if let Some(o) = st.offers.iter_mut().find(|o| o.coin == c.outpoint) {
                o.expires_at = u64::try_from(c.expires_at).ok().filter(|e| *e > 0);
            }
        }
        Ok(())
    }

    /// Takes the offer out of the book for its renewal, if it can be renewed now.
    fn begin_renewal(&self, key: &ScriptBuf, now: u64) -> Option<driver::Target> {
        let mut guard = lock(&self.state);
        let st: &mut State = &mut guard;
        let i = st
            .offers
            .iter()
            .position(|o| &o.offer.instance.script_pubkey() == key)?;
        let reserved = st
            .swaps
            .values()
            .any(|s| s.state.reserves() && s.allocation.offer == i);
        let o = &st.offers[i];
        if o.renewing || reserved || st.round_offers.contains(key) {
            return None;
        }
        let expires_at = o.expires_at?;
        let attempts = st
            .renewals
            .get(key)
            .filter(|r| r.coin == o.coin)
            .map_or(0, |r| r.attempts);
        let target = driver::Target {
            offer: o.offer.clone(),
            asset: o.asset,
            coin: o.coin,
            sats: o.sats,
            units: o.units,
        };
        let deadline = expires_at.saturating_sub(self.config.renew.reserve.as_secs());
        st.renewals.insert(
            key.clone(),
            Renewal {
                state: RenewalState::Registering,
                coin: o.coin,
                expires_at,
                deadline,
                intent_id: None,
                fee: None,
                attempts: attempts + 1,
                retry_at: 0,
                error: None,
                renewed: None,
            },
        );
        st.offers[i].renewing = true;
        let asset = st.offers[i].asset;
        self.publish_book(&st.offers, &asset);
        drop(guard);
        self.log(format!(
            "renew: offer of maker {} coin {} (expires {expires_at}, deadline {deadline}, now {now}): off the book for renewal",
            target.offer.quote_terms.maker, target.coin
        ));
        Some(target)
    }

    async fn run_renewal(self: Arc<Self>, key: ScriptBuf, target: driver::Target) {
        let progress = {
            let s = self.clone();
            let key = key.clone();
            move |p: driver::Progress| {
                let mut st = lock(&s.state);
                let Some(r) = st.renewals.get_mut(&key) else {
                    return;
                };
                match p {
                    driver::Progress::Registered { intent_id, fee } => {
                        r.state = RenewalState::Registered;
                        r.intent_id = Some(intent_id);
                        r.fee = Some(fee);
                    }
                    driver::Progress::Forfeiting { .. } => r.state = RenewalState::Forfeiting,
                }
            }
        };
        // The renewal is in the database before arkd holds an intent for the coin, so a restart
        // knows to look for its outcome.
        if let Err(e) = self.flush().await {
            let outcome = Err(driver::Failure::NotRenewed(crate::Error(format!(
                "the store is unavailable: {e}"
            ))));
            self.finish_renewal(&key, &target, outcome);
            return;
        }
        let driver = driver::Driver {
            client: &self.client,
            info: &self.info,
            keypair: &self.keypair,
            timeout: self.config.renew.batch_timeout,
        };
        let outcome = driver.renew(&target, &progress).await;
        self.finish_renewal(&key, &target, outcome);
    }

    fn finish_renewal(
        &self,
        key: &ScriptBuf,
        target: &driver::Target,
        outcome: Result<driver::Renewed, driver::Failure>,
    ) {
        let now = now_secs();
        let mut guard = lock(&self.state);
        let st: &mut State = &mut guard;
        let maker = target.offer.quote_terms.maker;
        let line = match outcome {
            Ok(r) => {
                if let Some(l) = r.lifetime_secs {
                    st.vtxo_lifetime = Some(l);
                }
                if let Some(o) = st
                    .offers
                    .iter_mut()
                    .find(|o| &o.offer.instance.script_pubkey() == key && o.coin == target.coin)
                {
                    o.coin = r.coin;
                    o.sats = r.sats;
                    o.prev_tx = r.leaf.clone();
                    o.expires_at = None;
                    o.renewing = false;
                }
                if let Some(x) = st.renewals.get_mut(key) {
                    x.state = RenewalState::Renewed;
                    x.renewed = Some(r.coin);
                    x.error = None;
                }
                self.renewed(
                    hex::encode(key.as_bytes()),
                    target.coin,
                    r.coin,
                    r.fee,
                    Some(r.commitment_txid),
                );
                format!(
                    "renew: offer of maker {maker} renewed {} -> {} in commitment {}, paying arkd {} sats",
                    target.coin, r.coin, r.commitment_txid, r.fee
                )
            }
            Err(driver::Failure::Unknown(e)) => {
                if let Some(x) = st.renewals.get_mut(key) {
                    x.state = RenewalState::Unknown;
                    x.error = Some(e.0.clone());
                }
                format!("renew: offer of maker {maker} coin {}: outcome unknown, checking the indexer: {e}", target.coin)
            }
            Err(f) => {
                let refused = matches!(f, driver::Failure::FeeAboveMax { .. });
                if let Some(o) = st
                    .offers
                    .iter_mut()
                    .find(|o| &o.offer.instance.script_pubkey() == key)
                {
                    o.renewing = false;
                }
                if let Some(x) = st.renewals.get_mut(key) {
                    x.state = if refused {
                        RenewalState::Refused
                    } else {
                        RenewalState::Failed
                    };
                    x.retry_at = now + self.config.renew.retry_after.as_secs();
                    x.error = Some(f.to_string());
                }
                if refused {
                    format!(
                        "renew: REFUSED offer of maker {maker} coin {}: {f}; the coin stays unrenewed",
                        target.coin
                    )
                } else {
                    format!(
                        "renew: offer of maker {maker} coin {} failed, back on the book: {f}",
                        target.coin
                    )
                }
            }
        };
        self.publish_book(&st.offers, &target.asset);
        drop(guard);
        self.log(line);
    }

    /// Settles renewals whose batch outcome was not seen: the old coin spent means the batch
    /// renewed it, and the offer moves to its coin at the same address; unspent, the offer goes
    /// back on the book with it.
    async fn resolve_unknown(&self) {
        let now = now_secs();
        let pending: Vec<(ScriptBuf, OutPoint)> = lock(&self.state)
            .renewals
            .iter()
            .filter(|(_, r)| r.state == RenewalState::Unknown && r.retry_at <= now)
            .map(|(k, r)| (k.clone(), r.coin))
            .collect();
        for (key, coin) in pending {
            if let Err(e) = self.resolve(&key, coin).await {
                self.log(format!("renew: resolving {coin}: {e}"));
            }
        }
    }

    async fn resolve(&self, key: &ScriptBuf, coin: OutPoint) -> Result<()> {
        let old = self.indexer.vtxos(Query::Outpoints(&[coin])).await?;
        let spent = old
            .iter()
            .any(|c| c.is_spent || c.is_swept || c.is_unrolled);
        let (address, asset) = {
            let st = lock(&self.state);
            let Some(o) = st
                .offers
                .iter()
                .find(|o| &o.offer.instance.script_pubkey() == key)
            else {
                return Ok(());
            };
            (o.offer.instance.address(), o.asset)
        };
        let renewed = if spent {
            let coins = self.indexer.vtxos(Query::Addresses(&[address])).await?;
            let Some(c) = coins
                .into_iter()
                .filter(|c| &c.script == key && !c.is_spent && !c.is_preconfirmed)
                .max_by_key(|c| {
                    c.assets
                        .iter()
                        .filter(|a| a.asset_id == asset)
                        .map(|a| a.amount)
                        .sum::<u64>()
                })
            else {
                // Not visible yet: try again next tick.
                return Ok(());
            };
            let prev = ark::prev_txs(&self.client, &[c.outpoint])
                .await?
                .remove(&c.outpoint.txid)
                .ok_or_else(|| crate::Error::msg("the renewed coin's transaction is unknown"))?;
            Some((c, prev))
        } else {
            None
        };
        let mut st = lock(&self.state);
        let line = {
            let Some(o) = st
                .offers
                .iter_mut()
                .find(|o| &o.offer.instance.script_pubkey() == key)
            else {
                return Ok(());
            };
            o.renewing = false;
            match renewed {
                Some((c, prev)) => {
                    // The batch took what the coin lost, whatever fee was registered.
                    self.renewed(
                        hex::encode(key.as_bytes()),
                        coin,
                        c.outpoint,
                        o.sats.saturating_sub(c.amount.to_sat()),
                        c.commitment_txids.first().copied(),
                    );
                    o.coin = c.outpoint;
                    o.sats = c.amount.to_sat();
                    o.prev_tx = prev;
                    o.expires_at = None;
                    format!("renew: {coin} was renewed: offer now at {}", c.outpoint)
                }
                None => format!("renew: {coin} was not renewed: back on the book"),
            }
        };
        let renewed_ok = line.contains("was renewed");
        if let Some(x) = st.renewals.get_mut(key) {
            if renewed_ok {
                x.state = RenewalState::Renewed;
            } else {
                x.state = RenewalState::Failed;
                x.retry_at = now_secs() + self.config.renew.retry_after.as_secs();
            }
        }
        if let Some(asset) = st
            .offers
            .iter()
            .find(|o| &o.offer.instance.script_pubkey() == key)
            .map(|o| o.asset)
        {
            self.publish_book(&st.offers, &asset);
        }
        drop(st);
        self.log(line);
        Ok(())
    }
}
