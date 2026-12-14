//! Striker's state across restarts: what the engine holds in [`State`] that must outlive the
//! process goes to Postgres through [`crate::store`], and comes back on start.
//!
//! Write path. The engine changes [`State`] under its lock, as before; it never writes SQL.
//! [`Striker::flush`] takes a consistent cut of the state under that lock, compares it with what
//! the database holds (the rows last written, kept in memory) and writes the difference in one
//! transaction. Flushes run one at a time, in order, so a later state never loses to an earlier
//! one. A background loop ([`Striker::persist`]) flushes every few hundred milliseconds; the
//! engine also flushes before anything outside Striker could act on a state the database does not
//! hold yet:
//! - before an RFQ quote goes out (a client may fund its deposit; Striker must still know it);
//! - before a round is submitted to arkd (its txid is on its deposits, to tell after a restart
//!   whether the round settled them);
//! - before a renewal intent is registered (a restart then knows the coin may be in a batch);
//! - when an offer is accepted, and when the process stops.
//!
//! What persists: resting offers (terms, quote, coin), Intents swaps (quoted, funded, filling, and
//! those that ended within [`ENDED_RETENTION_SECS`] for their status), whose live quotes and
//! deposits are the reservations on the makers' units, and the latest renewal per offer. What
//! does not: Taker B's orders, their locked coins and pending `sign` messages, and the round being
//! built or signed. A taker's WebSocket does not survive a restart either; an order ends with it
//! and the taker places it again. A round interrupted by a restart is abandoned: nothing was
//! submitted (its signatures are of no use to anyone else), or it was and arkd settled it, which
//! [`Striker::restore`] reads from the indexer.
//!
//! Restore ([`Striker::restore`], before serving) loads the rows and reconciles them with arkd's
//! indexer, since coins may have moved while Striker was down:
//! - an offer whose coin is unspent rests on it; one whose coin was spent (a fill or renewal that
//!   settled just before the stop) moves to the offer's coin at its address, as a renewal does;
//!   none there, it leaves the book and the swaps reserved on it fail;
//! - a funded or filling deposit still unspent goes back to the next round; spent by the round
//!   recorded on it, it settled; spent otherwise, it failed. Quotes stay quoted: the deposit
//!   watcher picks up a deposit funded in time, even while Striker was down;
//! - a renewal that was in flight becomes `unknown` and is resolved from the indexer once arkd has
//!   had time to run or drop its batch (`batch_timeout`), the offer off the book meanwhile;
//! - a trade the event log shows `matched` or `submitted` settled if its round's transaction spent
//!   the offer's coin, and failed otherwise ([`crate::events`]).

use crate::ark;
use crate::book::Allocation;
use crate::book::RestingOffer;
use crate::book::SIDE;
use crate::error::Context;
use crate::indexer::Query;
use crate::offers::units_of;
use crate::renew::Renewal;
use crate::renew::RenewalState;
use crate::rfq::DepositCoin;
use crate::rfq::Swap;
use crate::rfq::SwapState;
use crate::round::lock;
use crate::round::State;
use crate::round::Striker;
use crate::store::Changes;
use crate::store::DepositRow;
use crate::store::OfferRow;
use crate::store::RenewalRow;
use crate::store::Store;
use crate::store::SwapRow;
use crate::Error;
use crate::Result;
use ark_core::asset::AssetId;
use bitcoin::consensus;
use bitcoin::secp256k1::schnorr;
use bitcoin::secp256k1::PublicKey;
use bitcoin::Network;
use bitcoin::OutPoint;
use bitcoin::ScriptBuf;
use bitcoin::Transaction;
use bitcoin::Txid;
use bitcoin::XOnlyPublicKey;
use std::collections::HashMap;
use std::collections::HashSet;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;
use striker_contracts::deposit;
use striker_contracts::deposit::Deposit;
use striker_contracts::offer::Offer;
use striker_contracts::offer::Quote;
use striker_contracts::offer::QuoteTerms;
use striker_contracts::offer::RenewTerms;
use striker_contracts::Operator;

