//! The public event log (docs/api.md §6.1): trades (one per offer per round, from `matched` to
//! `settled` or `failed`) and renewals, on the WebSocket topics `trades` and `offer:<offerId>`.
//!
//! Every event goes to Postgres before anyone sees it: the engine queues it ([`Events::emit`],
//! never blocking, under the state lock), one writer task ([`Striker::write_events`]) appends it
//! and only then publishes it with the cursor the database gave it. So a cursor a client saw is
//! never reused, even across a restart, and a client that reconnects with `since` replays exactly
//! what it missed: the replay and the subscription happen under the same gate the writer publishes
//! under, so no event falls between them or arrives twice.
//!
//! A trade left open by a restart is closed from arkd's indexer on start
//! ([`Striker::close_open_trades`]): settled if the round's transaction spent the offer's coin,
//! failed otherwise.

use crate::ark;
use crate::book::RestingOffer;
use crate::book::SIDE;
use crate::indexer::Query;
use crate::round::lock;
use crate::round::Striker;
use crate::store::EventFilter;
use crate::store::EventRow;
use crate::wire;
use crate::wire::CoinRef;
use crate::wire::Event;
use crate::wire::TradeState;
use bitcoin::hashes::sha256;
use bitcoin::hashes::Hash;
use bitcoin::OutPoint;
use bitcoin::Txid;
use std::str::FromStr;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::sync::watch;

/// The topic of every trade.
pub const TRADES: &str = "trades";
/// The topic of every offer withdrawal (none are emitted yet: Striker has no withdrawals).
pub const WITHDRAWALS: &str = "withdrawals";

/// Most events one replay sends; a client that missed more replays again from the last cursor.
pub const REPLAY_LIMIT: u32 = 10_000;

pub fn offer_topic(offer_id: &str) -> String {
    format!("offer:{offer_id}")
}

/// Failure reasons of a trade (`reason`), stable for clients.
pub mod reason {
    /// A taker of the round did not sign by the deadline; the round is rebuilt without it.
    pub const TAKER_DID_NOT_SIGN: &str = "taker_did_not_sign";
    /// A taker signed something that does not verify; the round is rebuilt without it.
    pub const BAD_SIGNATURE: &str = "bad_signature";
    /// A coin of the round was spent elsewhere; the round is rebuilt without it.
    pub const COIN_SPENT: &str = "coin_spent";
    /// arkd refused or did not finalize the round's transaction.
    pub const ARKD_REFUSED: &str = "arkd_refused";
    /// Striker could not record the round before submitting it; it is rebuilt.
    pub const STORE_UNAVAILABLE: &str = "store_unavailable";
    /// Striker restarted before the round settled.
    pub const RESTARTED: &str = "restarted";
}

/// An event queued for the writer.
struct Pending {
    event: Event,
    row: EventRow,
}

/// The engine's side of the log.
pub struct Events {
    queue: mpsc::UnboundedSender<Pending>,
    receiver: Mutex<Option<mpsc::UnboundedReceiver<Pending>>>,
    /// Held while the writer appends and publishes, and while a subscriber replays and joins.
    pub(crate) gate: tokio::sync::Mutex<()>,
    /// How many events were queued, and how many of them are written (and published).
    queued: Mutex<u64>,
    written: watch::Sender<u64>,
}

impl Default for Events {
    fn default() -> Self {
        let (queue, receiver) = mpsc::unbounded_channel();
        Self {
            queue,
            receiver: Mutex::new(Some(receiver)),
            gate: tokio::sync::Mutex::new(()),
            queued: Mutex::new(0),
            written: watch::channel(0).0,
        }
    }
}

impl Events {
    /// Queues `event` (its cursor is set when written). `internal`: the trade's round transaction
    /// and coins, kept for a restart, not sent.
    fn emit(&self, event: Event, internal: Internal) {
        let (kind, trade_id, state) = match &event {
            Event::Trade(t) => (
                "trade",
                Some(t.trade_id.clone()),
                Some(t.state.as_str().into()),
            ),
            Event::Renewal(_) => ("renewal", None, None),
        };
        let time = match &event {
            Event::Trade(t) => t.time,
            Event::Renewal(r) => r.time,
        };
        let Ok(body) = serde_json::to_string(&event) else {
            return;
        };
        let row = EventRow {
            seq: 0,
            kind: kind.into(),
            offer_id: event.offer_id().into(),
            trade_id,
            state,
            txid: internal.txid.map(|t| t.to_string()),
            old_coin: internal.old_coin.map(|o| o.to_string()),
            new_coin: internal.new_coin.map(|o| o.to_string()),
            time,
            body,
        };
        let mut queued = lock(&self.queued);
        if self.queue.send(Pending { event, row }).is_ok() {
            *queued += 1;
        }
    }

