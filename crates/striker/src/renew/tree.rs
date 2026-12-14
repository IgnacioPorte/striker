//! Checks on a batch before Striker co-signs it for a renewal (the TS SDK's `validateVtxoTxGraph`
//! and `validateBatchRecipients`):
//!
//! - the tree is rooted in output 0 of the commitment transaction;
//! - every transaction spends one output of its parent, and its outputs add up to that output;
//! - every output a tree transaction spends (and the batch output) pays the aggregate key of the
//!   spending transaction's cosigners, tweaked with the operator's sweep leaf, so nobody but the
//!   cosigners (Striker among them) can move it before expiry;
//! - a leaf pays the renewed coin: the offer's script, the expected sats, and the offer's asset
//!   units, per the leaf's asset packet.

use crate::error::Context;
use crate::Result;
use ark_core::asset::packet::Packet;
use ark_core::asset::AssetId;
use ark_core::batch::aggregate_cosigner_pk;
use ark_core::batch::extract_cosigner_pks_from_vtxo_psbt;
use ark_core::TreeTxOutputScript;
use ark_core::TxGraph;
use bitcoin::key::Secp256k1;
use bitcoin::secp256k1::PublicKey;
use bitcoin::Amount;
use bitcoin::OutPoint;
use bitcoin::Psbt;
use bitcoin::ScriptBuf;
use bitcoin::Sequence;
use bitcoin::Transaction;
use bitcoin::XOnlyPublicKey;

/// What the batch must pay for the renewal to count.
pub struct Expected<'a> {
    pub script: &'a ScriptBuf,
    pub sats: u64,
    /// The asset and units the renewed coin carries (`None`: sats only).
    pub asset: Option<(AssetId, u64)>,
}

/// The renewed coin as the batch tree creates it.
#[derive(Debug, Clone)]
pub struct Found {
    pub outpoint: OutPoint,
    /// The leaf transaction that creates it (for the `prevarktx` field of later spends).
    pub leaf: Transaction,
}

/// Checks the tree Striker is asked to co-sign (see the module docs) and returns the renewed coin.
pub fn check(
    graph: &TxGraph,
    commitment: &Psbt,
    batch_expiry: Sequence,
    operator: XOnlyPublicKey,
    cosigner: &PublicKey,
    expected: &Expected,
) -> Result<Found> {
    let txs = graph.as_map();
    let commitment_txid = commitment.unsigned_tx.compute_txid();
    let batch_output = commitment
        .unsigned_tx
        .output
        .first()
        .context("tree: the commitment tx has no batch output")?;
    let root = graph.root();
    let root_txid = root.unsigned_tx.compute_txid();
    let sweep = TreeTxOutputScript::new(batch_expiry, operator);
    let secp = Secp256k1::new();

    for (txid, psbt) in &txs {
        let tx = &psbt.unsigned_tx;
        let [input] = tx.input.as_slice() else {
            return Err(crate::Error(format!(
                "tree: {txid} has {} inputs",
                tx.input.len()
            )));
        };
        let spent = if *txid == root_txid {
            if input.previous_output != OutPoint::new(commitment_txid, 0) {
                return Err(crate::Error::msg(
                    "tree: the root does not spend the commitment tx's batch output",
                ));
            }
            batch_output
        } else {
            let parent = txs
                .get(&input.previous_output.txid)
                .context(format!("tree: {txid} spends no transaction of the tree"))?;
            usize::try_from(input.previous_output.vout)
                .ok()
                .and_then(|v| parent.unsigned_tx.output.get(v))
                .context(format!("tree: {txid} spends a missing output"))?
        };
        let total = tx
            .output
            .iter()
            .try_fold(Amount::ZERO, |s, o| s.checked_add(o.value))
            .context("tree: output sum overflows")?;
        if total != spent.value {
            return Err(crate::Error(format!(
                "tree: {txid} pays {total} out of {}",
                spent.value
            )));
        }
        let cosigners = extract_cosigner_pks_from_vtxo_psbt(psbt).context("tree: cosigner keys")?;
        if !cosigners.contains(cosigner) {
            return Err(crate::Error(format!(
                "tree: Striker is not a cosigner of {txid}"
            )));
        }
        let aggregate = aggregate_cosigner_pk(&cosigners).context("tree: cosigners' key")?;
        if spent.script_pubkey != sweep.script_pubkey(&secp, aggregate) {
            return Err(crate::Error(format!(
                "tree: the output {txid} spends is not locked to its cosigners"
            )));
        }
    }

    for leaf in graph.leaves() {
        let tx = &leaf.unsigned_tx;
        let txid = tx.compute_txid();
        let assets = asset_outputs(tx)?;
        for (vout, out) in tx.output.iter().enumerate() {
            if &out.script_pubkey != expected.script || out.value.to_sat() != expected.sats {
                continue;
            }
            let vout = u16::try_from(vout).context("tree: output index")?;
            let held: Vec<(AssetId, u64)> = assets
                .iter()
                .filter(|(_, v, _)| *v == vout)
                .map(|(a, _, n)| (*a, *n))
                .collect();
            let wanted: Vec<(AssetId, u64)> = expected.asset.into_iter().collect();
            if held == wanted {
                return Ok(Found {
                    outpoint: OutPoint::new(txid, u32::from(vout)),
                    leaf: tx.clone(),
                });
            }
        }
    }
    Err(crate::Error::msg(
        "tree: no leaf pays the renewed coin (script, sats and assets)",
    ))
}

/// Every (asset, output index, amount) the transaction's asset packet assigns. An issuance (a
/// group without an asset id) creates a new asset, never the offer's, so it is left out.
pub fn asset_outputs(tx: &Transaction) -> Result<Vec<(AssetId, u16, u64)>> {
    let Some(packet) = Packet::from_tx(tx).context("asset packet")? else {
        return Ok(vec![]);
    };
    Ok(outputs_of(&packet))
}

fn outputs_of(packet: &Packet) -> Vec<(AssetId, u16, u64)> {
    packet
        .groups
        .iter()
        .filter_map(|g| g.asset_id.map(|id| (id, g)))
        .flat_map(|(id, g)| {
            g.outputs
                .iter()
                .map(move |o| (id, o.output_index, o.amount))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use ark_core::asset::packet::AssetGroup;
    use ark_core::asset::packet::AssetInput;
    use ark_core::asset::packet::AssetOutput;
    use ark_core::asset::packet::AssetRef;
    use ark_core::asset::packet::Packet;
    use std::str::FromStr;

    fn usd() -> AssetId {
        AssetId::from_str(&format!("{}0100", "ab".repeat(32))).expect("asset id")
    }

    #[test]
    fn lists_the_outputs_of_existing_assets() {
        let packet = Packet {
            groups: vec![
                AssetGroup {
                    asset_id: Some(usd()),
                    control_asset: None,
                    metadata: None,
                    inputs: vec![AssetInput {
                        input_index: 1,
                        amount: 500,
                        intent_txid: None,
                    }],
                    outputs: vec![
                        AssetOutput {
                            output_index: 0,
                            amount: 300,
                        },
                        AssetOutput {
                            output_index: 2,
                            amount: 200,
                        },
                    ],
                },
                AssetGroup {
                    asset_id: None,
                    control_asset: Some(AssetRef::ByGroup(0)),
                    metadata: Some(vec![("ticker".into(), "X".into())]),
                    inputs: vec![],
                    outputs: vec![AssetOutput {
                        output_index: 1,
                        amount: 7,
                    }],
                },
            ],
        };
        assert_eq!(outputs_of(&packet), vec![(usd(), 0, 300), (usd(), 2, 200)]);
    }
}
