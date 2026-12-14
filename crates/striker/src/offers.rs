//! Makers resting offers with Striker over the API (`POST /v1/offers`, docs/api.md §3.1). The
//! quote's BIP340 signature by the maker key authenticates the submission; Striker finds the
//! offer's coin itself, at the address the terms give, so a maker cannot point it at anything else.

use crate::ark;
use crate::book::RestingOffer;
use crate::book::EXPIRY_MARGIN_SECS;
use crate::book::SIDE;
use crate::indexer::Query;
use crate::order::reject;
use crate::order::Rejection;
use crate::round::book_topic;
use crate::round::lock;
use crate::round::Striker;
use crate::wire;
use crate::wire::parse_amount;
use crate::wire::ServerMessage;
use ark_core::asset::AssetId;
use bitcoin::secp256k1::schnorr;
use bitcoin::secp256k1::Message;
use bitcoin::secp256k1::PublicKey;
use bitcoin::secp256k1::Secp256k1;
use bitcoin::Network;
use bitcoin::OutPoint;
use bitcoin::XOnlyPublicKey;
use std::str::FromStr;
use striker_contracts::offer::encode_quote;
use striker_contracts::offer::quote_digest;
use striker_contracts::offer::Offer;
use striker_contracts::offer::Quote;
use striker_contracts::offer::QuoteTerms;
use striker_contracts::offer::RenewTerms;
use striker_contracts::offer::MAX_FEE;
use striker_contracts::Operator;

fn invalid(m: impl Into<String>) -> Rejection {
    reject(400, "invalid_offer", m)
}

/// A submission whose terms and quote signature check out; its coin is not resolved yet.
#[derive(Debug)]
pub struct VerifiedOffer {
    pub offer: Offer,
    pub asset: AssetId,
    pub quote: Quote,
    pub message: Vec<u8>,
    pub signature: schnorr::Signature,
}

/// Checks a submission against Striker's own terms (its renew key and `renew_window`, the
/// operator) and the maker's quote signature. `now_secs`: the quote must outlive the matching
/// margin.
pub fn verify_submission(
    sub: &wire::OfferSubmission,
    striker: &PublicKey,
    renew_window: i64,
    operator: Operator,
    network: Network,
    now_secs: u64,
) -> Result<VerifiedOffer, Rejection> {
    let maker = XOnlyPublicKey::from_str(&sub.maker).map_err(|e| invalid(format!("maker: {e}")))?;
    let epoch = parse_amount(&sub.epoch).ok_or_else(|| invalid("epoch: not a number"))?;
    let asset = AssetId::from_str(&sub.asset).map_err(|e| invalid(format!("asset: {e}")))?;
    let renew_striker = PublicKey::from_str(&sub.renew.striker)
        .map_err(|e| invalid(format!("renew.striker: {e}")))?;
    if &renew_striker != striker {
        return Err(invalid("renew.striker is not this Striker's cosigner key"));
    }
    if sub.renew.window != renew_window.to_string() {
        return Err(invalid(format!("renew.window must be {renew_window}")));
    }
    // The maker's cap on what a renewal may pay arkd; the covenant enforces it, Striker only
    // needs it to derive the address.
    let max_fee = parse_amount(&sub.renew.max_fee)
        .filter(|f| *f <= MAX_FEE)
        .ok_or_else(|| invalid(format!("renew.maxFee: not an amount up to {MAX_FEE}")))?;
    let q = &sub.quote;
    if q.side != SIDE.function() {
        return Err(reject(
            400,
            "unsupported",
            format!("only {} quotes are served", SIDE.function()),
        ));
    }
    let amount = |s: &str, what: &str| {
        parse_amount(s).ok_or_else(|| invalid(format!("quote.{what}: not an amount")))
    };
    let quote = Quote {
        side: SIDE,
        rate_num: amount(&q.rate.num, "rate.num")?,
        rate_den: amount(&q.rate.den, "rate.den")?,
        floor: amount(&q.floor, "floor")?,
        min_fill: amount(&q.min_fill, "minFill")?,
        expiry: amount(&q.expiry, "expiry")?,
    };
    if quote.expiry <= now_secs.saturating_add(EXPIRY_MARGIN_SECS) {
        return Err(reject(
            400,
            "quote_expired",
            format!("the quote must outlive now + {EXPIRY_MARGIN_SECS} s"),
        ));
    }
    let message = encode_quote(&quote).map_err(|e| invalid(format!("quote: {e}")))?;
    if hex::encode(&message) != q.message.to_lowercase() {
        return Err(invalid("quote.message does not encode the quote's fields"));
    }
    let terms = QuoteTerms {
        maker,
        epoch,
        asset: asset.to_string(),
    };
    let digest =
        quote_digest(&terms, SIDE, &message).map_err(|e| invalid(format!("quote: {e}")))?;
    let signature = hex::decode(&q.signature)
        .ok()
        .and_then(|b| schnorr::Signature::from_slice(&b).ok())
        .ok_or_else(|| invalid("quote.signature: not a BIP340 signature"))?;
    Secp256k1::verification_only()
        .verify_schnorr(&signature, &Message::from_digest(digest), &maker)
        .map_err(|_| reject(401, "unauthorized", "the quote is not signed by the maker"))?;
    let offer = Offer::new(
        terms,
        RenewTerms {
            striker: *striker,
            renew_window,
            max_fee,
        },
        operator,
        network,
    )
    .map_err(|e| invalid(format!("offer: {e}")))?;
    Ok(VerifiedOffer {
        offer,
        asset,
        quote,
        message,
        signature,
    })
}

