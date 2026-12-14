//! Wire types of the Striker API v1 (docs/api.md), mirroring sdk/ts/src/types.ts. Amounts are
//! decimal strings.

use serde::Deserialize;
use serde::Serialize;
use std::collections::BTreeMap;

pub const BTC: &str = "btc";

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

/// Client → server.
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum ClientMessage {
    Subscribe {
        topics: Vec<String>,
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