/// How long an ended swap (settled or failed) stays in memory, and is loaded on start, so its
/// client can still ask for the status. The database keeps it.
pub const ENDED_RETENTION_SECS: u64 = 24 * 3_600;

/// The store and the rows it holds, as last written.
pub struct Persister {
    store: Store,
    /// Held across a flush, so flushes run one at a time and in order.
    written: tokio::sync::Mutex<Written>,
}

impl Persister {
    pub fn new(store: Store) -> Self {
        Self {
            store,
            written: tokio::sync::Mutex::new(Written::default()),
        }
    }

    pub fn store(&self) -> &Store {
        &self.store
    }
}

/// What the database holds of the state in memory.
#[derive(Debug, Default)]
struct Written {
    offers: HashMap<Vec<u8>, OfferRow>,
    swaps: HashMap<String, SwapRow>,
    renewals: HashMap<Vec<u8>, RenewalRow>,
    vtxo_lifetime: Option<u64>,
}

impl Written {
    fn record(&mut self, c: Changes, forget: &[String]) {
        for s in &c.removed_offers {
            self.offers.remove(s);
        }
        for s in &c.removed_renewals {
            self.renewals.remove(s);
        }
        for o in c.offers {
            self.offers.insert(o.script.clone(), o);
        }
        for s in c.swaps {
            self.swaps.insert(s.rfq_id.clone(), s);
        }
        for r in c.renewals {
            self.renewals.insert(r.offer_script.clone(), r);
        }
        if c.vtxo_lifetime.is_some() {
            self.vtxo_lifetime = c.vtxo_lifetime;
        }
        for id in forget {
            self.swaps.remove(id);
        }
    }
}

/// What `st` changes against what the database holds, and the swaps no longer in memory (pruned
/// after they ended: the database keeps them).
fn diff(w: &Written, st: &State) -> (Changes, Vec<String>) {
    let mut c = Changes::default();
    let mut live = HashSet::new();
    for o in &st.offers {
        let row = offer_row(o);
        live.insert(row.script.clone());
        if w.offers.get(&row.script) != Some(&row) {
            c.offers.push(row);
        }
    }
    c.removed_offers = w
        .offers
        .keys()
        .filter(|k| !live.contains(*k))
        .cloned()
        .collect();
    for s in st.swaps.values() {
        let old = w.swaps.get(&s.rfq_id);
        // An ended swap never changes again.
        if old.is_some_and(|o| ended(&o.state)) {
            continue;
        }
        let row = swap_row(s);
        if old != Some(&row) {
            c.swaps.push(row);
        }
    }
    let forget = w
        .swaps
        .keys()
        .filter(|id| !st.swaps.contains_key(*id))
        .cloned()
        .collect();
    let mut live = HashSet::new();
    for (key, r) in &st.renewals {
        let row = renewal_row(key, r);
        live.insert(row.offer_script.clone());
        if w.renewals.get(&row.offer_script) != Some(&row) {
            c.renewals.push(row);
        }
    }
    c.removed_renewals = w
        .renewals
        .keys()
        .filter(|k| !live.contains(*k))
        .cloned()
        .collect();
    if st.vtxo_lifetime != w.vtxo_lifetime {
        c.vtxo_lifetime = st.vtxo_lifetime;
    }
    (c, forget)
}

fn ended(state: &str) -> bool {
    matches!(
        SwapState::parse(state),
        Some(SwapState::Settled | SwapState::Failed)
    )
}

// ------------------------------------------------------------------ rows

pub fn offer_row(o: &RestingOffer) -> OfferRow {
    OfferRow {
        script: o.offer.instance.script_pubkey().to_bytes(),
        maker: o.offer.quote_terms.maker.to_string(),
        epoch: o.offer.quote_terms.epoch,
        asset: o.offer.quote_terms.asset.clone(),
        renew_striker: o.offer.renew_terms.striker.to_string(),
        renew_window: o.offer.renew_terms.renew_window,
        max_fee: o.offer.renew_terms.max_fee,
        rate_num: o.quote.rate_num,
        rate_den: o.quote.rate_den,
        floor: o.quote.floor,
        min_fill: o.quote.min_fill,
        expiry: o.quote.expiry,
        message: o.message.clone(),
        signature: o.signature.serialize().to_vec(),
        coin: o.coin.to_string(),
        sats: o.sats,
        units: o.units,
        prev_tx: consensus::serialize(&o.prev_tx),
        expires_at: o.expires_at,
        renewing: o.renewing,
    }
}