    /// Waits until every event queued so far is written, for at most `timeout`. False if not.
    pub async fn synced(&self, timeout: Duration) -> bool {
        let target = *lock(&self.queued);
        let mut rx = self.written.subscribe();
        tokio::time::timeout(timeout, rx.wait_for(|w| *w >= target))
            .await
            .is_ok_and(|r| r.is_ok())
    }
}

#[derive(Default, Clone, Copy)]
struct Internal {
    txid: Option<Txid>,
    old_coin: Option<OutPoint>,
    new_coin: Option<OutPoint>,
}

/// The topics an event goes to.
pub fn topics(e: &Event) -> Vec<String> {
    match e {
        Event::Trade(t) => vec![TRADES.into(), offer_topic(&t.offer_id)],
        Event::Renewal(r) => vec![offer_topic(&r.offer_id)],
    }
}

fn coin_ref(o: OutPoint) -> CoinRef {
    CoinRef {
        txid: o.txid.to_string(),
        vout: o.vout,
    }
}

/// One offer's trade in one round, as the engine tracks it.
#[derive(Debug, Clone)]
pub struct Trade {
    event: wire::TradeEvent,
    txid: Txid,
    old_coin: OutPoint,
    new_coin: OutPoint,
}

impl Trade {
    /// The offer coin the trade spends.
    pub fn old_coin(&self) -> OutPoint {
        self.old_coin
    }

    /// The trade of `offer` in the round whose transaction is `txid`: it moves the offer from
    /// its coin to output `vout`, holding `sats` and `units`.
    pub fn new(offer: &RestingOffer, txid: Txid, vout: u32, sats: u64, units: u64) -> Self {
        let new_coin = OutPoint::new(txid, vout);
        let mut id = Vec::with_capacity(48);
        id.extend_from_slice(b"striker/trade/v1");
        id.extend_from_slice(txid.as_byte_array());
        id.extend_from_slice(&vout.to_le_bytes());
        let trade_id = hex::encode(&sha256::Hash::hash(&id).as_byte_array()[..16]);
        Self {
            event: wire::TradeEvent {
                cursor: 0,
                time: 0,
                trade_id,
                offer_id: hex::encode(offer.offer.instance.script_pubkey().as_bytes()),
                side: SIDE.function().into(),
                asset_id: offer.asset.to_string(),
                state: TradeState::Matched,
                sats: sats.saturating_sub(offer.sats).to_string(),
                units: offer.units.saturating_sub(units).to_string(),
                quote: wire::TradeQuote {
                    quote_id: hex::encode(sha256::Hash::hash(&offer.message).as_byte_array()),
                    rate: wire::Rate {
                        num: offer.quote.rate_num.to_string(),
                        den: offer.quote.rate_den.to_string(),
                    },
                    expiry: offer.quote.expiry.to_string(),
                },
                remaining: wire::Holdings {
                    sats: sats.to_string(),
                    units: units.to_string(),
                },
                txid: None,
                old_coin: None,
                new_coin: None,
                reason: None,
                message: None,
            },
            txid,
            old_coin: offer.coin,
            new_coin,
        }
    }

    pub fn state(&self) -> TradeState {
        self.event.state
    }

    /// Moves the trade to `state` and queues the event.
    fn report(&mut self, events: &Events, state: TradeState) {
        self.event.state = state;
        self.event.time = ark::now_ms();
        if state == TradeState::Submitted {
            self.event.txid = Some(self.txid.to_string());
            self.event.old_coin = Some(coin_ref(self.old_coin));
            self.event.new_coin = Some(coin_ref(self.new_coin));
        }
        events.emit(
            Event::Trade(Box::new(self.event.clone())),
            Internal {
                txid: Some(self.txid),
                old_coin: Some(self.old_coin),
                new_coin: Some(self.new_coin),
            },
        );
    }
}

impl Striker {
    /// Reports `trades` matched.
    pub(crate) fn trades_matched(&self, trades: &mut [Trade]) {
        for t in trades {
            t.report(&self.events, TradeState::Matched);
        }
    }

    /// Reports `trades` in `state` (`submitted` or `settled`).
    pub(crate) fn trades_reached(&self, trades: &mut [Trade], state: TradeState) {
        for t in trades {
            t.report(&self.events, state);
        }
    }

    /// Reports every trade not settled or failed yet as failed, for `reason`.
    pub(crate) fn trades_failed(&self, trades: &mut [Trade], reason: &str, message: &str) {
        for t in trades
            .iter_mut()
            .filter(|t| matches!(t.state(), TradeState::Matched | TradeState::Submitted))
        {
            t.event.reason = Some(reason.into());
            t.event.message = Some(message.into());
            t.report(&self.events, TradeState::Failed);
        }
    }

