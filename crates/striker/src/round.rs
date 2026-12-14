//! Rounds (docs/api.md §5): every `window`, match the open orders against the book, build one
//! Arkade transaction settling all of them, ask each taker to sign it, and submit it to arkd.
//! A taker that refuses, signs wrongly or misses the deadline is dropped and the round rebuilt
//! without it. So is anyone whose coin was spent elsewhere (a double spend): before each build,
//! and when arkd refuses a round, Striker asks the indexer which coins are gone and drops their
//! orders, deposits and offers. Funded Intents deposits (Taker A, [`crate::rfq`]) ride in the same
//! transaction; Striker signs those itself.

use crate::ark;
use crate::book::match_orders;
use crate::book::Allocation;
use crate::book::RestingOffer;
use crate::book::SIDE;
use crate::error::Context;
use crate::indexer::Query;
use crate::order::ValidOrder;
use crate::rfq::reserved_units;
use crate::rfq::Swap;
use crate::rfq::SwapState;
use crate::wire;
use crate::wire::ServerMessage;
use crate::wire::TradeState;
use crate::Result;
use ark_core::asset::packet::add_asset_packet_to_psbt;
use ark_core::asset::packet::AssetGroup;
use ark_core::asset::packet::AssetInput;
use ark_core::asset::packet::AssetOutput;
use ark_core::asset::packet::Packet as AssetPacket;
use ark_core::asset::AssetId;
use ark_core::introspector::packet as introspector_packet;
use ark_core::introspector::packet::IntrospectorEntry;
use ark_core::introspector::prev_tx::set_prev_ark_tx;
use ark_core::send::build_offchain_transactions;
use ark_core::send::sign_ark_transaction;
use ark_core::send::sign_checkpoint_transaction;
use ark_core::send::SendReceiver;
use ark_core::send::VtxoInput;
use ark_core::server::Asset;
use ark_core::server::Info;
use ark_core::ArkAddress;
use bitcoin::key::Keypair;
use bitcoin::key::TweakedPublicKey;
use bitcoin::psbt::Psbt;
use bitcoin::Amount;
use bitcoin::OutPoint;
use bitcoin::ScriptBuf;
use bitcoin::Transaction;
use bitcoin::Txid;
use bitcoin::Witness;
use bitcoin::XOnlyPublicKey;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::HashSet;
use std::str::FromStr;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::time::Duration;
use tokio::sync::mpsc;

/// How often an idle engine looks for work.
const IDLE_POLL: Duration = Duration::from_millis(100);

/// How long a signed round waits for its trades to reach the event log before it gives up.
const STORE_SYNC_TIMEOUT: Duration = Duration::from_secs(5);

/// How often a round arkd accepted is finalized before the indexer decides, and the back-off.
const FINALIZE_ATTEMPTS: u32 = 3;
const FINALIZE_RETRY: Duration = Duration::from_secs(1);

/// How a dropped order's reason starts when its taker signed wrongly (else it did not sign).
const BAD_SIGNATURE: &str = "bad signature";

/// Why a round's trades failed when the round was rebuilt without `dropped`.
fn dropped_reason(dropped: &[(String, String)]) -> (&'static str, String) {
    use crate::events::reason;
    let code = if dropped.iter().any(|(_, w)| w.starts_with(BAD_SIGNATURE)) {
        reason::BAD_SIGNATURE
    } else {
        reason::TAKER_DID_NOT_SIGN
    };
    let message = dropped
        .iter()
        .map(|(id, why)| format!("order {id}: {why}"))
        .collect::<Vec<_>>()
        .join("; ");
    (code, format!("round rebuilt without a taker: {message}"))
}

pub struct Config {
    pub ark_url: String,
    pub fee_sats: u64,
    pub fee_address: ArkAddress,
    /// How long a round collects after its first order or deposit arrives.
    pub window: Duration,
    pub sign_timeout: Duration,
    pub min_order: u64,
    pub renew: crate::renew::RenewConfig,
    /// Test-only: deliberately bad rounds (the harness SUT's `malicious` flag).
    #[cfg(feature = "misbehave")]
    pub misbehave: Option<Box<dyn Misbehave>>,
}

/// Test-only misbehaviour (feature `misbehave`, off by default): a malicious Striker rewriting a
/// round's fills before its transaction is built, and the built round after, so the harness can
/// prove that takers refuse to sign what it builds. Not compiled into a real Striker.
#[cfg(feature = "misbehave")]
pub trait Misbehave: Send + Sync {
    fn fills(&self, fills: Vec<(ValidOrder, Allocation)>) -> Vec<(ValidOrder, Allocation)>;
    fn round(&self, round: Round) -> Result<Round>;
}

/// Striker's state shared by the API and the round engine.
pub struct Striker {
    pub client: ark_grpc::Client,
    pub indexer: crate::indexer::Indexer,
    pub info: Info,
    pub keypair: Keypair,
    pub config: Config,
    pub state: Mutex<State>,
    pub hub: Hub,
    pub replies: mpsc::UnboundedSender<Reply>,
    pub log: Box<dyn Fn(String) + Send + Sync>,
    /// The database the state survives restarts in ([`crate::persist`]).
    pub persist: crate::persist::Persister,
    /// The public event log ([`crate::events`]).
    pub events: crate::events::Events,
}

