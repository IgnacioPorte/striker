//! Wire types of the Striker API v1 (docs/api.md), mirroring sdk/ts/src/types.ts. Amounts are
//! decimal strings.

use bitcoin::hashes::sha256;
use bitcoin::hashes::Hash;
use bitcoin::hex::DisplayHex;
use bitcoin::OutPoint;
use serde::Deserialize;
use serde::Serialize;
use std::collections::BTreeMap;

pub const BTC: &str = "btc";

/// The stable API trade id for the maker's replacement output in a fill transaction.
pub fn trade_id(change: OutPoint) -> String {
    let mut id = b"striker/trade/v1".to_vec();
    id.extend_from_slice(change.txid.as_byte_array());
    id.extend_from_slice(&change.vout.to_le_bytes());
    sha256::Hash::hash(&id).as_byte_array()[..16].to_lower_hex_string()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rate {
    pub num: String,
    pub den: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Market {
    pub base: String,
    pub quote: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OrderAmount {
    pub exact: String,
    pub value: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OrderCoin {
    pub txid: String,
    pub vout: u32,
    pub tap_tree: String,
    pub leaf: String,
}

/// An order as posted; `signature` covers everything else (see [`crate::canonical`]).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Order {
    pub market: Market,
    pub sell: String,
    pub amount: OrderAmount,
    pub limit: Rate,
    pub min_fill: String,
    pub coins: Vec<OrderCoin>,
    pub payout: String,
    pub change: String,
    pub ttl_ms: u64,
    pub key: String,
    pub nonce: String,
    pub signature: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Info {
    pub version: String,
    pub network: String,
    pub operator: InfoOperator,
    pub striker: InfoStriker,
    pub fee: InfoFee,
    pub round: InfoRound,
    pub markets: Vec<InfoMarket>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InfoOperator {
    pub pubkey: String,
    pub url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InfoStriker {
    pub pubkey: String,
    pub cosigner: String,
    /// The `renewWindow` (seconds) every offer Striker accepts must carry.
    pub renew_window: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InfoFee {
    pub bps: u32,
    pub sats: String,
    pub address: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InfoRound {
    pub window_ms: u64,
    pub sign_timeout_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InfoMarket {
    pub base: String,
    pub quote: String,
    pub min_order: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Book {
    pub offers: Vec<BookOffer>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BookOffer {
    pub maker: String,
    pub epoch: String,
    pub asset: String,
    pub renew: BookRenew,
    pub coin: BookCoin,
    pub quotes: Vec<BookQuote>,
}

/// Who renews the offer, from when, and the most sats a renewal may pay arkd as fee (the maker's
/// `maxFee`, decimal sats).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BookRenew {
    pub striker: String,
    pub window: String,
    pub max_fee: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BookCoin {
    pub txid: String,
    pub vout: u32,
    pub sats: String,
    pub units: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BookQuote {
    pub side: String,
    pub rate: Rate,
    pub floor: String,
    pub min_fill: String,
    pub expiry: String,
    pub message: String,
    pub signature: String,
}

/// `POST /v1/offers`: a maker rests an offer with Striker, or replaces its quote. Striker finds
/// the offer's coin itself, at the address these terms give.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OfferSubmission {
    pub maker: String,
    pub epoch: String,
    pub asset: String,
    pub renew: BookRenew,
    pub quote: BookQuote,
}

#[derive(Debug, Clone, Serialize)]
pub struct Fill {
    pub sold: String,
    pub received: String,
    pub fee: String,
    pub makers: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApiError {
    pub code: String,
    pub message: String,
}

/// Server → client.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum ServerMessage {
    #[serde(rename_all = "camelCase")]
    Sign {
        round_id: String,
        order_id: String,
        ark_tx: String,
        checkpoints: BTreeMap<String, String>,
        fill: Fill,
        deadline: u64,
    },
    Book {
        offers: Vec<BookOffer>,
    },
    #[serde(rename_all = "camelCase")]
    Settled {
        order_id: String,
        ark_txid: String,
    },
    #[serde(rename_all = "camelCase")]
    Rebuilt {
        round_id: String,
    },
    #[serde(rename_all = "camelCase")]
    Expired {
        order_id: String,
    },
    #[serde(rename_all = "camelCase")]
    Error {
        #[serde(skip_serializing_if = "Option::is_none")]
        order_id: Option<String>,
        error: ApiError,
    },
}

/// An event on the public topics `trades`, `withdrawals` and `offer:<offerId>` (docs/api.md §6.1),
/// stored and replayed by its `cursor`: one sequence across all events of a Striker.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum Event {
    Trade(Box<TradeEvent>),
    Renewal(RenewalEvent),
}

impl Event {
    pub fn cursor(&self) -> u64 {
        match self {
            Event::Trade(t) => t.cursor,
            Event::Renewal(r) => r.cursor,
        }
    }

    pub fn set_cursor(&mut self, cursor: u64) {
        match self {
            Event::Trade(t) => t.cursor = cursor,
            Event::Renewal(r) => r.cursor = cursor,
        }
    }

    /// The offer it is about: its script, hex.
    pub fn offer_id(&self) -> &str {
        match self {
            Event::Trade(t) => &t.offer_id,
            Event::Renewal(r) => &r.offer_id,
        }
    }
}

/// Where a trade is: `matched` → `submitted` → `settled`, or `failed` from `matched` or
/// `submitted`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TradeState {
    Matched,
    Submitted,
    Settled,
    Failed,
}

impl TradeState {
    pub fn as_str(self) -> &'static str {
        match self {
            TradeState::Matched => "matched",
            TradeState::Submitted => "submitted",
            TradeState::Settled => "settled",
            TradeState::Failed => "failed",
        }
    }
}

/// One offer's part in one round: what it sold, at which quote, and where that stands. Every
/// state repeats what earlier ones said, so each event stands alone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TradeEvent {
    pub cursor: u64,
    /// Unix milliseconds.
    pub time: u64,
    pub trade_id: String,
    pub offer_id: String,
    /// The quote side filled: `buyBtc` (the maker sells the asset for sats) or `sellBtc`.
    pub side: String,
    pub asset_id: String,
    pub state: TradeState,
    /// Sats into the offer and asset units out of it.
    pub sats: String,
    pub units: String,
    pub quote: TradeQuote,
    /// What the offer holds once the trade settles.
    pub remaining: Holdings,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub txid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old_coin: Option<CoinRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_coin: Option<CoinRef>,
    /// Why it failed: a stable code (docs/api.md §6.1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Details of the failure, for humans.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

/// The maker's signed quote a trade filled.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TradeQuote {
    /// SHA256 of the 40-byte signed quote message, hex.
    pub quote_id: String,
    pub rate: Rate,
    pub expiry: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Holdings {
    pub sats: String,
    pub units: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoinRef {
    pub txid: String,
    pub vout: u32,
}

/// Striker renewed an offer's coin in an arkd batch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RenewalEvent {
    pub cursor: u64,
    pub time: u64,
    pub offer_id: String,
    pub old_coin: CoinRef,
    pub new_coin: CoinRef,
    /// Sats the renewal paid arkd out of the coin.
    pub fee: String,
    /// The batch's commitment transaction.
    pub txid: String,
}

/// Client → server.
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum ClientMessage {
    Subscribe {
        topics: Vec<String>,
        /// Replays the stored events on the event topics after this cursor first.
        #[serde(default)]
        since: Option<u64>,
    },
    #[serde(rename_all = "camelCase")]
    Signature {
        round_id: String,
        order_id: String,
        ark_tx: String,
        checkpoints: BTreeMap<String, String>,
    },
    #[serde(rename_all = "camelCase")]
    Refuse {
        round_id: String,
        order_id: String,
        reason: String,
    },
}

/// A decimal string of a non-negative integer: digits only, no sign, no leading zeros.
pub fn parse_amount(s: &str) -> Option<u64> {
    let canonical =
        !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) && (s == "0" || !s.starts_with('0'));
    if canonical {
        s.parse().ok()
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events_have_the_documented_shape() {
        let coin = CoinRef {
            txid: "aa".into(),
            vout: 1,
        };
        let trade = Event::Trade(Box::new(TradeEvent {
            cursor: 7,
            time: 1,
            trade_id: "t".into(),
            offer_id: "5120".into(),
            side: "buyBtc".into(),
            asset_id: "x".into(),
            state: TradeState::Matched,
            sats: "2".into(),
            units: "3".into(),
            quote: TradeQuote {
                quote_id: "q".into(),
                rate: Rate {
                    num: "1".into(),
                    den: "2".into(),
                },
                expiry: "9".into(),
            },
            remaining: Holdings {
                sats: "4".into(),
                units: "5".into(),
            },
            txid: None,
            old_coin: None,
            new_coin: None,
            reason: None,
            message: None,
        }));
        let json = serde_json::to_value(&trade).expect("json");
        assert_eq!(
            json,
            serde_json::json!({
                "type": "trade", "cursor": 7, "time": 1, "tradeId": "t", "offerId": "5120",
                "side": "buyBtc", "assetId": "x", "state": "matched", "sats": "2", "units": "3",
                "quote": { "quoteId": "q", "rate": { "num": "1", "den": "2" }, "expiry": "9" },
                "remaining": { "sats": "4", "units": "5" }
            })
        );
        assert_eq!(serde_json::from_value::<Event>(json).expect("back"), trade);

        let renewal = Event::Renewal(RenewalEvent {
            cursor: 8,
            time: 2,
            offer_id: "5120".into(),
            old_coin: coin.clone(),
            new_coin: coin,
            fee: "0".into(),
            txid: "bb".into(),
        });
        let json = serde_json::to_value(&renewal).expect("json");
        assert_eq!(json["type"], "renewal");
        assert_eq!(json["oldCoin"]["vout"], 1);
        assert_eq!(
            serde_json::from_value::<Event>(json).expect("back"),
            renewal
        );
    }

    #[test]
    fn amounts_are_canonical_decimals() {
        assert_eq!(parse_amount("0"), Some(0));
        assert_eq!(parse_amount("50000"), Some(50_000));
        for bad in ["", "+5", "-5", "05", "1e3", " 5", "18446744073709551616"] {
            assert_eq!(parse_amount(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn messages_match_the_typescript_types() {
        let m = ServerMessage::Settled {
            order_id: "o".into(),
            ark_txid: "t".into(),
        };
        assert_eq!(
            serde_json::to_string(&m).unwrap(),
            r#"{"type":"settled","orderId":"o","arkTxid":"t"}"#
        );
        let c: ClientMessage =
            serde_json::from_str(r#"{"type":"refuse","roundId":"r","orderId":"o","reason":"x"}"#)
                .unwrap();
        assert!(matches!(c, ClientMessage::Refuse { .. }));
    }
}