fn field<T, E: std::fmt::Display>(r: std::result::Result<T, E>, what: &str) -> Result<T> {
    r.map_err(|e| Error(format!("{what}: {e}")))
}

/// The offer a row describes, under this operator. Its covenant must still derive the stored
/// script.
pub fn offer_from_row(r: &OfferRow, operator: Operator, network: Network) -> Result<RestingOffer> {
    let offer = field(
        Offer::new(
            QuoteTerms {
                maker: field(XOnlyPublicKey::from_str(&r.maker), "maker")?,
                epoch: r.epoch,
                asset: r.asset.clone(),
            },
            RenewTerms {
                striker: field(PublicKey::from_str(&r.renew_striker), "renew striker")?,
                renew_window: r.renew_window,
                max_fee: r.max_fee,
            },
            operator,
            network,
        ),
        "offer",
    )?;
    if offer.instance.script_pubkey().as_bytes() != r.script.as_slice() {
        return Err(Error::msg(
            "the offer's terms no longer give its stored script (another operator?)",
        ));
    }
    Ok(RestingOffer {
        asset: field(AssetId::from_str(&r.asset), "asset")?,
        quote: Quote {
            side: SIDE,
            rate_num: r.rate_num,
            rate_den: r.rate_den,
            floor: r.floor,
            min_fill: r.min_fill,
            expiry: r.expiry,
        },
        message: r.message.clone(),
        signature: field(schnorr::Signature::from_slice(&r.signature), "signature")?,
        coin: field(OutPoint::from_str(&r.coin), "coin")?,
        sats: r.sats,
        units: r.units,
        prev_tx: field(consensus::deserialize(&r.prev_tx), "prev_tx")?,
        expires_at: r.expires_at,
        renewing: r.renewing,
        offer,
    })
}

pub fn swap_row(s: &Swap) -> SwapRow {
    let t = &s.deposit.terms;
    SwapRow {
        rfq_id: s.rfq_id.clone(),
        client: s.client.clone(),
        state: s.state.as_str().into(),
        updated_at: s.updated_at,
        quote: s.quote.to_string(),
        receiver: t.receiver.to_vec(),
        user_key: t.user.to_string(),
        taker: t.taker.to_string(),
        asset: t.asset.clone(),
        nonce: t.nonce.to_vec(),
        address: s.address.clone(),
        script: s.script.to_bytes(),
        from_amount: s.from_amount,
        offer_script: s.offer.to_bytes(),
        maker_sats: s.allocation.maker_sats,
        units: s.allocation.units,
        carrier: s.carrier,
        valid_until: s.valid_until,
        coin: s.coin.as_ref().map(|c| DepositRow {
            coin: c.outpoint.to_string(),
            sats: c.sats,
            prev_tx: c.prev_tx.as_ref().map(consensus::serialize),
        }),
        round_txid: s.round_txid.map(|t| t.to_string()),
        fill_txid: s.fill_txid.clone(),
        reason: s.reason.clone(),
    }
}