#[derive(Default)]
pub struct State {
    pub offers: Vec<RestingOffer>,
    pub orders: HashMap<String, OrderEntry>,
    /// Open orders in arrival order.
    pub queue: Vec<String>,
    pub locked: HashSet<OutPoint>,
    /// The pending `sign` message per order, replayed on subscribe.
    pub pending_sign: HashMap<String, String>,
    /// Intents RFQs by `rfq_id`.
    pub swaps: HashMap<String, Swap>,
    /// Scripts of the offers in the round being built, signed or settled: not renewed meanwhile.
    pub round_offers: HashSet<ScriptBuf>,
    /// The latest renewal per offer, by the offer's script.
    pub renewals: HashMap<ScriptBuf, crate::renew::Renewal>,
    /// How long a fresh batch's coins live (seconds), learned from a renewal.
    pub vtxo_lifetime: Option<u64>,
    /// Renewal problems already logged, per coin.
    pub reported: HashSet<(OutPoint, String)>,
}

pub struct OrderEntry {
    pub order: ValidOrder,
    pub expires_ms: u64,
    pub in_round: bool,
}

/// A taker's answer to a `sign` request.
pub enum Reply {
    Signature {
        round_id: String,
        order_id: String,
        ark_tx: String,
        checkpoints: BTreeMap<String, String>,
    },
    Refuse {
        round_id: String,
        order_id: String,
        reason: String,
    },
}

/// WebSocket fan-out by topic (`order:<id>`, `book:btc/<asset>`, and the event topics of
/// [`crate::events`]).
#[derive(Default)]
pub struct Hub {
    subs: Mutex<HashMap<String, Vec<mpsc::UnboundedSender<String>>>>,
}

impl Hub {
    /// Adds `tx` to `topic`'s subscribers, once.
    pub fn subscribe(&self, topic: &str, tx: mpsc::UnboundedSender<String>) {
        let mut subs = lock(&self.subs);
        let list = subs.entry(topic.into()).or_default();
        if !list.iter().any(|s| s.same_channel(&tx)) {
            list.push(tx);
        }
    }

    /// Sends an event to everyone subscribed to any of `topics`, once each.
    pub fn publish_event(&self, topics: &[String], e: &wire::Event) {
        let Ok(text) = serde_json::to_string(e) else {
            return;
        };
        let mut subs = lock(&self.subs);
        let mut sent: Vec<mpsc::UnboundedSender<String>> = vec![];
        for topic in topics {
            if let Some(list) = subs.get_mut(topic) {
                list.retain(|tx| {
                    if sent.iter().any(|s| s.same_channel(tx)) {
                        return true;
                    }
                    let ok = tx.send(text.clone()).is_ok();
                    if ok {
                        sent.push(tx.clone());
                    }
                    ok
                });
            }
        }
    }

    pub fn publish(&self, topic: &str, m: &ServerMessage) {
        let Ok(text) = serde_json::to_string(m) else {
            return;
        };
        if let Some(subs) = lock(&self.subs).get_mut(topic) {
            subs.retain(|tx| tx.send(text.clone()).is_ok());
        }
    }
}

/// Locks a mutex, recovering the data if a panicking thread poisoned it.
pub fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn order_topic(id: &str) -> String {
    format!("order:{id}")
}

pub fn book_topic(asset: &AssetId) -> String {
    format!("book:{}/{asset}", wire::BTC)
}

fn api_error(order_id: &str, code: &str, message: impl Into<String>) -> ServerMessage {
    ServerMessage::Error {
        order_id: Some(order_id.into()),
        error: wire::ApiError {
            code: code.into(),
            message: message.into(),
        },
    }
}

impl Striker {
    pub fn log(&self, line: impl Into<String>) {
        (self.log)(line.into())
    }

    pub fn book(&self, asset: Option<&AssetId>) -> wire::Book {
        let st = lock(&self.state);
        wire::Book {
            offers: st
                .offers
                .iter()
                .filter(|o| !o.renewing && asset.is_none_or(|a| &o.asset == a))
                .map(RestingOffer::wire)
                .collect(),
        }
    }

    /// Ends an order that is not in a round: frees its coins and tells its subscribers.
    fn end_order(&self, st: &mut State, id: &str, m: ServerMessage) {
        if let Some(e) = st.orders.remove(id) {
            for o in e.order.outpoints() {
                st.locked.remove(&o);
            }
        }
        st.queue.retain(|q| q != id);
        st.pending_sign.remove(id);
        self.hub.publish(&order_topic(id), &m);
    }

