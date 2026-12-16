//! Striker as an Arkade Intents solver (Taker A): the directed RFQ protocol of
//! `arkade-os/intent-solver` (`docs/rfq-protocol.md`) over Nostr.
//!
//! ```text
//! client ──rfq_request (kind 24859, NIP-44)──▶ Striker   priced from the makers' signed quotes
//! client ◀──rfq_quote── deposit address: asset-swap-directed-nonce-v2 with taker = Striker
//! client funds the deposit (funding is acceptance; there is no accept message)
//! Striker sees it ─▶ the next round spends it through `fulfill` (Striker signs, arkd co-signs)
//!                    and pays the client at the same index, next to Taker B's orders
//! client ──rfq_status_request──▶ Striker ──rfq_status (settled + fill_txid, or failed)──▶ client
//! ```
//!
//! Serves `arkade:BTC->arkade:<asset>` (the client pays sats, receives a maker's asset), both
//! amount sides. A quote reserves the maker's units until `valid_until`; a deposit arkd created
//! after `valid_until` is never filled (the client reclaims it through `cancel`).
//!
//! The client's payout always carries arkd's dust (the carrier), priced into the quote. A request
//! may name that carrier in `profile.carrier` (intent-solver#421); Striker serves only
//! `mode: "purchase"` (the solver fronts the dust and prices it in) and echoes it in the quote.
//! `recycle` / `recycle_receiver` need an Arkade Taxi and are refused.

use crate::ark;
use crate::book::price_rfq;
use crate::book::Allocation;
use crate::book::RestingOffer;
use crate::book::RfqAmount;
use crate::error::Context;
use crate::indexer::Query;
use crate::nostr::nip44;
use crate::nostr::Event;
use crate::nostr::Relays;
use crate::round::lock;
use crate::round::Striker;
use crate::Result;
use bitcoin::OutPoint;
use bitcoin::ScriptBuf;
use bitcoin::Transaction;
use bitcoin::Txid;
use bitcoin::XOnlyPublicKey;
use serde_json::json;
use serde_json::Value;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;
use striker_contracts::deposit;
use striker_contracts::deposit::Deposit;
use striker_contracts::Operator;
use tokio::sync::mpsc;

pub const RFQ_DIRECTED_KIND: u32 = 24859;
/// How long a quote stands (seconds).
const VALIDITY_SECS: u64 = 30;
/// Ark Labs' client funds a quote that echoes a carrier only until 30 s before it expires
/// (`@arkade-os/swap` `quoteArkadeAsset`), so such a quote stands this much longer: the client
/// gets the same funding window as without a carrier.
const CARRIER_MARGIN_SECS: u64 = 30;
/// Events older than this are replays (relays hand stored events to new subscribers); newer than
/// this ahead of our clock are refused too.
const MAX_SKEW_SECS: u64 = 30;
/// Ids remembered to drop the copy every other relay delivers.
const SEEN_CAPACITY: usize = 10_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SwapState {
    Quoted,
    Funded,
    Filling,
    Settled,
    Failed,
}

impl SwapState {
    pub fn as_str(self) -> &'static str {
        match self {
            SwapState::Quoted => "quoted",
            SwapState::Funded => "funded",
            SwapState::Filling => "filling",
            SwapState::Settled => "settled",
            SwapState::Failed => "failed",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        [
            SwapState::Quoted,
            SwapState::Funded,
            SwapState::Filling,
            SwapState::Settled,
            SwapState::Failed,
        ]
        .into_iter()
        .find(|x| x.as_str() == s)
    }

    /// Holds the maker's units: a live quote, or a deposit not yet settled.
    pub fn reserves(self) -> bool {
        matches!(
            self,
            SwapState::Quoted | SwapState::Funded | SwapState::Filling
        )
    }
}

/// The client's funded deposit.
#[derive(Debug, Clone)]
pub struct DepositCoin {
    pub outpoint: OutPoint,
    pub sats: u64,
    pub prev_tx: Option<Transaction>,
}