/// The swap a row describes, its allocation pointing into `offers` (`usize::MAX` if its offer is
/// gone). Its deposit contract must still derive the stored script.
pub fn swap_from_row(
    r: &SwapRow,
    offers: &[RestingOffer],
    operator: Operator,
    network: Network,
) -> Result<Swap> {
    let state = SwapState::parse(&r.state).context(format!("state {}", r.state))?;
    let deposit = field(
        Deposit::new(
            deposit::Terms {
                receiver: r
                    .receiver
                    .as_slice()
                    .try_into()
                    .map_err(|_| Error::msg("receiver: not 32 bytes"))?,
                user: field(XOnlyPublicKey::from_str(&r.user_key), "user")?,
                taker: field(XOnlyPublicKey::from_str(&r.taker), "taker")?,
                asset: r.asset.clone(),
                amount: r.units,
                nonce: r
                    .nonce
                    .as_slice()
                    .try_into()
                    .map_err(|_| Error::msg("nonce: not 32 bytes"))?,
            },
            operator,
            network,
        ),
        "deposit",
    )?;
    let script = deposit.instance.script_pubkey();
    if script.as_bytes() != r.script.as_slice() {
        return Err(Error::msg(
            "the deposit's terms no longer give its stored script (another operator?)",
        ));
    }
    let offer = ScriptBuf::from_bytes(r.offer_script.clone());
    let coin = match &r.coin {
        Some(c) => Some(DepositCoin {
            outpoint: field(OutPoint::from_str(&c.coin), "coin")?,
            sats: c.sats,
            prev_tx: c
                .prev_tx
                .as_ref()
                .map(|t| field(consensus::deserialize::<Transaction>(t), "coin prev_tx"))
                .transpose()?,
        }),
        None => None,
    };
    Ok(Swap {
        rfq_id: r.rfq_id.clone(),
        client: r.client.clone(),
        state,
        updated_at: r.updated_at,
        quote: field(serde_json::from_str(&r.quote), "quote")?,
        address: deposit.instance.address().encode(),
        deposit,
        script,
        from_amount: r.from_amount,
        allocation: Allocation {
            offer: offers
                .iter()
                .position(|o| o.offer.instance.script_pubkey() == offer)
                .unwrap_or(usize::MAX),
            maker_sats: r.maker_sats,
            units: r.units,
        },
        offer,
        carrier: r.carrier,
        valid_until: r.valid_until,
        coin,
        round_txid: r
            .round_txid
            .as_deref()
            .map(|t| field(Txid::from_str(t), "round_txid"))
            .transpose()?,
        fill_txid: r.fill_txid.clone(),
        reason: r.reason.clone(),
    })
}

pub fn renewal_row(key: &ScriptBuf, r: &Renewal) -> RenewalRow {
    RenewalRow {
        offer_script: key.to_bytes(),
        state: r.state.as_str().into(),
        coin: r.coin.to_string(),
        expires_at: r.expires_at,
        deadline: r.deadline,
        intent_id: r.intent_id.clone(),
        fee: r.fee,
        attempts: r.attempts,
        retry_at: r.retry_at,
        error: r.error.clone(),
        renewed: r.renewed.map(|o| o.to_string()),
    }
}

pub fn renewal_from_row(r: &RenewalRow) -> Result<(ScriptBuf, Renewal)> {
    Ok((
        ScriptBuf::from_bytes(r.offer_script.clone()),
        Renewal {
            state: RenewalState::parse(&r.state).context(format!("state {}", r.state))?,
            coin: field(OutPoint::from_str(&r.coin), "coin")?,
            expires_at: r.expires_at,
            deadline: r.deadline,
            intent_id: r.intent_id.clone(),
            fee: r.fee,
            attempts: r.attempts,
            retry_at: r.retry_at,
            error: r.error.clone(),
            renewed: r
                .renewed
                .as_deref()
                .map(|o| field(OutPoint::from_str(o), "renewed"))
                .transpose()?,
        },
    ))
}

fn now_secs() -> u64 {
    ark::now_ms() / 1000
}

impl Striker {
    fn operator(&self) -> Result<Operator> {
        Ok(Operator {
            key: self.info.signer_pk.x_only_public_key().0,
            exit_delay_seconds: ark::exit_delay_seconds(&self.info)?,
        })
    }

    /// Writes what changed since the last flush, in one transaction. Returns once the database
    /// holds the state as of the call (or a later one).
    pub async fn flush(&self) -> Result<()> {
        let mut written = self.persist.written.lock().await;
        let (changes, forget) = diff(&written, &lock(&self.state));
        if !changes.is_empty() {
            self.persist.store.apply(&changes).await?;
        }
        written.record(changes, &forget);
        Ok(())
    }