    /// Cancels an open order (not in a signing round). `Ok(false)`: no such order.
    pub fn cancel(&self, id: &str) -> std::result::Result<bool, &'static str> {
        let mut st = lock(&self.state);
        match st.orders.get(id) {
            None => Ok(false),
            Some(e) if e.in_round => Err("order_in_round"),
            Some(_) => {
                self.end_order(
                    &mut st,
                    id,
                    api_error(id, "cancelled", "cancelled by the taker"),
                );
                Ok(true)
            }
        }
    }

    fn expire(&self) {
        let now = ark::now_ms();
        let mut st = lock(&self.state);
        let due: Vec<String> = st
            .orders
            .iter()
            .filter(|(_, e)| !e.in_round && e.expires_ms <= now)
            .map(|(id, _)| id.clone())
            .collect();
        for id in due {
            self.end_order(
                &mut st,
                &id,
                ServerMessage::Expired {
                    order_id: id.clone(),
                },
            );
        }
    }

    /// Runs rounds forever.
    pub async fn run(self: Arc<Self>, mut replies: mpsc::UnboundedReceiver<Reply>) {
        let mut n = 0u64;
        loop {
            // The window opens with the first order or funded deposit, so everyone who arrives
            // within it settles in the same transaction.
            while !self.has_work() {
                tokio::time::sleep(IDLE_POLL).await;
                self.expire();
            }
            tokio::time::sleep(self.config.window).await;
            self.expire();
            // Rebuild without dropped participants until the round settles or nothing is left to
            // fill. Every rebuild drops at least one, so this ends.
            loop {
                n += 1;
                let round_id = format!("r{n}");
                self.drop_spent(None).await;
                let round = match self.plan(&round_id) {
                    Ok(Some(r)) => r,
                    Ok(None) => break,
                    Err(e) => {
                        self.log(format!("{round_id}: cannot build: {e}"));
                        break;
                    }
                };
                match self.collect(round, &mut replies).await {
                    // The round's txid is on its deposits in the database, and its trades are in
                    // the event log, before arkd sees it, so a restart can tell whether it settled
                    // them. Without the database, the round waits for the next window.
                    Collected::Signed(mut round)
                        if self.flush().await.is_err()
                            || !self.events.synced(STORE_SYNC_TIMEOUT).await =>
                    {
                        self.log(format!(
                            "{round_id}: not submitting: the store is unavailable"
                        ));
                        self.trades_failed(
                            &mut round.trades,
                            crate::events::reason::STORE_UNAVAILABLE,
                            "Striker could not record the round before submitting it",
                        );
                        self.rebuild(&round, &[]);
                        break;
                    }
                    Collected::Signed(mut round) => match self.settle(&mut round).await {
                        Ok(()) => break,
                        Err(e) => {
                            self.log(format!("{round_id}: arkd refused the settlement: {e}"));
                            // A coin spent elsewhere since the round was planned: drop whoever
                            // brought it and rebuild without them. Anything else fails the round.
                            let txid = round.ark_tx.unsigned_tx.compute_txid();
                            if self.drop_spent(Some(txid)).await > 0 {
                                self.trades_failed(
                                    &mut round.trades,
                                    crate::events::reason::COIN_SPENT,
                                    &format!("a coin of the round was spent elsewhere: {e}"),
                                );
                                self.rebuild(&round, &[]);
                                continue;
                            }
                            self.trades_failed(
                                &mut round.trades,
                                crate::events::reason::ARKD_REFUSED,
                                &e.0,
                            );
                            self.fail(&round, &e);
                            break;
                        }
                    },
                    Collected::Dropped { mut round, dropped } => {
                        let (reason, message) = dropped_reason(&dropped);
                        self.trades_failed(&mut round.trades, reason, &message);
                        self.rebuild(&round, &dropped);
                    }
                }
            }
        }
    }

    fn has_work(&self) -> bool {
        let st = lock(&self.state);
        !st.queue.is_empty() || st.swaps.values().any(|s| s.state == SwapState::Funded)
    }

    /// Matches the open orders and builds the round's transaction; marks its orders in round.
    fn plan(&self, round_id: &str) -> Result<Option<Round>> {
        let mut st = lock(&self.state);
        let now_secs = ark::now_ms() / 1000;
        // Funded deposits were priced and reserved at quote time; their maker's quote must still
        // outlive the round.
        let mut deposits = vec![];
        let mut expired = vec![];
        for s in st.swaps.values() {
            let (SwapState::Funded, Some(coin)) = (s.state, &s.coin) else {
                continue;
            };
            let offer = st.offers.get(s.allocation.offer);
            // Its offer's coin is held by a renewal intent: the deposit waits for the batch.
            if offer.is_some_and(|o| o.renewing) {
                continue;
            }
            let live =
                offer.is_some_and(|o| o.quote.expiry > now_secs + crate::book::EXPIRY_MARGIN_SECS);
            if !live {
                expired.push(s.rfq_id.clone());
                continue;
            }
            deposits.push(DepositFill {
                rfq_id: s.rfq_id.clone(),
                deposit: s.deposit.clone(),
                coin: coin.outpoint,
                sats: coin.sats,
                prev_tx: coin.prev_tx.clone(),
                allocation: s.allocation,
                carrier: s.carrier,
                from_amount: s.from_amount,
            });
        }
        for id in expired {
            if let Some(s) = st.swaps.get_mut(&id) {
                s.set(SwapState::Failed, Some("maker quote expired".into()));
            }
        }

        let open: Vec<String> = st.queue.clone();
        // Taker B matches against what the RFQ reservations leave.
        let reserved = reserved_units(
            &st.offers,
            st.swaps.values().map(|s| (s.state, s.allocation)),
        );
        let liquidity: Vec<_> = st
            .offers
            .iter()
            .zip(&reserved)
            .map(|(o, r)| {
                let mut l = o.liquidity();
                // An offer under renewal fills nothing until its batch ends.
                l.units = if o.renewing {
                    0
                } else {
                    l.units.saturating_sub(*r)
                };
                l
            })
            .collect();
        let wants: Vec<_> = open
            .iter()
            .filter_map(|id| st.orders.get(id))
            .map(|e| e.order.want)
            .collect();
        let allocations = match_orders(&liquidity, &wants, now_secs);
        let fills: Vec<(ValidOrder, Allocation)> = open
            .iter()
            .zip(allocations)
            .filter_map(|(id, a)| Some((st.orders.get(id)?.order.clone(), a?)))
            .collect();
        if fills.is_empty() && deposits.is_empty() {
            return Ok(None);
        }
        #[cfg(feature = "misbehave")]
        let fills = match &self.config.misbehave {
            Some(m) => m.fills(fills),
            None => fills,
        };
        let round = build_round(
            round_id,
            &self.info,
            &st.offers,
            fills,
            deposits,
            &self.config.fee_address,
            &self.keypair,
        );
        #[cfg(feature = "misbehave")]
        let round = match &self.config.misbehave {
            Some(m) => round.and_then(|r| m.round(r)),
            None => round,
        };
        let round = match round {
            Ok(r) => r,
            Err(e) => {
                // Do not retry the same orders and deposits forever: end them.
                for id in open {
                    self.end_order(&mut st, &id, api_error(&id, "round_failed", e.0.clone()));
                }
                for s in st.swaps.values_mut() {
                    if s.state == SwapState::Funded {
                        s.set(SwapState::Failed, Some(format!("round failed: {}", e.0)));
                    }
                }
                return Err(e);
            }
        };
        let mut round = round;
        st.round_offers = round
            .makers
            .iter()
            .filter_map(|m| st.offers.get(m.offer))
            .map(|o| o.offer.instance.script_pubkey())
            .collect();
        let txid = round.ark_tx.unsigned_tx.compute_txid();
        round.trades = round
            .makers
            .iter()
            .filter_map(|m| {
                let o = st.offers.get(m.offer)?;
                Some(crate::events::Trade::new(o, txid, m.vout, m.sats, m.units))
            })
            .collect();
        self.trades_matched(&mut round.trades);
        for o in &round.orders {
            if let Some(e) = st.orders.get_mut(&o.order.id) {
                e.in_round = true;
            }
            st.queue.retain(|q| q != &o.order.id);
        }
        for d in &round.deposits {
            if let Some(s) = st.swaps.get_mut(&d.rfq_id) {
                s.round_txid = Some(txid);
                s.set(SwapState::Filling, None);
            }
        }
        Ok(Some(round))
    }

    /// Sends `sign` to every taker of the round and collects their signatures until all signed,
    /// one fails, or the deadline passes.
    async fn collect(
        &self,
        mut round: Round,
        replies: &mut mpsc::UnboundedReceiver<Reply>,
    ) -> Collected {
        if round.orders.is_empty() {
            // Only deposits: Striker signed them already.
            return Collected::Signed(round);
        }
        let deadline_ms = ark::now_ms() + self.config.sign_timeout.as_millis() as u64;
        {
            let mut st = lock(&self.state);
            for o in &round.orders {
                let m = ServerMessage::Sign {
                    round_id: round.id.clone(),
                    order_id: o.order.id.clone(),
                    ark_tx: round.ark_tx.to_string(),
                    checkpoints: o
                        .inputs
                        .iter()
                        .map(|&i| (i.to_string(), round.checkpoints[i].to_string()))
                        .collect(),
                    fill: wire::Fill {
                        sold: o.order.want.sats.to_string(),
                        received: o.allocation.units.to_string(),
                        fee: o.order.want.fee.to_string(),
                        makers: vec![o.maker.clone()],
                    },
                    deadline: deadline_ms,
                };
                if let Ok(text) = serde_json::to_string(&m) {
                    st.pending_sign.insert(o.order.id.clone(), text);
                }
                self.hub.publish(&order_topic(&o.order.id), &m);
            }
        }
        let mut signed: HashSet<String> = HashSet::new();
        let deadline = tokio::time::Instant::now() + self.config.sign_timeout;
        while signed.len() < round.orders.len() {
            let reply = tokio::select! {
                r = replies.recv() => r,
                _ = tokio::time::sleep_until(deadline) => None,
            };
            let Some(reply) = reply else { break };
            match reply {
                Reply::Refuse {
                    round_id,
                    order_id,
                    reason,
                } if round_id == round.id && round.has(&order_id) => {
                    // Advisory only: a refusal is not authenticated (anyone may claim to be the
                    // taker), so it must not drop an order. One that does not sign is dropped at
                    // the deadline.
                    self.log(format!("{round_id}: {order_id} refused: {reason}"));
                }
                Reply::Signature {
                    round_id,
                    order_id,
                    ark_tx,
                    checkpoints,
                } if round_id == round.id && round.has(&order_id) => {
                    if signed.contains(&order_id) {
                        continue;
                    }
                    match round.apply_signature(&order_id, &ark_tx, &checkpoints) {
                        Ok(()) => {
                            signed.insert(order_id);
                        }
                        Err(e) => {
                            self.log(format!("{round_id}: {order_id} signed wrongly: {e}"));
                            return Collected::Dropped {
                                round,
                                dropped: vec![(order_id, format!("bad signature: {e}"))],
                            };
                        }
                    }
                }
                Reply::Signature { .. } | Reply::Refuse { .. } => {} /* a stale round or an order
                                                                      * not in it */
            }
        }
        if signed.len() == round.orders.len() {
            return Collected::Signed(round);
        }
        let dropped = round
            .orders
            .iter()
            .filter(|o| !signed.contains(&o.order.id))
            .map(|o| {
                (
                    o.order.id.clone(),
                    "did not sign before the deadline".to_string(),
                )
            })
            .collect();
        Collected::Dropped { round, dropped }
    }

    /// Ends the dropped orders; the others go back to the front of the queue for the rebuild.
    fn rebuild(&self, round: &Round, dropped: &[(String, String)]) {
        let mut st = lock(&self.state);
        st.round_offers.clear();
        for (id, why) in dropped {
            self.log(format!("{}: dropping {id}: {why}", round.id));
            self.end_order(&mut st, id, api_error(id, "dropped", why.clone()));
        }
        let mut back = vec![];
        for o in &round.orders {
            let id = &o.order.id;
            st.pending_sign.remove(id);
            if let Some(e) = st.orders.get_mut(id) {
                e.in_round = false;
                back.push(id.clone());
                self.hub.publish(
                    &order_topic(id),
                    &ServerMessage::Rebuilt {
                        round_id: round.id.clone(),
                    },
                );
            }
        }
        back.append(&mut st.queue);
        st.queue = back;
        for d in &round.deposits {
            // Not one that failed meanwhile (its coin was spent elsewhere).
            if let Some(s) = st
                .swaps
                .get_mut(&d.rfq_id)
                .filter(|s| s.state == SwapState::Filling)
            {
                s.set(SwapState::Funded, None);
            }
        }
    }

    /// Drops every participant whose coin arkd's indexer reports spent (or swept, or unrolled)
    /// by anything but `ours`, the round just submitted: orders end with `coin_spent`, deposits
    /// fail, offers leave the book (and the quotes reserved on them fail). Returns how many were
    /// dropped. An indexer error drops nobody.
    async fn drop_spent(&self, ours: Option<Txid>) -> usize {
        let outpoints: Vec<OutPoint> = {
            let st = lock(&self.state);
            st.orders
                .values()
                .flat_map(|e| e.order.outpoints())
                .chain(
                    st.swaps
                        .values()
                        .filter(|s| matches!(s.state, SwapState::Funded | SwapState::Filling))
                        .filter_map(|s| s.coin.as_ref().map(|c| c.outpoint)),
                )
                // A renewal spends its offer's coin itself; it settles the offer's fate.
                .chain(st.offers.iter().filter(|o| !o.renewing).map(|o| o.coin))
                .collect()
        };
        if outpoints.is_empty() {
            return 0;
        }
        let coins = match self.indexer.vtxos(Query::Outpoints(&outpoints)).await {
            Ok(c) => c,
            Err(e) => {
                self.log(format!("checking coins: {e}"));
                return 0;
            }
        };
        let gone: HashSet<OutPoint> = coins
            .iter()
            .filter(|c| c.is_spent || c.is_swept || c.is_unrolled)
            .filter(|c| ours.is_none() || c.ark_txid != ours)
            .map(|c| c.outpoint)
            .collect();
        if gone.is_empty() {
            return 0;
        }
        let mut st = lock(&self.state);
        let mut dropped = 0;
        let orders: Vec<String> = st
            .orders
            .iter()
            .filter(|(_, e)| e.order.outpoints().iter().any(|o| gone.contains(o)))
            .map(|(id, _)| id.clone())
            .collect();
        for id in orders {
            self.log(format!("dropping {id}: its coin was spent elsewhere"));
            self.end_order(
                &mut st,
                &id,
                api_error(&id, "coin_spent", "a coin of the order was spent elsewhere"),
            );
            dropped += 1;
        }
        for s in st.swaps.values_mut() {
            let spent = s.coin.as_ref().is_some_and(|c| gone.contains(&c.outpoint));
            if spent && matches!(s.state, SwapState::Funded | SwapState::Filling) {
                self.log(format!("rfq {}: deposit spent elsewhere", &s.rfq_id[..8]));
                s.set(SwapState::Failed, Some("deposit spent elsewhere".into()));
                dropped += 1;
            }
        }
        // Highest index first: removing an offer shifts the ones after it.
        let offers: Vec<usize> = (0..st.offers.len())
            .rev()
            .filter(|&i| !st.offers[i].renewing && gone.contains(&st.offers[i].coin))
            .collect();
        for i in offers {
            self.remove_offer(&mut st, i);
            dropped += 1;
        }
        dropped
    }

    /// Takes offer `i` off the book: its coin is gone. Quotes and deposits priced against it fail;
    /// other swaps' allocations follow the shifted indexes.
    pub(crate) fn remove_offer(&self, st: &mut State, i: usize) {
        let offer = st.offers.remove(i);
        self.log(format!(
            "offer of maker {} spent elsewhere ({}): off the book",
            offer.offer.quote_terms.maker, offer.coin
        ));
        for s in st.swaps.values_mut() {
            match s.allocation.offer.cmp(&i) {
                std::cmp::Ordering::Less => {}
                std::cmp::Ordering::Equal => {
                    if s.state.reserves() {
                        s.set(
                            SwapState::Failed,
                            Some("the maker's offer was spent elsewhere".into()),
                        );
                    }
                }
                // `usize::MAX`: an offer already gone (crate::persist).
                std::cmp::Ordering::Greater => {
                    if s.allocation.offer != usize::MAX {
                        s.allocation.offer -= 1;
                    }
                }
            }
        }
        self.publish_book(&st.offers, &offer.asset);
    }

    /// Submits the fully signed round to arkd and, once it settled, updates the book. On a
    /// refusal nothing changes: the caller decides whether to rebuild or [`Self::fail`].
    async fn settle(&self, round: &mut Round) -> Result<()> {
        let prev_tx = round.ark_tx.unsigned_tx.clone();
        let submitted = ark::submit(
            &self.client,
            round.ark_tx.clone(),
            round.checkpoints.clone(),
        )
        .await?;
        self.trades_reached(&mut round.trades, TradeState::Submitted);
        let txid = self.finalize(round, submitted).await?;
        self.trades_reached(&mut round.trades, TradeState::Settled);
        let mut st = lock(&self.state);
        st.round_offers.clear();
        self.log(format!(
            "{}: settled {} order(s) and {} deposit(s) in {txid}",
            round.id,
            round.orders.len(),
            round.deposits.len()
        ));
        for d in &round.deposits {
            if let Some(s) = st.swaps.get_mut(&d.rfq_id) {
                s.fill_txid = Some(txid.to_string());
                s.set(SwapState::Settled, None);
            }
        }
        let mut assets = HashSet::new();
        for m in &round.makers {
            if let Some(o) = st.offers.get_mut(m.offer) {
                o.coin = OutPoint::new(txid, m.vout);
                o.sats = m.sats;
                o.units = m.units;
                o.prev_tx = prev_tx.clone();
                // The change inherits its inputs' earliest expiry: looked up again.
                o.expires_at = None;
                assets.insert(o.asset);
            }
        }
        for o in &round.orders {
            self.end_order(
                &mut st,
                &o.order.id,
                ServerMessage::Settled {
                    order_id: o.order.id.clone(),
                    ark_txid: txid.to_string(),
                },
            );
        }
        for a in assets {
            self.publish_book(&st.offers, &a);
        }
        Ok(())
    }

    /// Finalizes a round arkd accepted. arkd has spent the round's coins once it accepted it, so a
    /// failed finalize is retried and, if it keeps failing, the round counts as settled when the
    /// indexer shows every offer coin spent by its transaction; only otherwise is it refused.
    async fn finalize(&self, round: &Round, submitted: ark::Submitted) -> Result<Txid> {
        let txid = round.ark_tx.unsigned_tx.compute_txid();
        let mut last = None;
        for attempt in 0..FINALIZE_ATTEMPTS {
            if attempt > 0 {
                tokio::time::sleep(FINALIZE_RETRY * attempt).await;
            }
            match ark::finalize(&self.client, submitted.clone()).await {
                Ok(t) => return Ok(t),
                Err(e) => {
                    self.log(format!("{}: arkd finalizeTx failed: {e}", round.id));
                    last = Some(e);
                }
            }
        }
        let e = last.unwrap_or_else(|| crate::Error::msg("arkd finalizeTx failed"));
        let coins: Vec<OutPoint> = round.trades.iter().map(|t| t.old_coin()).collect();
        if coins.is_empty() {
            return Err(e);
        }
        let found = match self.indexer.vtxos(Query::Outpoints(&coins)).await {
            Ok(found) => found,
            Err(ie) => {
                self.log(format!(
                    "{}: indexer after a failed finalize: {ie}",
                    round.id
                ));
                return Err(e);
            }
        };
        let spent_by_round = coins.iter().all(|c| {
            found
                .iter()
                .any(|v| v.outpoint == *c && v.is_spent && v.ark_txid == Some(txid))
        });
        if spent_by_round {
            self.log(format!(
                "{}: finalize failed, but the indexer shows {txid} spent the offers' coins",
                round.id
            ));
            return Ok(txid);
        }
        Err(e)
    }

    /// Ends a round arkd refused for a reason other than a spent coin: its orders end and its
    /// deposits fail (the clients reclaim them).
    fn fail(&self, round: &Round, e: &crate::Error) {
        let mut st = lock(&self.state);
        st.round_offers.clear();
        for d in &round.deposits {
            if let Some(s) = st.swaps.get_mut(&d.rfq_id) {
                s.set(
                    SwapState::Failed,
                    Some(format!("settlement failed: {}", e.0)),
                );
            }
        }
        for o in &round.orders {
            self.end_order(
                &mut st,
                &o.order.id,
                api_error(&o.order.id, "settlement_failed", e.0.clone()),
            );
        }
    }
}