/// One RFQ from quote to settlement.
#[derive(Debug, Clone)]
pub struct Swap {
    pub rfq_id: String,
    /// The client's Nostr key (hex): only it may ask for the status.
    pub client: String,
    pub state: SwapState,
    pub updated_at: u64,
    pub quote: Value,
    pub deposit: Deposit,
    pub address: String,
    pub script: ScriptBuf,
    pub from_amount: u64,
    pub allocation: Allocation,
    /// The script of the offer `allocation` points at: what the database records, since the index
    /// moves as offers come and go.
    pub offer: ScriptBuf,
    pub carrier: u64,
    pub valid_until: u64,
    pub coin: Option<DepositCoin>,
    /// The round transaction the deposit was last put in (recorded before it is submitted).
    pub round_txid: Option<Txid>,
    pub fill_txid: Option<String>,
    pub reason: Option<String>,
}

impl Swap {
    pub fn set(&mut self, state: SwapState, reason: Option<String>) {
        self.state = state;
        self.reason = reason;
        self.updated_at = now_secs();
    }

    fn status(&self) -> Value {
        let mut profile = json!({ "offer_address": self.address });
        if let Some(t) = &self.fill_txid {
            profile["fill_txid"] = json!(t);
        }
        if let Some(r) = &self.reason {
            profile["failure_reason"] = json!(r);
        }
        json!({
            "v": 1,
            "type": "rfq_status",
            "rfq_id": self.rfq_id,
            "state": self.state.as_str(),
            "updated_at": self.updated_at,
            "profile": profile,
        })
    }
}

fn now_secs() -> u64 {
    ark::now_ms() / 1000
}

fn refusal(rfq_id: Option<&str>, reason: &str, extra: Value) -> Value {
    let mut m = json!({ "v": 1, "type": "rfq_refusal", "reason": reason });
    if let Some(id) = rfq_id {
        m["rfq_id"] = json!(id);
    }
    if let (Some(m), Some(extra)) = (m.as_object_mut(), extra.as_object()) {
        m.extend(extra.clone());
    }
    m
}

