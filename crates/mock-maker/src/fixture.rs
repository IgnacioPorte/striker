//! An in-memory script fixture, not a settlement verifier. It signs only with public test keys.

use crate::api::ApiError;
use bitcoin::secp256k1::Keypair;
use bitcoin::secp256k1::PublicKey;
use bitcoin::secp256k1::Secp256k1;
use bitcoin::secp256k1::SecretKey;
use bitcoin::Network;
use serde::Deserialize;
use serde_json::json;
use serde_json::Value;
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

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct QuoteUpdate {
    rate: Rate,
    size: String,
    min_fill: String,
    ttl_secs: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Fill {
    trade_id: String,
    quote_id: String,
    sats: String,
    units: String,
}

struct SignedQuote {
    id: String,
    terms: Quote,
}

impl SignedQuote {
    fn wire(&self, offer_id: &str) -> Value {
        let q = self.terms;
        json!({
            "offerId": offer_id,
            "quoteId": self.id,
            "side": q.side.function(),
            "rate": {"num": q.rate_num.to_string(), "den": q.rate_den.to_string()},
            "floor": q.floor.to_string(),
            "minFill": q.min_fill.to_string(),
            "expiry": q.expiry.to_string(),
        })
    }
}

pub struct Fixture {
    maker: Keypair,
    terms: QuoteTerms,
    pub offer_id: String,
    pub paused: bool,
    pub now: u64,
    sats: u64,
    units: u64,
    quotes: Vec<SignedQuote>,
    pub trades: Vec<Value>,
}

impl Fixture {
    pub fn new() -> Result<Self, Box<dyn std::error::Error>> {
        let secp = Secp256k1::new();
        let key = |byte| SecretKey::from_slice(&[byte; 32]);
        let maker = Keypair::from_secret_key(&secp, &key(1)?);
        let terms = QuoteTerms {
            maker: maker.x_only_public_key().0,
            epoch: 0,
            asset: format!("{}0000", "01".repeat(32)),
        };
        let offer = Offer::new(
            terms.clone(),
            RenewTerms {
                striker: PublicKey::from_secret_key(&secp, &key(2)?),
                renew_window: 43_200,
                max_fee: 1_000,
            },
            Operator {
                key: PublicKey::from_secret_key(&secp, &key(3)?)
                    .x_only_public_key()
                    .0,
                exit_delay_seconds: 86_528,
            },
            Network::Regtest,
        )?;
        Ok(Self {
            maker,
            terms,
            offer_id: hex::encode(offer.instance.script_pubkey().as_bytes()),
            paused: false,
            now: START_TIME,
            sats: 100_000,
            units: 1_000_000,
            quotes: vec![],
            trades: vec![],
        })
    }

    pub fn inventory(&self) -> Value {
        json!({
            "wallet": {"sats": "50000", "assets": [{"assetId": self.terms.asset, "units": "250000"}]},
            "offers": [{
                "offerId": self.offer_id, "assetId": self.terms.asset,
                "sats": self.sats.to_string(), "units": self.units.to_string(),
            }],
        })
    }

    pub fn exposure(&self) -> Value {
        let outstanding: Vec<_> = self
            .quotes
            .iter()
            .filter(|q| q.terms.expiry > self.now)
            .map(|q| q.wire(&self.offer_id))
            .collect();
        json!({
            "paused": self.paused, "asOf": self.now.to_string(),
            "outstandingQuotes": outstanding, "pendingTrades": [],
        })
    }

    pub fn quote(&mut self, offer_id: &str, update: QuoteUpdate) -> Result<Value, ApiError> {
        if offer_id != self.offer_id {
            return Err(ApiError::not_found("unknown_offer", "no such offer"));
        }
        if self.paused {
            return Err(ApiError::conflict("paused", "quoting is paused"));
        }
        let size = positive(&update.size, "size")?;
        let min_fill = positive(&update.min_fill, "minFill")?;
        if min_fill > size || size > self.units {
            return Err(ApiError::bad(
                "invalid_quote",
                "require minFill <= size <= remaining units",
            ));
        }
        let expiry = self
            .now
            .checked_add(positive(&update.ttl_secs, "ttlSecs")?)
            .ok_or_else(|| ApiError::bad("invalid_quote", "expiry out of range"))?;
        // Like the existing maker store, expiry (in whole seconds) advances strictly per asset.
        // Refuse rather than silently extending the caller's risk window.
        if self.quotes.last().is_some_and(|q| q.terms.expiry >= expiry) {
            return Err(ApiError::conflict(
                "stale_quote",
                "expiry must be later than the last signed quote",
            ));
        }
        let terms = Quote {
            side: SIDE,
            rate_num: positive(&update.rate.num, "rate.num")?,
            rate_den: positive(&update.rate.den, "rate.den")?,
            floor: self.units - size,
            min_fill,
            expiry,
        };
        let (_, signature) = offer::sign_quote(&self.terms, &terms, &self.maker, &[0; 32])
            .map_err(|e| ApiError::bad("invalid_quote", e.to_string()))?;
        let q = SignedQuote {
            id: signature.to_string(),
            terms,
        };
        let result = q.wire(&self.offer_id);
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

    pub fn fill(&mut self, fill: Fill, cursor: String) -> Result<Value, ApiError> {
        if fill.trade_id.is_empty() {
            return Err(ApiError::bad("invalid_fill", "tradeId must not be empty"));
        }
        if self
            .trades
            .iter()
            .any(|trade| trade["tradeId"] == fill.trade_id)
        {
            return Err(ApiError::conflict(
                "duplicate_trade",
                "tradeId has already been recorded",
            ));
        }
        let q = self
            .quotes
            .iter()
            .find(|q| q.id == fill.quote_id)
            .ok_or_else(|| ApiError::not_found("unknown_quote", "no such signed quote"))?;
        if q.terms.expiry <= self.now {
            return Err(ApiError::conflict(
                "quote_expired",
                "quote is no longer valid",
            ));
        }
        let sats = positive(&fill.sats, "sats")?;
        let units = positive(&fill.units, "units")?;
        let remaining = self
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
        self.sats = self
            .sats
            .checked_add(sats)
            .ok_or_else(|| ApiError::bad("invalid_fill", "remaining sats out of range"))?;
        self.units = remaining;
        let trade = json!({
            "type": "trade", "state": "verified", "tradeId": fill.trade_id, "cursor": cursor,
            "offerId": self.offer_id, "assetId": self.terms.asset, "side": SIDE.function(),
            "sats": sats.to_string(), "units": units.to_string(),
            "quote": q.wire(&self.offer_id),
            "remaining": {"sats": self.sats.to_string(), "units": self.units.to_string()},
            "verifiedAt": self.now.to_string(),
        });
        self.trades.push(trade.clone());
        Ok(trade)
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