enum Collected {
    Signed(Round),
    Dropped {
        round: Round,
        dropped: Vec<(String, String)>,
    },
}

/// One round's transaction and who is in it.
pub struct Round {
    pub id: String,
    pub ark_tx: Psbt,
    pub checkpoints: Vec<Psbt>,
    pub orders: Vec<RoundOrder>,
    pub deposits: Vec<RoundDeposit>,
    pub makers: Vec<MakerLeg>,
    /// One trade per maker leg, reported on the event topics ([`crate::events`]).
    pub trades: Vec<crate::events::Trade>,
}

/// A funded Intents deposit to settle in a round, as priced at quote time.
pub struct DepositFill {
    pub rfq_id: String,
    pub deposit: striker_contracts::deposit::Deposit,
    pub coin: OutPoint,
    pub sats: u64,
    pub prev_tx: Option<Transaction>,
    pub allocation: Allocation,
    /// Sats on the client's payout output, before any excess.
    pub carrier: u64,
    /// The quoted deposit; `sats` above it is the client's and goes back on the payout.
    pub from_amount: u64,
}

impl DepositFill {
    /// Sats on the client's payout: the carrier plus whatever the deposit paid over the quote.
    /// Striker's fee and the maker's sats come out of the quoted amount only.
    pub fn payout_sats(&self) -> u64 {
        self.carrier
            .saturating_add(self.sats.saturating_sub(self.from_amount))
    }
}

