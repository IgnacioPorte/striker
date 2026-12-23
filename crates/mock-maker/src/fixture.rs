//! An in-memory script fixture, not a settlement verifier. It signs only with public test keys.

use crate::api::ApiError;
use bitcoin::hashes::sha256;
use bitcoin::hashes::Hash;
use bitcoin::secp256k1::Keypair;
use bitcoin::secp256k1::PublicKey;
use bitcoin::secp256k1::Secp256k1;
use bitcoin::secp256k1::SecretKey;
use bitcoin::Network;
use serde::Deserialize;
use serde::Serialize;
use serde_json::json;
use serde_json::Value;
use std::collections::HashMap;
use std::collections::HashSet;
use striker_common::wire::parse_amount;
use striker_common::wire::Rate;
use striker_contracts::loader::Operator;
use striker_contracts::offer;
use striker_contracts::offer::Offer;
use striker_contracts::offer::Quote;
use striker_contracts::offer::QuoteTerms;
use striker_contracts::offer::RenewTerms;
use striker_contracts::offer::Side;

const START_TIME: u64 = 1_800_000_000;
const SIDE: Side = Side::BuyBtc;

#[derive(Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct QuoteUpdate {
    command_id: String,
    rate: Rate,
    size: String,
    min_fill: String,
    ttl_secs: String,
}

#[derive(Clone, Copy, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Rest {
    #[default]
    Accepted,
    Rejected,
    Unknown,
}

#[derive(Clone)]
pub struct QuoteReply {
    pub quote: Value,
    pub rest: Rest,
}

struct QuoteCommand {
    request: QuoteUpdate,
    outcome: Result<QuoteReply, ApiError>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Fill {
    trade_id: String,
    offer_id: String,
    quote_id: String,
    sats: String,
    units: String,
}

struct SignedQuote {
    offer_id: String,
    id: String,
    signature: String,
    terms: Quote,
}

impl SignedQuote {
    fn wire(&self) -> Value {
        let q = self.terms;
        json!({
            "offerId": self.offer_id,
            "quoteId": self.id,
            "signature": self.signature,
            "side": q.side.function(),
            "rate": {"num": q.rate_num.to_string(), "den": q.rate_den.to_string()},
            "floor": q.floor.to_string(),
            "minFill": q.min_fill.to_string(),
            "expiry": q.expiry.to_string(),
        })
    }
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TradeStep {
    Submitted,
    Verified,
    Failed,
}

struct PendingTrade {
    id: String,
    sats: u64,
    units: u64,
    sats_after: u64,
    units_after: u64,
    quote: Value,
    submitted: bool,
}

impl PendingTrade {
    fn wire(&self, offer: &MockOffer, state: &str) -> Value {
        json!({
            "tradeId": self.id, "offerId": offer.id, "assetId": offer.terms.asset,
            "side": SIDE.function(), "state": state, "quote": self.quote,
            "sats": self.sats.to_string(), "units": self.units.to_string(),
        })
    }

    fn pending_wire(&self, offer: &MockOffer) -> Value {
        self.wire(
            offer,
            if self.submitted {
                "submitted"
            } else {
                "matched"
            },
        )
    }
}

struct MockOffer {
    id: String,
    terms: QuoteTerms,
    sats: u64,
    units: u64,
    // One coin per offer: no second match while its current spend is pending.
    pending: Option<PendingTrade>,
}

pub struct Fixture {
    maker: Keypair,
    offers: [MockOffer; 2],
    pub paused: bool,
    pub now: u64,
    quotes: Vec<SignedQuote>,
    commands: HashMap<(String, String), QuoteCommand>,
    pub next_rest: Rest,
    trade_ids: HashSet<String>,
    pub trades: Vec<Value>,
}

impl Fixture {
    pub fn new() -> Result<Self, Box<dyn std::error::Error>> {
        let secp = Secp256k1::new();
        let key = |byte| SecretKey::from_slice(&[byte; 32]);
        let maker = Keypair::from_secret_key(&secp, &key(1)?);
        let renew = RenewTerms {
            striker: PublicKey::from_secret_key(&secp, &key(2)?),
            renew_window: 43_200,
            max_fee: 1_000,
        };
        let operator = Operator {
            key: PublicKey::from_secret_key(&secp, &key(3)?)
                .x_only_public_key()
                .0,
            exit_delay_seconds: 86_528,
        };
        let make_offer = |asset_byte: &str| -> Result<MockOffer, striker_contracts::loader::Error> {
            let terms = QuoteTerms {
                maker: maker.x_only_public_key().0,
                epoch: 0,
                asset: format!("{}0000", asset_byte.repeat(32)),
            };
            let offer = Offer::new(terms.clone(), renew.clone(), operator, Network::Regtest)?;
            Ok(MockOffer {
                id: hex::encode(offer.instance.script_pubkey().as_bytes()),
                terms,
                sats: 100_000,
                units: 1_000_000,
                pending: None,
            })
        };
        let offers = [make_offer("01")?, make_offer("02")?];
        Ok(Self {
            maker,
            offers,
            paused: false,
            now: START_TIME,
            quotes: vec![],
            commands: HashMap::new(),
            next_rest: Rest::default(),
            trade_ids: HashSet::new(),
            trades: vec![],
        })
    }