    /// Reports an offer's renewal: `old` → `new` in the batch `commitment`, paying `fee`.
    pub(crate) fn renewed(
        &self,
        offer_id: String,
        old: OutPoint,
        new: OutPoint,
        fee: u64,
        commitment: Option<Txid>,
    ) {
        self.events.emit(
            Event::Renewal(wire::RenewalEvent {
                cursor: 0,
                time: ark::now_ms(),
                offer_id,
                old_coin: coin_ref(old),
                new_coin: coin_ref(new),
                fee: fee.to_string(),
                txid: commitment.map(|t| t.to_string()).unwrap_or_default(),
            }),
            Internal::default(),
        );
    }

    /// Writes queued events to Postgres and publishes them, in order, until the process ends.
    /// A database outage holds them back (logged once) until it is over.
    pub async fn write_events(self: Arc<Self>) {
        let Some(mut rx) = lock(&self.events.receiver).take() else {
            return;
        };
        let mut failing = false;
        while let Some(first) = rx.recv().await {
            let mut batch = vec![first];
            while let Ok(p) = rx.try_recv() {
                batch.push(p);
            }
            let rows: Vec<EventRow> = batch.iter().map(|p| p.row.clone()).collect();
            loop {
                let gate = self.events.gate.lock().await;
                match self.persist.store().append_events(&rows).await {
                    Ok(seqs) => {
                        for (p, seq) in batch.iter_mut().zip(seqs) {
                            p.event.set_cursor(seq);
                            self.hub.publish_event(&topics(&p.event), &p.event);
                        }
                        drop(gate);
                        if failing {
                            failing = false;
                            self.log("events: writing again");
                        }
                        let n = batch.len() as u64;
                        self.events.written.send_modify(|w| *w += n);
                        break;
                    }
                    Err(e) => {
                        drop(gate);
                        if !failing {
                            failing = true;
                            self.log(format!("events: cannot write: {e}"));
                        }
                        tokio::time::sleep(Duration::from_secs(1)).await;
                    }
                }
            }
        }
    }

    /// The stored events after `since` that `filter` wants, oldest first. Call under the gate.
    pub async fn replay(&self, since: u64, filter: &EventFilter) -> crate::Result<Vec<Event>> {
        let rows = self
            .persist
            .store()
            .events_since(since, filter, REPLAY_LIMIT)
            .await?;
        let mut out = Vec::with_capacity(rows.len());
        for r in rows {
            match serde_json::from_str::<Event>(&r.body) {
                Ok(mut e) => {
                    e.set_cursor(r.seq);
                    out.push(e);
                }
                Err(e) => self.log(format!("events: cannot read event {}: {e}", r.seq)),
            }
        }
        Ok(out)
    }

    /// Closes the trades a previous run left `matched` or `submitted`: its round settled if its
    /// transaction spent the offer's coin (reported `submitted`, then `settled`), else it failed.
    /// An indexer error leaves them open until the next start.
    pub async fn close_open_trades(&self) -> crate::Result<()> {
        let open = self.persist.store().open_trades().await?;
        if open.is_empty() {
            return Ok(());
        }
        let mut trades = vec![];
        for r in open {
            let (Ok(Event::Trade(event)), Some(txid), Some(old), Some(new)) = (
                serde_json::from_str::<Event>(&r.body),
                r.txid.as_deref().and_then(|t| Txid::from_str(t).ok()),
                r.old_coin
                    .as_deref()
                    .and_then(|o| OutPoint::from_str(o).ok()),
                r.new_coin
                    .as_deref()
                    .and_then(|o| OutPoint::from_str(o).ok()),
            ) else {
                self.log(format!("events: cannot read open trade {}", r.seq));
                continue;
            };
            trades.push(Trade {
                event: *event,
                txid,
                old_coin: old,
                new_coin: new,
            });
        }
        let outpoints: Vec<OutPoint> = trades.iter().map(|t| t.old_coin).collect();
        let coins = self.indexer.vtxos(Query::Outpoints(&outpoints)).await?;
        for mut t in trades {
            let settled = coins
                .iter()
                .any(|c| c.outpoint == t.old_coin && c.is_spent && c.ark_txid == Some(t.txid));
            if settled {
                if t.state() == TradeState::Matched {
                    t.report(&self.events, TradeState::Submitted);
                }
                t.report(&self.events, TradeState::Settled);
            } else {
                self.trades_failed(
                    std::slice::from_mut(&mut t),
                    reason::RESTARTED,
                    "Striker restarted before the round settled",
                );
            }
        }
        Ok(())
    }
}
