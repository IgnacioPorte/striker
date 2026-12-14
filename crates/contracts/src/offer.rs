//! The offer contract (`contracts/offer.ark`) for Rust: its constructor values, the maker's quote
//! encoding and signature, and the fill witness. The twin of `contracts/offer.ts`; the byte
//! formats are protocol and golden vectors pin both.

use crate::loader::Error;
use crate::loader::Instance;
use crate::loader::Operator;
use crate::loader::Value;
use crate::OFFER_ARTIFACT;
use bitcoin::hashes::sha256;
use bitcoin::hashes::Hash;
use bitcoin::secp256k1::schnorr::Signature;
use bitcoin::secp256k1::Keypair;
use bitcoin::secp256k1::Message;
use bitcoin::secp256k1::PublicKey;
use bitcoin::secp256k1::Secp256k1;
use bitcoin::Network;
use bitcoin::ScriptBuf;
use bitcoin::XOnlyPublicKey;
use std::collections::HashMap;
use std::sync::OnceLock;

pub const QUOTE_TAG: &str = "striker/quote/v2";
pub const QUOTE_LENGTH: usize = 40;

/// Which balance the maker sells; each side is its own spend path and its own quote tag.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    SellBtc = 0,
    BuyBtc = 1,
}

impl Side {
    pub fn function(self) -> &'static str {
        match self {
            Side::SellBtc => "sellBtc",
            Side::BuyBtc => "buyBtc",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Quote {
    pub side: Side,
    pub rate_num: u64,
    pub rate_den: u64,
    pub floor: u64,
    pub min_fill: u64,
    pub expiry: u64,
}

/// What a quote signature is bound to: one maker key, one epoch, one asset (and the side).
#[derive(Debug, Clone)]
pub struct QuoteTerms {
    pub maker: XOnlyPublicKey,
    pub epoch: u64,
    /// Asset id as hex: txid ‖ group index (u16 LE), 34 bytes.
    pub asset: String,
}

/// Who may renew the offer, from when, and at what cost.
#[derive(Debug, Clone)]
pub struct RenewTerms {
    /// Striker's tree-signer key: its x-only form signs the renew leaf, its compressed hex is
    /// the batch's only allowed cosigner.
    pub striker: PublicKey,
    /// Seconds before the coin's expiry from which renewal opens.
    pub renew_window: i64,
    /// The most sats a renewal may take from the coin as arkd's intent fee (the maker's choice,
    /// per offer), at most [`MAX_FEE`].
    pub max_fee: u64,
}

const MAX_U63: u64 = (1 << 63) - 1;
/// Bitcoin's supply cap in sats: the largest `max_fee`, far below 2^63 so `out.value + maxFee`
/// cannot overflow arkd's 64-bit script numbers.
pub const MAX_FEE: u64 = 2_100_000_000_000_000;

fn u64_le(v: u64) -> Result<[u8; 8], Error> {
    if v > MAX_U63 {
        return Err(value_error(format!("u63 out of range: {v}")));
    }
    Ok(v.to_le_bytes())
}

fn value_error(message: String) -> Error {
    Error::Value {
        contract: "Offer".into(),
        message,
    }
}

/// SHA256("striker/quote/v2" ‖ maker(32) ‖ epoch(u64 LE) ‖ asset id(34) ‖ side(1)).
pub fn quote_tag_hash(t: &QuoteTerms, side: Side) -> Result<[u8; 32], Error> {
    let asset = hex::decode(&t.asset).map_err(|e| value_error(format!("asset: {e}")))?;
    if asset.len() != 34 {
        return Err(value_error("asset id must be 34 bytes".into()));
    }
    let mut data = QUOTE_TAG.as_bytes().to_vec();
    data.extend(t.maker.serialize());
    data.extend(u64_le(t.epoch)?);
    data.extend(asset);
    data.push(side as u8);
    Ok(sha256::Hash::hash(&data).to_byte_array())
}

/// rate_num ‖ rate_den ‖ floor ‖ min_fill ‖ expiry, each u64 LE < 2^63.
pub fn encode_quote(q: &Quote) -> Result<Vec<u8>, Error> {
    if q.rate_num == 0 || q.rate_den == 0 || q.min_fill == 0 {
        return Err(value_error("rate and min_fill must be positive".into()));
    }
    let mut out = Vec::with_capacity(QUOTE_LENGTH);
    for v in [q.rate_num, q.rate_den, q.floor, q.min_fill, q.expiry] {
        out.extend(u64_le(v)?);
    }
    Ok(out)
}

/// BIP340 tagged hash SHA256(tag ‖ tag ‖ quote), with tag = quote_tag_hash.
pub fn quote_digest(t: &QuoteTerms, side: Side, message: &[u8]) -> Result<[u8; 32], Error> {
    let tag = quote_tag_hash(t, side)?;
    let mut data = tag.to_vec();
    data.extend(tag);
    data.extend(message);
    Ok(sha256::Hash::hash(&data).to_byte_array())
}

/// Signs a quote as the maker. `aux` is BIP340 auxiliary randomness: random in production.
pub fn sign_quote(
    t: &QuoteTerms,
    q: &Quote,
    maker: &Keypair,
    aux: &[u8; 32],
) -> Result<(Vec<u8>, Signature), Error> {
    let message = encode_quote(q)?;
    let digest = quote_digest(t, q.side, &message)?;
    let sig =
        Secp256k1::new().sign_schnorr_with_aux_rand(&Message::from_digest(digest), maker, aux);
    Ok((message, sig))
}

pub fn offer_artifact() -> &'static crate::Artifact {
    static ARTIFACT: OnceLock<crate::Artifact> = OnceLock::new();
    ARTIFACT.get_or_init(|| {
        crate::Artifact::from_json(OFFER_ARTIFACT)
            .expect("contracts/offer.json is a valid artifact")
    })
}

/// An offer instance: the compiled contract under one maker, epoch, asset, Striker and operator.
#[derive(Debug, Clone)]
pub struct Offer {
    pub quote_terms: QuoteTerms,
    pub renew_terms: RenewTerms,
    /// Hex of Striker's compressed key, as the intent message spells the cosigner.
    pub cosigner: String,
    pub instance: Instance,
}

impl Offer {
    pub fn new(
        quote: QuoteTerms,
        renew: RenewTerms,
        operator: Operator,
        network: Network,
    ) -> Result<Self, Error> {
        if renew.renew_window <= 0 {
            return Err(value_error("renew window must be positive".into()));
        }
        let max_fee = i64::try_from(renew.max_fee)
            .ok()
            .filter(|_| renew.max_fee <= MAX_FEE)
            .ok_or_else(|| value_error(format!("max fee out of range: {}", renew.max_fee)))?;
        let cosigner = renew.striker.to_string();
        let args = HashMap::from([
            ("maker", Value::Bytes(quote.maker.serialize().to_vec())),
            ("asset", Value::AssetId(quote.asset.clone())),
            (
                "tagSellBtc",
                Value::Bytes(quote_tag_hash(&quote, Side::SellBtc)?.to_vec()),
            ),
            (
                "tagBuyBtc",
                Value::Bytes(quote_tag_hash(&quote, Side::BuyBtc)?.to_vec()),
            ),
            (
                "striker",
                Value::Bytes(renew.striker.x_only_public_key().0.serialize().to_vec()),
            ),
            ("cosigner", Value::Bytes(cosigner.as_bytes().to_vec())),
            ("renewWindow", Value::Int(renew.renew_window)),
            ("maxFee", Value::Int(max_fee)),
        ]);
        let instance = Instance::new(offer_artifact(), &args, operator, network)?;
        Ok(Self {
            quote_terms: quote,
            renew_terms: renew,
            cosigner,
            instance,
        })
    }

    pub fn fill_script(&self, side: Side) -> &ScriptBuf {
        &self.instance.arkade[side.function()]
    }

    pub fn renew_script(&self) -> &ScriptBuf {
        &self.instance.arkade["renew"]
    }

    /// Arkade witness for a fill, bottom to top.
    pub fn fill_witness(
        &self,
        side: Side,
        quote: &[u8],
        signature: &Signature,
    ) -> Result<Vec<Vec<u8>>, Error> {
        self.instance.witness(
            side.function(),
            &HashMap::from([
                ("quote", quote.to_vec()),
                ("quoteSig", signature.serialize().to_vec()),
            ]),
        )
    }
}