    pub fn has_offer(&self, id: &str) -> bool {
        self.offers.iter().any(|offer| offer.id == id)
    }

    fn offer_index(&self, id: &str) -> Result<usize, ApiError> {
        self.offers
            .iter()
            .position(|offer| offer.id == id)
            .ok_or_else(|| ApiError::not_found("unknown_offer", "no such offer"))
    }

    pub fn inventory(&self) -> Value {
        let offers: Vec<_> = self
            .offers
            .iter()
            .map(|offer| {
                json!({
                    "offerId": offer.id, "assetId": offer.terms.asset,
                    "sats": offer.sats.to_string(), "units": offer.units.to_string(),
                })
            })
            .collect();
        json!({
            "wallet": {"sats": "50000", "assets": [{"assetId": self.offers[0].terms.asset, "units": "250000"}]},
            "offers": offers,
        })
    }

    pub fn exposure(&self) -> Value {
        let outstanding: Vec<_> = self
            .quotes
            .iter()
            .filter(|q| q.terms.expiry > self.now)
            .map(SignedQuote::wire)
            .collect();
        let pending: Vec<_> = self
            .offers
            .iter()
            .filter_map(|offer| {
                offer
                    .pending
                    .as_ref()
                    .map(|trade| trade.pending_wire(offer))
            })
            .collect();
        json!({
            "paused": self.paused, "asOf": self.now.to_string(),
            "outstandingQuotes": outstanding, "pendingTrades": pending,
            "verifiedHead": self.trades.last().map(|trade| &trade["cursor"]),
        })
    }

    pub fn quote(&mut self, offer_id: &str, request: QuoteUpdate) -> Result<QuoteReply, ApiError> {
        let at = self.offer_index(offer_id)?;
        if request.command_id.is_empty() {
            return Err(ApiError::bad(
                "invalid_request",
                "commandId must not be empty",
            ));
        }
        let key = (offer_id.to_owned(), request.command_id.clone());
        if let Some(command) = self.commands.get(&key) {
            if command.request != request {
                return Err(ApiError::conflict(
                    "command_conflict",
                    "commandId is already bound to a different request",
                ));
            }
            return command.outcome.clone();
        }
        let outcome = self.sign(at, &request).map(|quote| QuoteReply {
            quote,
            rest: std::mem::take(&mut self.next_rest),
        });
        self.commands.insert(
            key,
            QuoteCommand {
                request,
                outcome: outcome.clone(),
            },
        );
        outcome
    }

    fn sign(&mut self, at: usize, update: &QuoteUpdate) -> Result<Value, ApiError> {
        if self.paused {
            return Err(ApiError::conflict("paused", "quoting is paused"));
        }
        let offer = &self.offers[at];
        let size = positive(&update.size, "size")?;
        let min_fill = positive(&update.min_fill, "minFill")?;
        if min_fill > size || size > offer.units {
            return Err(ApiError::bad(
                "invalid_quote",
                "require minFill <= size <= remaining units",
            ));
        }
        let expiry = self
            .now
            .checked_add(positive(&update.ttl_secs, "ttlSecs")?)
            .filter(|&expiry| i64::try_from(expiry).is_ok())
            .ok_or_else(|| ApiError::bad("invalid_quote", "expiry out of range"))?;
        // Like the existing maker store, expiry (in whole seconds) advances strictly per asset.
        // Refuse rather than silently extending the caller's risk window.
        if self
            .quotes
            .iter()
            .rev()
            .find(|q| q.offer_id == offer.id)
            .is_some_and(|q| q.terms.expiry >= expiry)
        {
            return Err(ApiError::conflict(
                "stale_quote",
                "expiry must be later than the last signed quote",
            ));
        }
        let terms = Quote {
            side: SIDE,
            rate_num: positive(&update.rate.num, "rate.num")?,
            rate_den: positive(&update.rate.den, "rate.den")?,
            floor: offer.units - size,
            min_fill,
            expiry,
        };
        let (message, signature) = offer::sign_quote(&offer.terms, &terms, &self.maker, &[0; 32])
            .map_err(|e| ApiError::bad("invalid_quote", e.to_string()))?;
        let q = SignedQuote {
            offer_id: offer.id.clone(),
            id: hex::encode(sha256::Hash::hash(&message).as_byte_array()),
            signature: signature.to_string(),
            terms,
        };
        let result = q.wire();
        self.quotes.push(q);
        Ok(result)
    }

    pub fn advance(&mut self, seconds: &str) -> Result<u64, ApiError> {
        self.now = self
            .now
            .checked_add(positive(seconds, "seconds")?)
            .filter(|&now| i64::try_from(now).is_ok())
            .ok_or_else(|| ApiError::bad("invalid_time", "mock time out of range"))?;
        Ok(self.now)
    }