impl Striker {
    /// Rests a maker's offer, or replaces the quote of one already resting (only by a quote that
    /// expires later). `Ok((true, _))`: a new offer.
    pub async fn submit_offer(
        &self,
        sub: &wire::OfferSubmission,
    ) -> Result<(bool, wire::BookOffer), Rejection> {
        let operator = Operator {
            key: self.info.signer_pk.x_only_public_key().0,
            exit_delay_seconds: ark::exit_delay_seconds(&self.info)
                .map_err(|e| reject(500, "internal", e.0))?,
        };
        let v = verify_submission(
            sub,
            &self.keypair.public_key(),
            self.config.renew.window_secs,
            operator,
            self.info.network,
            ark::now_ms() / 1000,
        )?;
        let script = v.offer.instance.script_pubkey();

        // A quote update for an offer Striker holds keeps the coin Striker tracks through its
        // fills.
        {
            let mut st = lock(&self.state);
            if let Some(o) = st
                .offers
                .iter_mut()
                .find(|o| o.offer.instance.script_pubkey() == script)
            {
                // The same quote again (e.g. a maker that missed its offer in the book while it
                // was being renewed): nothing changes.
                if v.signature == o.signature {
                    return Ok((false, o.wire()));
                }
                if v.quote.expiry <= o.quote.expiry {
                    return Err(reject(
                        409,
                        "stale_quote",
                        "a quote must expire later than the one it replaces",
                    ));
                }
                o.quote = v.quote;
                o.message = v.message;
                o.signature = v.signature;
                let out = o.wire();
                let asset = o.asset;
                self.publish_book(&st.offers, &asset);
                drop(st);
                self.log(format!("offer {} re-quoted", out.maker));
                return Ok((false, out));
            }
        }

        // A new offer: its coin is the largest unspent one at the offer's address.
        let address = v.offer.instance.address();
        let coin = self
            .indexer
            .vtxos(Query::Addresses(&[address]))
            .await
            .map_err(|e| reject(502, "indexer", e.0))?
            .into_iter()
            .filter(|c| c.script == script && !c.is_spent && !c.is_swept)
            .max_by_key(|c| (units_of(&c.assets, &v.asset), c.amount))
            .ok_or_else(|| {
                reject(
                    404,
                    "unknown_coin",
                    "no unspent coin at the offer's address",
                )
            })?;
        let outpoint: OutPoint = coin.outpoint;
        let prev_tx = ark::prev_txs(&self.client, &[outpoint])
            .await
            .map_err(|e| reject(502, "indexer", e.0))?
            .remove(&outpoint.txid)
            .ok_or_else(|| reject(502, "indexer", "the offer coin's transaction is unknown"))?;
        let resting = RestingOffer {
            offer: v.offer,
            asset: v.asset,
            quote: v.quote,
            message: v.message,
            signature: v.signature,
            coin: outpoint,
            sats: coin.amount.to_sat(),
            units: units_of(&coin.assets, &v.asset),
            prev_tx,
            expires_at: u64::try_from(coin.expires_at).ok().filter(|e| *e > 0),
            renewing: false,
        };
        let out = resting.wire();
        {
            let mut st = lock(&self.state);
            // Another submission for the same offer may have won the race while we were on the
            // indexer.
            if st
                .offers
                .iter()
                .any(|o| o.offer.instance.script_pubkey() == script)
            {
                return Err(reject(
                    409,
                    "stale_quote",
                    "the offer was submitted concurrently",
                ));
            }
            st.offers.push(resting);
            self.publish_book(&st.offers, &v.asset);
        }
        self.log(format!("offer {} resting at {outpoint}", out.maker));
        // Best effort: the background flush retries, and a maker re-submits an offer that a
        // restarted Striker does not show.
        if let Err(e) = self.flush().await {
            self.log(format!("offer {}: not stored yet: {e}", out.maker));
        }
        Ok((true, out))
    }

    /// Publishes the asset's book to its subscribers.
    pub(crate) fn publish_book(&self, offers: &[RestingOffer], asset: &AssetId) {
        let offers = offers
            .iter()
            .filter(|o| !o.renewing && &o.asset == asset)
            .map(RestingOffer::wire)
            .collect();
        self.hub
            .publish(&book_topic(asset), &ServerMessage::Book { offers });
    }
}

/// Units of `asset` a coin holds.
pub(crate) fn units_of(assets: &[ark_core::server::Asset], asset: &AssetId) -> u64 {
    assets
        .iter()
        .filter(|a| &a.asset_id == asset)
        .map(|a| a.amount)
        .sum()
}