    /// Flushes every `every` until the process ends.
    pub async fn persist(self: Arc<Self>, every: Duration) {
        let mut failing = false;
        loop {
            tokio::time::sleep(every).await;
            match self.flush().await {
                Ok(()) if failing => {
                    failing = false;
                    self.log("store: writing again");
                }
                Ok(()) => {}
                // Logged once per outage: the state stays in memory and is written once the
                // database is back.
                Err(e) if !failing => {
                    failing = true;
                    self.log(format!("store: cannot write: {e}"));
                }
                Err(_) => {}
            }
        }
    }

    /// Loads Striker's state from its database and reconciles it with arkd's indexer. Call once,
    /// before serving.
    pub async fn restore(&self) -> Result<()> {
        let store = &self.persist.store;
        store.claim(&self.keypair.public_key().to_string()).await?;
        let now = now_secs();
        let loaded = store.load(now.saturating_sub(ENDED_RETENTION_SECS)).await?;
        let operator = self.operator()?;
        let network = self.info.network;

        let mut offers = vec![];
        for r in &loaded.offers {
            match offer_from_row(r, operator, network) {
                Ok(o) => offers.push(o),
                Err(e) => self.log(format!("restore: dropping offer of maker {}: {e}", r.maker)),
            }
        }
        let mut swaps = HashMap::new();
        for r in &loaded.swaps {
            match swap_from_row(r, &offers, operator, network) {
                Ok(s) => {
                    swaps.insert(s.rfq_id.clone(), s);
                }
                Err(e) => self.log(format!("restore: rfq {}: {e}", r.rfq_id)),
            }
        }
        let mut renewals = HashMap::new();
        for r in &loaded.renewals {
            match renewal_from_row(r) {
                Ok((key, x)) => {
                    renewals.insert(key, x);
                }
                Err(e) => self.log(format!("restore: renewal: {e}")),
            }
        }
        {
            let mut written = self.persist.written.lock().await;
            *written = Written {
                offers: loaded
                    .offers
                    .into_iter()
                    .map(|o| (o.script.clone(), o))
                    .collect(),
                swaps: loaded
                    .swaps
                    .into_iter()
                    .map(|s| (s.rfq_id.clone(), s))
                    .collect(),
                renewals: loaded
                    .renewals
                    .into_iter()
                    .map(|r| (r.offer_script.clone(), r))
                    .collect(),
                vtxo_lifetime: loaded.vtxo_lifetime,
            };
            let mut st = lock(&self.state);
            st.offers = offers;
            st.swaps = swaps;
            st.renewals = renewals;
            st.vtxo_lifetime = loaded.vtxo_lifetime;
            let (n_offers, n_swaps) = (st.offers.len(), st.swaps.len());
            let open = st.swaps.values().filter(|s| s.state.reserves()).count();
            drop(st);
            self.log(format!(
                "restore: {n_offers} offer(s), {n_swaps} swap(s) ({open} open), {} renewal(s)",
                written.renewals.len()
            ));
        }
        self.reconcile(now).await?;
        // Trades a stop left open are settled or failed from the indexer. Not fatal: they stay
        // open until the next start.
        if let Err(e) = self.close_open_trades().await {
            self.log(format!("restore: open trades: {e}"));
        }
        self.flush().await
    }

    /// Brings restored state in line with the indexer (see the module docs).
    async fn reconcile(&self, now: u64) -> Result<()> {
        // Renewals in flight: their outcome is read from the indexer once arkd has had time to
        // run or drop the batch. Their offers stay off the book meanwhile.
        {
            let mut st = lock(&self.state);
            let resolve_at = now + self.config.renew.batch_timeout.as_secs();
            let mut active = HashSet::new();
            for (key, r) in st.renewals.iter_mut() {
                if r.state.active() {
                    r.state = RenewalState::Unknown;
                    r.retry_at = resolve_at;
                    r.error = Some("Striker restarted during the renewal".into());
                    active.insert(key.clone());
                }
            }
            for o in st.offers.iter_mut() {
                o.renewing = active.contains(&o.offer.instance.script_pubkey());
            }
            // Swaps reserved on an offer Striker no longer holds cannot be filled.
            for s in st.swaps.values_mut() {
                if s.allocation.offer == usize::MAX && s.state.reserves() {
                    s.set(SwapState::Failed, Some("the maker's offer is gone".into()));
                }
            }
        }
        self.reconcile_offers().await?;
        self.reconcile_deposits().await
    }