fn is_hex(s: &str, len: usize) -> bool {
    s.len() == len && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn decimal(s: &str) -> Option<u64> {
    let canonical =
        s == "0" || (!s.is_empty() && !s.starts_with('0') && s.bytes().all(|b| b.is_ascii_digit()));
    canonical.then(|| s.parse().ok()).flatten()
}

/// Units each offer can still sell to a new quote: its own units less every live reservation.
pub fn reserved_units(
    offers: &[RestingOffer],
    swaps: impl Iterator<Item = (SwapState, Allocation)>,
) -> Vec<u64> {
    let mut reserved = vec![0u64; offers.len()];
    for (state, a) in swaps {
        if state.reserves() {
            if let Some(r) = reserved.get_mut(a.offer) {
                *r = r.saturating_add(a.units);
            }
        }
    }
    reserved
}

impl Striker {
    /// Answers an `rfq_request` with a quote or a refusal.
    fn on_request(&self, client: &str, r: &Value) -> Value {
        let Some(rfq_id) = r["rfq_id"].as_str().filter(|id| is_hex(id, 64)) else {
            return refusal(None, "unsupported_payload", json!({}));
        };
        let refuse = |reason: &str, extra: Value| refusal(Some(rfq_id), reason, extra);
        let mut st = lock(&self.state);
        if let Some(existing) = st.swaps.get(rfq_id) {
            // A repeated request gets the same quote; anyone else's is a conflict.
            if existing.client == client && existing.state == SwapState::Quoted {
                return existing.quote.clone();
            }
            return refuse("quote_conflict", json!({}));
        }
        let pair = r["pair"].as_str().unwrap_or_default();
        let Some(asset) = pair.strip_prefix("arkade:BTC->arkade:") else {
            return refuse("unsupported_pair", json!({}));
        };
        let offers: Vec<usize> = (0..st.offers.len())
            .filter(|&i| st.offers[i].offer.quote_terms.asset == asset)
            .collect();
        if offers.is_empty() {
            return refuse("unsupported_pair", json!({}));
        }
        let served = r["contract_versions"]
            .as_array()
            .is_some_and(|v| v.iter().any(|v| v.as_str() == Some(deposit::VERSION)));
        if !served {
            return refuse(
                "unsupported_payload",
                json!({ "error_code": "contract_version_unsupported" }),
            );
        }
        let profile = &r["profile"];
        let receiver = profile["maker_pk_script"]
            .as_str()
            .and_then(|s| s.strip_prefix("5120"))
            .filter(|p| is_hex(p, 64))
            .and_then(|p| XOnlyPublicKey::from_str(p).ok());
        let user = profile["maker_public_key"]
            .as_str()
            .filter(|p| is_hex(p, 64))
            .and_then(|p| XOnlyPublicKey::from_str(p).ok());
        let (Some(receiver), Some(user)) = (receiver, user) else {
            return refuse("unsupported_payload", json!({}));
        };
        let amount = r["amount"].as_str().and_then(decimal).filter(|a| *a > 0);
        let amount = match (r["amount_side"].as_str(), amount) {
            (Some("from"), Some(a)) => RfqAmount::From(a),
            (Some("to"), Some(a)) => RfqAmount::To(a),
            _ => {
                return refuse(
                    "unsupported_payload",
                    json!({ "error_code": "invalid_amount" }),
                )
            }
        };

        // `profile.carrier` absent: the carrier is still paid and priced, just not echoed.
        let purchase = match profile.get("carrier") {
            None => false,
            Some(c) if *c == json!({ "mode": "purchase" }) => true,
            Some(_) => return refuse("unsupported_payload", json!({ "field": "profile.carrier" })),
        };

        let valid_until =
            now_secs() + VALIDITY_SECS + if purchase { CARRIER_MARGIN_SECS } else { 0 };
        let carrier = self.info.dust.to_sat();
        let reserved = reserved_units(
            &st.offers,
            st.swaps.values().map(|s| (s.state, s.allocation)),
        );
        let liquidity: Vec<_> = offers
            .iter()
            .map(|&i| {
                let mut l = st.offers[i].liquidity();
                // An offer under renewal is not quoted: its coin is held until the batch ends.
                l.units = if st.offers[i].renewing {
                    0
                } else {
                    l.units.saturating_sub(reserved[i])
                };
                (i, l)
            })
            .collect();
        let Some(price) = price_rfq(
            &liquidity,
            amount,
            self.config.fee_sats,
            carrier,
            valid_until,
        ) else {
            return refuse("amount_out_of_range", json!({}));
        };

        let built = (|| -> Result<_> {
            let rfq_bytes: [u8; 32] = hex::decode(rfq_id)
                .context("rfq_id")?
                .try_into()
                .map_err(|_| crate::Error::msg("rfq_id"))?;
            let deposit = Deposit::new(
                deposit::Terms {
                    receiver: receiver.serialize(),
                    user,
                    taker: self.keypair.x_only_public_key().0,
                    asset: asset.into(),
                    amount: price.allocation.units,
                    nonce: deposit::rfq_nonce(&rfq_bytes),
                },
                Operator {
                    key: self.info.signer_pk.x_only_public_key().0,
                    exit_delay_seconds: ark::exit_delay_seconds(&self.info)?,
                },
                self.info.network,
            )
            .context("deposit contract")?;
            Ok(deposit)
        })();
        let deposit = match built {
            Ok(d) => d,
            Err(e) => {
                self.log(format!("rfq {}: {e}", &rfq_id[..8]));
                return refuse("pricing_unavailable", json!({}));
            }
        };
        let address = deposit.instance.address().encode();
        let script = deposit.instance.script_pubkey();
        let mut quote = json!({
            "v": 1,
            "type": "rfq_quote",
            "rfq_id": rfq_id,
            "pair": pair,
            "from_amount": price.from_amount.to_string(),
            "to_amount": price.allocation.units.to_string(),
            "solver_pubkey": self.keypair.x_only_public_key().0.to_string(),
            "valid_until": valid_until,
            "carrier_sats": carrier.to_string(),
            "contract_version": deposit::VERSION,
            "profile": { "offer_address": address, "offer_pk_script": hex::encode(script.as_bytes()) },
        });
        if purchase {
            // As `@arkade-os/swap` `parseCarrierEcho` checks it: exactly these fields; the
            // physical sats are arkd's dust and equal `carrier_sats`; nothing lent or charged.
            quote["profile"]["carrier"] = json!({
                "mode": "purchase",
                "physical_sats": carrier.to_string(),
                "priced_sats": carrier.to_string(),
                "loan_sats": "0",
                "receipt_sats": "0",
                "service_fare_sats": "0",
                "expires_at": valid_until,
            });
        }
        self.log(format!(
            "rfq {}: quoted {} sats -> {} units (maker {}, offer {})",
            &rfq_id[..8],
            price.from_amount,
            price.allocation.units,
            price.allocation.maker_sats,
            price.allocation.offer
        ));
        let offer = st
            .offers
            .get(price.allocation.offer)
            .map(|o| o.offer.instance.script_pubkey())
            .unwrap_or_default();
        st.swaps.insert(
            rfq_id.into(),
            Swap {
                rfq_id: rfq_id.into(),
                client: client.into(),
                state: SwapState::Quoted,
                updated_at: now_secs(),
                quote: quote.clone(),
                deposit,
                address,
                script,
                from_amount: price.from_amount,
                allocation: price.allocation,
                offer,
                carrier,
                valid_until,
                coin: None,
                round_txid: None,
                fill_txid: None,
                reason: None,
            },
        );
        quote
    }

    fn on_status(&self, client: &str, r: &Value) -> Value {
        let rfq_id = r["rfq_id"].as_str();
        let st = lock(&self.state);
        match rfq_id.and_then(|id| st.swaps.get(id)) {
            Some(s) if s.client == client => s.status(),
            _ => refusal(rfq_id, "unsupported_payload", json!({})),
        }
    }

    /// Looks for deposits to quotes; a funded one goes to the next round. A quote expires only
    /// once the indexer showed no deposit for it, so one funded in time while Striker was down
    /// (or busy) is still filled.
    async fn watch_deposits(&self) -> Result<()> {
        let now = now_secs();
        let addresses: Vec<ark_core::ArkAddress> = lock(&self.state)
            .swaps
            .values()
            .filter(|s| s.state == SwapState::Quoted)
            .map(|s| s.deposit.instance.address())
            .collect();
        if !addresses.is_empty() {
            self.find_deposits(&addresses).await?;
        }
        let mut st = lock(&self.state);
        // A quote nobody funded in time releases its reservation (with a grace period for arkd's
        // clock and the indexer's lag).
        for s in st.swaps.values_mut() {
            if s.state == SwapState::Quoted && now > s.valid_until + MAX_SKEW_SECS {
                s.set(SwapState::Failed, Some("quote expired unfunded".into()));
            }
        }
        // Ended swaps leave memory after a while; the database keeps them.
        let horizon = now.saturating_sub(crate::persist::ENDED_RETENTION_SECS);
        st.swaps
            .retain(|_, s| s.state.reserves() || s.updated_at >= horizon);
        Ok(())
    }

    /// Marks the quotes whose deposit arrived at one of `addresses` funded, or failed.
    async fn find_deposits(&self, addresses: &[ark_core::ArkAddress]) -> Result<()> {
        let coins = self.indexer.vtxos(Query::Addresses(addresses)).await?;
        let coins: Vec<_> = coins
            .into_iter()
            .filter(|c| !c.is_spent && !c.is_swept && !c.is_unrolled)
            .collect();
        if coins.is_empty() {
            return Ok(());
        }
        let outpoints: Vec<OutPoint> = coins.iter().map(|c| c.outpoint).collect();
        let prev = ark::prev_txs(&self.client, &outpoints)
            .await
            .unwrap_or_default();
        let mut st = lock(&self.state);
        for c in coins {
            let Some(s) = st
                .swaps
                .values_mut()
                .find(|s| s.state == SwapState::Quoted && s.script == c.script)
            else {
                continue;
            };
            let id = s.rfq_id[..8].to_string();
            let sats = c.amount.to_sat();
            let fate = if u64::try_from(c.created_at).unwrap_or(0) > s.valid_until {
                Err("funded after valid_until".to_string())
            } else if sats < s.from_amount {
                Err(format!(
                    "deposit {sats} sats below the quoted {}",
                    s.from_amount
                ))
            } else if !c.assets.is_empty() {
                Err("deposit carries assets".to_string())
            } else {
                Ok(())
            };
            match fate {
                Ok(()) => {
                    s.coin = Some(DepositCoin {
                        outpoint: c.outpoint,
                        sats,
                        prev_tx: prev.get(&c.outpoint.txid).cloned(),
                    });
                    s.set(SwapState::Funded, None);
                    let excess = sats - s.from_amount;
                    self.log(format!(
                        "rfq {id}: deposit {} ({sats} sats{})",
                        c.outpoint,
                        if excess > 0 {
                            format!(", {excess} over the quote, paid back")
                        } else {
                            String::new()
                        }
                    ));
                }
                Err(why) => {
                    self.log(format!("rfq {id}: not filling: {why}"));
                    s.set(SwapState::Failed, Some(why));
                }
            }
        }
        Ok(())
    }

    /// Polls for deposits until the process ends.
    pub async fn watch(self: Arc<Self>, every: Duration) {
        loop {
            if let Err(e) = self.watch_deposits().await {
                self.log(format!("rfq: watching deposits: {e}"));
            }
            tokio::time::sleep(every).await;
        }
    }

    /// Serves RFQs addressed to Striker's key on `relays` until the process ends.
    pub async fn serve_rfq(self: Arc<Self>, relays: Vec<String>) {
        let me = self.keypair.x_only_public_key().0.to_string();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let log = {
            let s = self.clone();
            move |line: String| s.log(line)
        };
        let filter = json!({ "kinds": [RFQ_DIRECTED_KIND], "#p": [me], "since": now_secs() });
        let pool = Relays::connect(&relays, filter, tx, log);
        let mut seen: HashSet<String> = HashSet::new();
        let mut order: VecDeque<String> = VecDeque::new();
        while let Some(ev) = rx.recv().await {
            if !seen.insert(ev.id.clone()) {
                continue;
            }
            order.push_back(ev.id.clone());
            if order.len() > SEEN_CAPACITY {
                if let Some(old) = order.pop_front() {
                    seen.remove(&old);
                }
            }
            if let Err(e) = self.on_event(&pool, &me, &ev).await {
                self.log(format!("rfq: event {}: {e}", &ev.id[..ev.id.len().min(8)]));
            }
        }
    }

    async fn on_event(&self, pool: &Relays, me: &str, ev: &Event) -> Result<()> {
        let now = now_secs();
        if ev.kind != RFQ_DIRECTED_KIND
            || ev.created_at + MAX_SKEW_SECS < now
            || ev.created_at > now + MAX_SKEW_SECS
            || !ev.tag_values("p").any(|p| p == me)
            || !ev.verify()
        {
            return Ok(());
        }
        let client = ev.author()?;
        let conversation = nip44::conversation_key(&self.keypair.secret_key(), &client);
        // Undecryptable or not JSON: not for us, no reply.
        let Ok(text) = nip44::decrypt(&conversation, &ev.content) else {
            return Ok(());
        };
        let Ok(msg) = serde_json::from_str::<Value>(&text) else {
            return Ok(());
        };
        let reply = match msg["type"].as_str() {
            Some("rfq_request") => {
                let id = msg["rfq_id"].as_str().unwrap_or_default();
                let known = lock(&self.state).swaps.contains_key(id);
                let reply = self.on_request(&ev.pubkey, &msg);
                // A new quote goes out only once the database holds it: the client may fund it,
                // and a restarted Striker must still fill that deposit.
                if known || reply["type"] != "rfq_quote" {
                    reply
                } else if let Err(e) = self.flush().await {
                    self.log(format!("rfq: not quoting, the store is unavailable: {e}"));
                    // Its reservation goes; the client never sees the quote.
                    lock(&self.state).swaps.remove(id);
                    refusal(Some(id), "pricing_unavailable", json!({}))
                } else {
                    reply
                }
            }
            Some("rfq_status_request") => self.on_status(&ev.pubkey, &msg),
            _ => return Ok(()),
        };
        let content = nip44::encrypt(&conversation, &reply.to_string())?;
        let reply = Event::sign(
            &self.keypair,
            RFQ_DIRECTED_KIND,
            now_secs(),
            vec![vec!["p".into(), ev.pubkey.clone()]],
            content,
        )?;
        pool.publish(&reply)
    }
}
