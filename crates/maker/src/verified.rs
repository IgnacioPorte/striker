//! Reconstruct one movement from the tracked predecessor, without consulting Striker.

use crate::store::OfferRow;
use crate::store::QuoteRow;
use crate::store::Store;
use crate::SIDE;
use ark_core::asset::AssetId;
use ark_core::introspector::packet;
use ark_core::server::ChainedTxType;
use ark_core::server::GetVtxosRequest;
use bitcoin::psbt::Psbt;
use bitcoin::secp256k1::Message;
use bitcoin::secp256k1::Secp256k1;
use bitcoin::taproot::LeafVersion;
use bitcoin::taproot::TapLeafHash;
use bitcoin::OutPoint;
use bitcoin::Txid;
use bitcoin::Witness;
use striker_common::ark;
use striker_common::error::Context;
use striker_common::indexer::Coin;
use striker_common::indexer::Indexer;
use striker_common::indexer::Query;
use striker_common::Error;
use striker_common::Result;
use striker_contracts::offer::encode_quote;
use striker_contracts::offer::quote_digest;
use striker_contracts::offer::Offer;
use striker_contracts::offer::Quote;

pub(crate) enum Spend {
    Fill {
        quote: QuoteRow,
        sats: u64,
        units: u64,
    },
    Renewal {
        commitment: Txid,
        fee: u64,
    },
}

pub(crate) struct Movement {
    pub old: OutPoint,
    pub new: OutPoint,
    pub remaining_sats: u64,
    pub remaining_units: u64,
    pub spend: Spend,
}

/// Depletion leaves a sats-only output on the same script.
fn units(coin: &Coin, asset: AssetId) -> Result<u64> {
    match coin.assets.as_slice() {
        [] => Ok(0),
        [a] if a.asset_id == asset && a.amount > 0 => Ok(a.amount),
        _ => Err(Error::msg("unexpected offer assets")),
    }
}

/// Include spent outputs: the next coin need not still be the head of the chain.
async fn history(client: &ark_grpc::Client, offer: &Offer) -> Result<Vec<Coin>> {
    let request = GetVtxosRequest::new_for_addresses(std::iter::once(offer.instance.address()));
    let response = client.list_vtxos(request).await.context("offer history")?;
    if response.page.is_some_and(|page| page.total > 1) {
        return Err(Error::msg("incomplete offer history"));
    }
    Ok(response.vtxos)
}

/// Pre-accounting stores followed the book, but retained the funding amounts, not the
/// remaining balance. Replay from the unique funding output, never from that book pointer.
pub(crate) async fn funding_coin(
    client: &ark_grpc::Client,
    offer: &Offer,
    asset: AssetId,
    row: &OfferRow,
) -> Result<OutPoint> {
    let coins = history(client, offer).await?;
    let mut matches = coins.iter().filter(|c| {
        c.script == offer.instance.script_pubkey()
            && c.outpoint.vout == 0
            && c.is_preconfirmed
            && c.amount.to_sat() == row.sats
            && units(c, asset).ok() == Some(row.units)
    });
    let first = matches.next().context("missing original funding coin")?;
    if matches.next().is_some() {
        return Err(Error::msg("ambiguous original funding coin"));
    }
    Ok(first.outpoint)
}