    fn prepare_match(&self, fill: Fill) -> Result<(usize, PendingTrade), ApiError> {
        if fill.trade_id.is_empty() {
            return Err(ApiError::bad("invalid_fill", "tradeId must not be empty"));
        }
        if self.trade_ids.contains(&fill.trade_id) {
            return Err(ApiError::conflict(
                "duplicate_trade",
                "tradeId has already been recorded",
            ));
        }
        let at = self.offer_index(&fill.offer_id)?;
        let offer = &self.offers[at];
        if offer.pending.is_some() {
            return Err(ApiError::conflict(
                "offer_busy",
                "fixture offer already has a pending trade",
            ));
        }
        let q = self
            .quotes
            .iter()
            .find(|q| q.offer_id == offer.id && q.id == fill.quote_id)
            .ok_or_else(|| {
                ApiError::not_found("unknown_quote", "no such signed quote on this offer")
            })?;
        if q.terms.expiry <= self.now {
            return Err(ApiError::conflict(
                "quote_expired",
                "quote is no longer valid",
            ));
        }
        let sats = positive(&fill.sats, "sats")?;
        let units = positive(&fill.units, "units")?;
        let remaining = offer
            .units
            .checked_sub(units)
            .filter(|&u| u >= q.terms.floor);
        let Some(remaining) = remaining else {
            return Err(ApiError::bad(
                "invalid_fill",
                "fill would exceed remaining units above the signed floor",
            ));
        };
        if units < q.terms.min_fill
            || u128::from(sats) * u128::from(q.terms.rate_den)
                < u128::from(units) * u128::from(q.terms.rate_num)
        {
            return Err(ApiError::bad(
                "invalid_fill",
                "fill does not meet the signed minFill or rate",
            ));
        }
        let sats_after = offer
            .sats
            .checked_add(sats)
            .ok_or_else(|| ApiError::bad("invalid_fill", "remaining sats out of range"))?;
        Ok((
            at,
            PendingTrade {
                id: fill.trade_id,
                sats,
                units,
                sats_after,
                units_after: remaining,
                quote: q.wire(),
                submitted: false,
            },
        ))
    }

    pub fn match_trade(&mut self, fill: Fill) -> Result<Value, ApiError> {
        let (at, trade) = self.prepare_match(fill)?;
        let offer = &mut self.offers[at];
        let response = trade.pending_wire(offer);
        self.trade_ids.insert(trade.id.clone());
        offer.pending = Some(trade);
        Ok(response)
    }

    pub fn step(&mut self, id: &str, step: TradeStep, cursor: String) -> Result<Value, ApiError> {
        let at = self
            .offers
            .iter()
            .position(|offer| offer.pending.as_ref().is_some_and(|trade| trade.id == id))
            .ok_or_else(|| ApiError::not_found("unknown_pending_trade", "no such pending trade"))?;
        let offer = &mut self.offers[at];
        if matches!(step, TradeStep::Verified)
            && offer.pending.as_ref().is_some_and(|trade| !trade.submitted)
        {
            return Err(ApiError::conflict(
                "not_submitted",
                "submit the match before verification",
            ));
        }
        // Under the fixture lock: remove pending, update balances and append exactly once.
        let mut trade = offer.pending.take().expect("checked pending trade");
        match step {
            TradeStep::Submitted => {
                trade.submitted = true;
                let response = trade.pending_wire(offer);
                offer.pending = Some(trade);
                Ok(response)
            }
            TradeStep::Failed => Ok(trade.wire(offer, "failed")),
            TradeStep::Verified => Ok(self.verify(at, trade, cursor)),
        }
    }

    pub fn fill(&mut self, fill: Fill, cursor: String) -> Result<Value, ApiError> {
        let (at, trade) = self.prepare_match(fill)?;
        self.trade_ids.insert(trade.id.clone());
        Ok(self.verify(at, trade, cursor))
    }

    fn verify(&mut self, at: usize, trade: PendingTrade, cursor: String) -> Value {
        let offer = &mut self.offers[at];
        offer.sats = trade.sats_after;
        offer.units = trade.units_after;
        let mut event = trade.wire(offer, "verified");
        event["type"] = json!("trade");
        event["cursor"] = json!(cursor);
        event["remaining"] =
            json!({"sats": offer.sats.to_string(), "units": offer.units.to_string()});
        event["verifiedAt"] = json!(self.now.to_string());
        self.trades.push(event.clone());
        event
    }
}

fn positive(s: &str, field: &str) -> Result<u64, ApiError> {
    parse_amount(s)
        .filter(|&v| v > 0 && i64::try_from(v).is_ok())
        .ok_or_else(|| {
            ApiError::bad(
                "invalid_amount",
                format!("{field} must be a positive decimal string below 2^63"),
            )
        })
}