/// A deposit in the round: spent at input `vin`, the client paid at output `vin`.
pub struct RoundDeposit {
    pub rfq_id: String,
    pub vin: usize,
    pub allocation: Allocation,
}

pub struct RoundOrder {
    pub order: ValidOrder,
    pub allocation: Allocation,
    /// Ark tx input indexes of the order's coins.
    pub inputs: Vec<usize>,
    /// Key of the maker that fills it.
    pub maker: String,
}

/// A maker's offer in the round: spent at input `vout`, its change at output `vout`.
pub struct MakerLeg {
    pub offer: usize,
    pub vout: u32,
    pub sats: u64,
    pub units: u64,
}

impl Round {
    fn has(&self, order_id: &str) -> bool {
        self.orders.iter().any(|o| o.order.id == order_id)
    }

    /// Checks a taker's signed ark tx and checkpoints and merges its signatures. All or nothing.
    fn apply_signature(
        &mut self,
        order_id: &str,
        ark_tx: &str,
        checkpoints: &BTreeMap<String, String>,
    ) -> Result<()> {
        let o = self
            .orders
            .iter()
            .find(|o| o.order.id == order_id)
            .context("order not in round")?;
        let theirs = Psbt::from_str(ark_tx).context("arkTx")?;
        let mut ark = self.ark_tx.clone();
        let mut cps: Vec<(usize, Psbt)> = vec![];
        for &i in &o.inputs {
            ark::take_signature(&mut ark, &theirs, i, &o.order.key)?;
            let cp = checkpoints
                .get(&i.to_string())
                .context(format!("no checkpoint for input {i}"))?;
            let cp = Psbt::from_str(cp).context("checkpoint")?;
            let mut ours = self.checkpoints[i].clone();
            ark::take_signature(&mut ours, &cp, 0, &o.order.key)
                .context(format!("checkpoint {i}"))?;
            cps.push((i, ours));
        }
        self.ark_tx = ark;
        for (i, cp) in cps {
            self.checkpoints[i] = cp;
        }
        Ok(())
    }
}