/// None means the exact stored position was found unspent. Missing evidence is an error:
/// the caller keeps the predecessor and retries without issuing quotes.
pub(crate) async fn observe(
    store: &Store,
    client: &ark_grpc::Client,
    indexer: &Indexer,
    offer: &Offer,
    asset: AssetId,
    row: &OfferRow,
) -> Result<Option<Movement>> {
    let old = row
        .coin
        .as_deref()
        .context("missing tracked coin")?
        .parse()
        .context("stored coin")?;
    let found = indexer.vtxos(Query::Outpoints(&[old])).await?;
    let [prev] = found.as_slice() else {
        return Err(Error::msg("missing tracked VTXO"));
    };
    if prev.outpoint != old
        || prev.script != offer.instance.script_pubkey()
        || prev.is_swept
        || prev.is_unrolled
        || prev.amount.to_sat() != row.sats
        || units(prev, asset)? != row.units
    {
        return Err(Error::msg("indexer does not confirm the tracked offer"));
    }
    if !prev.is_spent {
        return Ok(None);
    }
    let checkpoint = prev.spent_by.context("missing offer spender")?;
    match (prev.ark_txid, prev.settled_by) {
        (Some(txid), None) => {
            let txs = client
                .get_virtual_txs(vec![checkpoint.to_string(), txid.to_string()], None, None)
                .await
                .context("indexer virtual transactions")?
                .txs;
            let by_id = |id| txs.iter().find(|p| p.unsigned_tx.compute_txid() == id);
            let cp = by_id(checkpoint).context("checkpoint missing")?;
            let ark = by_id(txid).context("settlement transaction missing")?;
            let mut inputs = ark
                .unsigned_tx
                .input
                .iter()
                .enumerate()
                .filter(|(_, input)| input.previous_output == OutPoint::new(checkpoint, 0));
            let (i, _) = inputs.next().context("fill input missing")?;
            if !matches!(cp.unsigned_tx.input.as_slice(), [input] if input.previous_output == old)
                || inputs.next().is_some()
            {
                return Err(Error::msg("checkpoint does not link the offer coins"));
            }
            let new = OutPoint::new(txid, u32::try_from(i).context("fill index")?);
            // arkd can mark the input spent on acceptance. It projects the new VTXO only
            // on finalization (including one-shot submission). Require that exact output
            // and its chain head, never infer success from an empty pending set or timeout.
            let found = indexer.vtxos(Query::Outpoints(&[new])).await?;
            let [next] = found.as_slice() else {
                return Err(Error::msg("missing finalized change"));
            };
            let output = ark
                .unsigned_tx
                .output
                .get(i)
                .context("fill change missing")?;
            if next.outpoint != new
                || !next.is_preconfirmed
                || next.script != prev.script
                || output.script_pubkey != prev.script
                || output.value != next.amount
            {
                return Err(Error::msg("indexer does not confirm the paired change"));
            }
            let chain = client
                .get_vtxo_chain(Some(new), Some((1, 1)), None, None)
                .await
                .context("indexer change chain")?;
            let [head] = chain.chains.inner.as_slice() else {
                return Err(Error::msg("missing Ark change chain"));
            };
            if !matches!(head.tx_type, ChainedTxType::Ark)
                || head.txid != txid
                || !head.spends.contains(&checkpoint)
            {
                return Err(Error::msg("change chain does not link the checkpoint"));
            }
            let quote = verify_quote(store, cp, ark, i, offer).await?;
            if next.created_at <= 0 {
                return Err(Error::msg("missing change creation time"));
            }
            let remaining_units = units(next, asset)?;
            let remaining_sats = next.amount.to_sat();
            let Some((paid, sold)) = deltas(
                quote.quote,
                next.created_at as u64,
                (row.sats, row.units),
                (remaining_sats, remaining_units),
            ) else {
                let script = hex::encode(prev.script.as_bytes());
                return Err(store
                    .reject_fill(&script, new, "indexed fill inconsistent with quote")
                    .await?);
            };
            Ok(Some(Movement {
                old,
                new,
                remaining_sats,
                remaining_units,
                spend: Spend::Fill {
                    quote,
                    sats: paid,
                    units: sold,
                },
            }))
        }
        (None, Some(commitment)) => {
            let coins = history(client, offer).await?;
            let mut leaves = coins.iter().filter(|c| {
                c.script == prev.script
                    && !c.is_preconfirmed
                    && c.commitment_txids.as_slice() == [commitment]
            });
            let next = leaves.next().context("renewal output missing")?;
            let remaining_sats = next.amount.to_sat();
            let fee = row
                .sats
                .checked_sub(remaining_sats)
                .context("renewal balance increased")?;
            if leaves.next().is_some()
                || prev.expires_at <= 0
                || next.expires_at <= prev.expires_at
                || units(next, asset)? != row.units
                || fee > offer.renew_terms.max_fee
            {
                return Err(Error::msg("unconfirmed renewal or fee"));
            }
            Ok(Some(Movement {
                old,
                new: next.outpoint,
                remaining_sats,
                remaining_units: row.units,
                spend: Spend::Renewal { commitment, fee },
            }))
        }
        _ => Err(Error::msg("unidentified offer spend")),
    }
}