    /// Offers whose coin was spent while Striker was down follow the offer to its coin at the
    /// same address; none there, they leave the book.
    async fn reconcile_offers(&self) -> Result<()> {
        let coins: Vec<OutPoint> = lock(&self.state)
            .offers
            .iter()
            .filter(|o| !o.renewing)
            .map(|o| o.coin)
            .collect();
        if coins.is_empty() {
            return Ok(());
        }
        let seen = self.indexer.vtxos(Query::Outpoints(&coins)).await?;
        let mut moved = vec![];
        {
            let mut st = lock(&self.state);
            for o in st.offers.iter_mut().filter(|o| !o.renewing) {
                match seen.iter().find(|c| c.outpoint == o.coin) {
                    Some(c) if !c.is_spent && !c.is_swept && !c.is_unrolled => {
                        o.expires_at = u64::try_from(c.expires_at).ok().filter(|e| *e > 0);
                    }
                    // Spent, swept, or unknown to the indexer: look at the address.
                    _ => moved.push((o.offer.instance.script_pubkey(), o.coin)),
                }
            }
        }
        if moved.is_empty() {
            return Ok(());
        }
        let addresses: Vec<_> = {
            let st = lock(&self.state);
            st.offers
                .iter()
                .filter(|o| {
                    moved
                        .iter()
                        .any(|(s, _)| *s == o.offer.instance.script_pubkey())
                })
                .map(|o| o.offer.instance.address())
                .collect()
        };
        let at = self.indexer.vtxos(Query::Addresses(&addresses)).await?;
        let mut found = vec![];
        {
            let st = lock(&self.state);
            for (script, _) in &moved {
                let Some(o) = st
                    .offers
                    .iter()
                    .find(|o| &o.offer.instance.script_pubkey() == script)
                else {
                    continue;
                };
                let best = at
                    .iter()
                    .filter(|c| &c.script == script && !c.is_spent && !c.is_swept)
                    .max_by_key(|c| (units_of(&c.assets, &o.asset), c.amount));
                if let Some(c) = best {
                    found.push((script.clone(), c.clone()));
                }
            }
        }
        let outpoints: Vec<OutPoint> = found.iter().map(|(_, c)| c.outpoint).collect();
        let prev = if outpoints.is_empty() {
            HashMap::new()
        } else {
            ark::prev_txs(&self.client, &outpoints).await?
        };
        let mut st = lock(&self.state);
        for (script, old) in moved {
            let new = found
                .iter()
                .find(|(s, _)| *s == script)
                .and_then(|(_, c)| Some((c, prev.get(&c.outpoint.txid)?)));
            let Some(i) = st
                .offers
                .iter()
                .position(|o| o.offer.instance.script_pubkey() == script)
            else {
                continue;
            };
            match new {
                Some((c, prev_tx)) => {
                    let o = &mut st.offers[i];
                    o.coin = c.outpoint;
                    o.sats = c.amount.to_sat();
                    o.units = units_of(&c.assets, &o.asset);
                    o.prev_tx = prev_tx.clone();
                    o.expires_at = u64::try_from(c.expires_at).ok().filter(|e| *e > 0);
                    let line = format!(
                        "restore: offer of maker {} moved {old} -> {} while Striker was down",
                        o.offer.quote_terms.maker, c.outpoint
                    );
                    self.log(line);
                }
                None => {
                    self.log(format!(
                        "restore: offer coin {old} is gone and its address holds no other"
                    ));
                    self.remove_offer(&mut st, i);
                }
            }
        }
        Ok(())
    }