/// Adds `amount` of `asset` to a list of assets.
fn add_asset(list: &mut Vec<Asset>, asset_id: AssetId, amount: u64) {
    if amount == 0 {
        return;
    }
    match list.iter_mut().find(|a| a.asset_id == asset_id) {
        Some(a) => a.amount += amount,
        None => list.push(Asset { asset_id, amount }),
    }
}

/// Builds the round's transaction. Inputs: the maker offers, then the Intents deposits, then each
/// order's coins. Outputs: each maker's change and each deposit's payout at its input's index
/// (both covenants pair them so), then each order's payout and change, and Striker's fee as the
/// transaction's change; then the asset and introspector packets and the anchor. Striker signs
/// the deposits (it is their `taker`); arkd co-signs offers and deposits.
pub fn build_round(
    id: &str,
    info: &Info,
    offers: &[RestingOffer],
    fills: Vec<(ValidOrder, Allocation)>,
    deposits: Vec<DepositFill>,
    fee_address: &ArkAddress,
    striker: &Keypair,
) -> Result<Round> {
    let allocations: Vec<Allocation> = fills
        .iter()
        .map(|(_, a)| *a)
        .chain(deposits.iter().map(|d| d.allocation))
        .collect();
    let mut used: Vec<usize> = allocations.iter().map(|a| a.offer).collect();
    used.sort();
    used.dedup();

    let mut inputs: Vec<VtxoInput> = vec![];
    let mut receivers: Vec<SendReceiver> = vec![];
    let mut makers = vec![];
    for (vin, &o) in used.iter().enumerate() {
        let offer = offers.get(o).context("allocation to an unknown offer")?;
        let (paid, sold) = allocations
            .iter()
            .filter(|a| a.offer == o)
            .fold((0u64, 0u64), |(p, s), a| (p + a.maker_sats, s + a.units));
        let sats = offer.sats + paid;
        let units = offer.units.checked_sub(sold).context("offer oversold")?;
        inputs.push(offer.input()?);
        let mut assets = vec![];
        add_asset(&mut assets, offer.asset, units);
        receivers.push(SendReceiver {
            address: offer.offer.instance.address(),
            amount: Amount::from_sat(sats),
            assets,
        });
        makers.push(MakerLeg {
            offer: o,
            vout: u32::try_from(vin).context("too many inputs")?,
            sats,
            units,
        });
    }

    let server = info.signer_pk.x_only_public_key().0;
    let mut round_deposits = vec![];
    for d in &deposits {
        let vin = inputs.len();
        let (script, control) = d
            .deposit
            .instance
            .leaf("fulfill")
            .context("deposit fulfill leaf")?;
        inputs.push(VtxoInput::new(
            script,
            None,
            control,
            d.deposit
                .instance
                .leaves
                .iter()
                .map(|(_, s)| s.clone())
                .collect(),
            d.deposit.instance.script_pubkey(),
            Amount::from_sat(d.sats),
            d.coin,
            vec![],
        ));
        let receiver =
            XOnlyPublicKey::from_slice(&d.deposit.terms.receiver).context("deposit receiver")?;
        let asset = AssetId::from_str(&d.deposit.terms.asset).context("deposit asset")?;
        receivers.push(SendReceiver {
            address: ArkAddress::new(
                info.network,
                server,
                TweakedPublicKey::dangerous_assume_tweaked(receiver),
            ),
            amount: Amount::from_sat(d.payout_sats()),
            assets: vec![Asset {
                asset_id: asset,
                amount: d.allocation.units,
            }],
        });
        round_deposits.push(RoundDeposit {
            rfq_id: d.rfq_id.clone(),
            vin,
            allocation: d.allocation,
        });
    }

    let dust = info.dust.to_sat();
    let mut orders = vec![];
    for (order, allocation) in fills {
        let first = inputs.len();
        inputs.extend(order.coins.iter().map(|c| c.input.clone()));
        let back = order
            .total_sats()
            .checked_sub(order.want.sats)
            .context("coins below the amount")?;
        let mut returned = vec![];
        for c in &order.coins {
            for a in &c.assets {
                add_asset(&mut returned, a.asset_id, a.amount);
            }
        }
        if order.payout == order.change {
            add_asset(&mut returned, order.asset, allocation.units);
            receivers.push(SendReceiver {
                address: order.payout,
                amount: Amount::from_sat(back),
                assets: returned,
            });
        } else {
            receivers.push(SendReceiver {
                address: order.payout,
                amount: Amount::from_sat(dust),
                assets: vec![Asset {
                    asset_id: order.asset,
                    amount: allocation.units,
                }],
            });
            receivers.push(SendReceiver {
                address: order.change,
                amount: Amount::from_sat(back - dust),
                assets: returned,
            });
        }
        let maker = offers
            .get(allocation.offer)
            .map(|o| o.offer.quote_terms.maker.to_string())
            .unwrap_or_default();
        orders.push(RoundOrder {
            inputs: (first..first + order.coins.len()).collect(),
            order,
            allocation,
            maker,
        });
    }

    // The fee is what is left over: build_offchain_transactions pays it to the "change" address.
    let mut built = build_offchain_transactions(&receivers, fee_address, &inputs, info)
        .context("build round tx")?;

    let mut groups: Vec<AssetGroup> = vec![];
    let mut group = |id: AssetId| -> usize {
        match groups.iter().position(|g| g.asset_id == Some(id)) {
            Some(i) => i,
            None => {
                groups.push(AssetGroup {
                    asset_id: Some(id),
                    control_asset: None,
                    metadata: None,
                    inputs: vec![],
                    outputs: vec![],
                });
                groups.len() - 1
            }
        }
    };
    let mut asset_ins = vec![];
    for (vin, input) in inputs.iter().enumerate() {
        for a in input.assets() {
            asset_ins.push((group(a.asset_id), vin, a.amount));
        }
    }
    let mut asset_outs = vec![];
    for (vout, r) in receivers.iter().enumerate() {
        for a in &r.assets {
            asset_outs.push((group(a.asset_id), vout, a.amount));
        }
    }
    for (g, vin, amount) in asset_ins {
        groups[g].inputs.push(AssetInput {
            input_index: u16::try_from(vin).context("input index")?,
            amount,
            intent_txid: None,
        });
    }
    for (g, vout, amount) in asset_outs {
        groups[g].outputs.push(AssetOutput {
            output_index: u16::try_from(vout).context("output index")?,
            amount,
        });
    }
    if !groups.is_empty() {
        add_asset_packet_to_psbt(&mut built.ark_tx, &AssetPacket { groups })
            .context("asset packet")?;
    }

    let mut entries = vec![];
    for m in &makers {
        let offer = &offers[m.offer];
        let witness = offer
            .offer
            .fill_witness(SIDE, &offer.message, &offer.signature)
            .context("fill witness")?;
        entries.push(IntrospectorEntry {
            vin: u16::try_from(m.vout).context("input index")?,
            script: offer.offer.fill_script(SIDE).clone(),
            witness: Witness::from_slice(&witness),
        });
        set_prev_ark_tx(&mut built.ark_tx, m.vout as usize, &offer.prev_tx)
            .context("prev ark tx")?;
    }
    for (d, rd) in deposits.iter().zip(&round_deposits) {
        entries.push(IntrospectorEntry {
            vin: u16::try_from(rd.vin).context("input index")?,
            script: d.deposit.fulfill_script().clone(),
            witness: Witness::new(),
        });
        if let Some(prev) = &d.prev_tx {
            set_prev_ark_tx(&mut built.ark_tx, rd.vin, prev).context("prev ark tx")?;
        }
    }
    introspector_packet::add_packet_to_psbt(
        &mut built.ark_tx,
        &introspector_packet::Packet { entries },
    )
    .context("introspector packet")?;
    for o in &orders {
        for (&vin, c) in o.inputs.iter().zip(&o.order.coins) {
            if let Some(prev) = &c.prev_tx {
                set_prev_ark_tx(&mut built.ark_tx, vin, prev).context("prev ark tx")?;
            }
        }
    }

    // Last: the signatures commit to every output, the packets included.
    for d in &round_deposits {
        sign_ark_transaction(ark::signer(striker), &mut built.ark_tx, d.vin)
            .context("sign deposit")?;
        let checkpoint = built
            .checkpoint_txs
            .get_mut(d.vin)
            .context("deposit checkpoint")?;
        sign_checkpoint_transaction(ark::signer(striker), checkpoint)
            .context("sign deposit checkpoint")?;
    }

    Ok(Round {
        id: id.into(),
        ark_tx: built.ark_tx,
        checkpoints: built.checkpoint_txs,
        orders,
        deposits: round_deposits,
        makers,
        trades: vec![],
    })
}