/// Actual sats in and asset units out. The rate is a lower bound, not an exact price.
fn deltas(q: Quote, created: u64, before: (u64, u64), after: (u64, u64)) -> Option<(u64, u64)> {
    let paid = after.0.checked_sub(before.0)?;
    let sold = before.1.checked_sub(after.1)?;
    (paid > 0
        && sold >= q.min_fill
        && after.1 >= q.floor
        && created < q.expiry
        && u128::from(paid) * u128::from(q.rate_den) >= u128::from(sold) * u128::from(q.rate_num))
    .then_some((paid, sold))
}

/// Bind this input to the buyBtc path and the maker's exact local quote, not just its price.
async fn verify_quote(
    store: &Store,
    cp: &Psbt,
    ark: &Psbt,
    i: usize,
    offer: &Offer,
) -> Result<QuoteRow> {
    let leaf = offer
        .instance
        .leaf_script(SIDE.function())
        .context("offer buyBtc leaf")?;
    let expected_leaf = TapLeafHash::from_script(leaf, LeafVersion::TapScript);
    if ark::leaf_hash(cp, 0)? != expected_leaf || ark::leaf_hash(ark, i)? != expected_leaf {
        return Err(Error::msg("not a buyBtc spend"));
    }
    let packet = packet::find_packet(&ark.unsigned_tx)
        .context("introspector packet")?
        .context("missing introspector packet")?;
    let mut entries = packet.entries.iter().filter(|e| usize::from(e.vin) == i);
    let entry = entries.next().context("no fill witness for this input")?;
    if entries.next().is_some() {
        return Err(Error::msg("ambiguous fill witness"));
    }
    // buyBtc's first argument (quoteSig) is on top. Use it only as a lookup key;
    // the complete ABI witness, signed message and signature must still verify below.
    let signature = entry.witness.last().context("missing quote signature")?;
    let terms = &offer.quote_terms;
    let quote = store
        .quote(&terms.asset, terms.epoch, Some(signature))
        .await?
        .context("no matching signed quote")?;
    let msg = encode_quote(&quote.quote).context("encode quote")?;
    let witness = offer
        .fill_witness(SIDE, &msg, &quote.signature)
        .context("expected fill witness")?;
    if msg != quote.message
        || entry.script != *offer.fill_script(SIDE)
        || entry.witness != Witness::from_slice(&witness)
    {
        return Err(Error::msg("indexed fill does not use this maker quote"));
    }
    let digest = quote_digest(&offer.quote_terms, SIDE, &msg).context("quote digest")?;
    Secp256k1::verification_only()
        .verify_schnorr(
            &quote.signature,
            &Message::from_digest(digest),
            &offer.quote_terms.maker,
        )
        .context("maker quote signature")?;
    Ok(quote)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compare_actual_deltas_to_the_original_terms() {
        let q = Quote {
            side: SIDE,
            rate_num: 3,
            rate_den: 2,
            floor: 10,
            min_fill: 3,
            expiry: 100,
        };
        let before = (100, 13);
        assert_eq!(deltas(q, 99, before, (105, 10)), Some((5, 3)));
        assert_eq!(deltas(q, 99, before, (110, 10)), Some((10, 3)));
        assert_eq!(deltas(q, 99, before, (104, 10)), None);
        assert_eq!(deltas(q, 99, before, (110, 11)), None);
        assert_eq!(deltas(q, 99, before, (110, 9)), None);
        assert_eq!(deltas(q, 100, before, (110, 10)), None);
        assert_eq!(deltas(q, 99, before, (99, 10)), None);
        assert_eq!(deltas(q, 99, before, (110, 14)), None);
    }
}