    /// Deposits that were funded or in a round: unspent, they go to the next round; spent by the
    /// round recorded on them, they settled; spent otherwise, they failed.
    async fn reconcile_deposits(&self) -> Result<()> {
        let open: Vec<(String, OutPoint, Option<Txid>)> = lock(&self.state)
            .swaps
            .values()
            .filter(|s| matches!(s.state, SwapState::Funded | SwapState::Filling))
            .filter_map(|s| Some((s.rfq_id.clone(), s.coin.as_ref()?.outpoint, s.round_txid)))
            .collect();
        if open.is_empty() {
            return Ok(());
        }
        let outpoints: Vec<OutPoint> = open.iter().map(|(_, o, _)| *o).collect();
        let seen = self.indexer.vtxos(Query::Outpoints(&outpoints)).await?;
        let mut st = lock(&self.state);
        for (id, coin, round) in open {
            let Some(s) = st.swaps.get_mut(&id) else {
                continue;
            };
            let short = &id[..id.len().min(8)];
            match seen.iter().find(|c| c.outpoint == coin) {
                Some(c) if c.is_spent && c.ark_txid.is_some() && c.ark_txid == round => {
                    s.fill_txid = round.map(|t| t.to_string());
                    s.set(SwapState::Settled, None);
                    self.log(format!("restore: rfq {short} settled before the restart"));
                }
                Some(c) if c.is_spent || c.is_swept || c.is_unrolled => {
                    s.set(SwapState::Failed, Some("deposit spent elsewhere".into()));
                    self.log(format!("restore: rfq {short}: deposit spent elsewhere"));
                }
                // Unspent (or not indexed yet: the round checks again before it spends it).
                _ => {
                    if s.state == SwapState::Filling {
                        s.set(SwapState::Funded, None);
                    }
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bitcoin::hashes::Hash;
    use bitcoin::key::Keypair;
    use bitcoin::secp256k1::Secp256k1;
    use bitcoin::secp256k1::SecretKey;
    use serde_json::json;

    const ASSET: &str = "8c8922a605959c4f4d07ee903a52bc6e2dd2eb3315644c3d2bcd2b8743847c030000";

    fn key(b: u8) -> Keypair {
        Keypair::from_secret_key(
            &Secp256k1::new(),
            &SecretKey::from_slice(&[b; 32]).expect("key"),
        )
    }

    fn operator(b: u8) -> Operator {
        Operator {
            key: key(b).x_only_public_key().0,
            exit_delay_seconds: 1024,
        }
    }

    fn outpoint(n: u8) -> OutPoint {
        OutPoint::new(Txid::from_byte_array([n; 32]), u32::from(n))
    }

    fn tx() -> Transaction {
        Transaction {
            version: bitcoin::transaction::Version::non_standard(3),
            lock_time: bitcoin::absolute::LockTime::ZERO,
            input: vec![],
            output: vec![bitcoin::TxOut {
                value: bitcoin::Amount::from_sat(330),
                script_pubkey: ScriptBuf::new(),
            }],
        }
    }

    fn resting() -> RestingOffer {
        let offer = Offer::new(
            QuoteTerms {
                maker: key(1).x_only_public_key().0,
                epoch: 2,
                asset: ASSET.into(),
            },
            RenewTerms {
                striker: key(2).public_key(),
                renew_window: 43_200,
                max_fee: 1_000,
            },
            operator(9),
            Network::Regtest,
        )
        .expect("offer");
        RestingOffer {
            offer,
            asset: AssetId::from_str(ASSET).expect("asset"),
            quote: Quote {
                side: SIDE,
                rate_num: 1,
                rate_den: 100_000,
                floor: 5,
                min_fill: 7,
                expiry: 1_800_000_000,
            },
            message: vec![1; 40],
            signature: schnorr::Signature::from_slice(&[3; 64]).expect("signature"),
            coin: outpoint(4),
            sats: 100_000,
            units: 1_000,
            prev_tx: tx(),
            expires_at: Some(1_700_000_000),
            renewing: true,
        }
    }

    #[test]
    fn offer_and_swap_rows_round_trip() {
        let o = resting();
        let row = offer_row(&o);
        let back = offer_from_row(&row, operator(9), Network::Regtest).expect("offer back");
        assert_eq!(offer_row(&back), row);
        assert!(
            offer_from_row(&row, operator(8), Network::Regtest).is_err(),
            "another operator gives another script"
        );

        let deposit = Deposit::new(
            deposit::Terms {
                receiver: [5; 32],
                user: key(6).x_only_public_key().0,
                taker: key(2).x_only_public_key().0,
                asset: ASSET.into(),
                amount: 1_000,
                nonce: [8; 32],
            },
            operator(9),
            Network::Regtest,
        )
        .expect("deposit");
        let swap = Swap {
            rfq_id: "ab".repeat(32),
            client: "cd".repeat(32),
            state: SwapState::Filling,
            updated_at: 1_700_000_001,
            quote: json!({ "type": "rfq_quote", "to_amount": "1000" }),
            address: deposit.instance.address().encode(),
            script: deposit.instance.script_pubkey(),
            deposit,
            from_amount: 10_830,
            allocation: Allocation {
                offer: 0,
                maker_sats: 10_000,
                units: 1_000,
            },
            offer: o.offer.instance.script_pubkey(),
            carrier: 330,
            valid_until: 1_700_000_030,
            coin: Some(DepositCoin {
                outpoint: outpoint(6),
                sats: 10_830,
                prev_tx: Some(tx()),
            }),
            round_txid: Some(Txid::from_byte_array([7; 32])),
            fill_txid: None,
            reason: None,
        };
        let row = swap_row(&swap);
        let back =
            swap_from_row(&row, &[resting()], operator(9), Network::Regtest).expect("swap back");
        assert_eq!(swap_row(&back), row);
        assert_eq!(back.allocation.offer, 0, "points at its offer");
        let gone = swap_from_row(&row, &[], operator(9), Network::Regtest).expect("swap back");
        assert_eq!(gone.allocation.offer, usize::MAX, "its offer is gone");
    }

    fn row(script: u8) -> OfferRow {
        OfferRow {
            script: vec![script],
            maker: "m".into(),
            epoch: 0,
            asset: "a".into(),
            renew_striker: "s".into(),
            renew_window: 1,
            max_fee: 0,
            rate_num: 1,
            rate_den: 1,
            floor: 0,
            min_fill: 1,
            expiry: 1,
            message: vec![],
            signature: vec![],
            coin: "c".into(),
            sats: 1,
            units: 1,
            prev_tx: vec![],
            expires_at: None,
            renewing: false,
        }
    }

    #[test]
    fn an_empty_state_against_stored_rows_removes_them() {
        let mut w = Written::default();
        w.offers.insert(vec![1], row(1));
        let st = State::default();
        let (c, forget) = diff(&w, &st);
        assert_eq!(c.removed_offers, vec![vec![1u8]]);
        assert!(c.offers.is_empty() && forget.is_empty());
        w.record(c, &forget);
        assert!(w.offers.is_empty());
        let (c, _) = diff(&w, &State::default());
        assert!(c.is_empty(), "nothing left to write");
    }

    #[test]
    fn renewal_rows_round_trip() {
        let key = ScriptBuf::from_bytes(vec![0x51, 0x20, 7]);
        let r = Renewal {
            state: RenewalState::Forfeiting,
            coin: OutPoint::from_str(
                "0000000000000000000000000000000000000000000000000000000000000001:2",
            )
            .expect("outpoint"),
            expires_at: 10,
            deadline: 9,
            intent_id: Some("i".into()),
            fee: Some(0),
            attempts: 2,
            retry_at: 0,
            error: None,
            renewed: None,
        };
        let row = renewal_row(&key, &r);
        let (k, back) = renewal_from_row(&row).expect("parse");
        assert_eq!(k, key);
        assert_eq!(renewal_row(&k, &back), row);

        // In the state: written once, then nothing until it changes.
        let mut st = State::default();
        st.renewals.insert(key.clone(), back);
        let mut w = Written::default();
        let (c, f) = diff(&w, &st);
        assert_eq!(c.renewals.len(), 1);
        w.record(c, &f);
        assert!(diff(&w, &st).0.is_empty());
        if let Some(x) = st.renewals.get_mut(&key) {
            x.state = RenewalState::Renewed;
        }
        let (c, _) = diff(&w, &st);
        assert_eq!(c.renewals.len(), 1);
        assert_eq!(c.renewals[0].state, "renewed");
    }
}
