//! The renewal driver: moves one offer coin into a new arkd batch through the offer's `renew`
//! function, with Striker as the batch's only cosigner (contracts/offer.ark). A Rust port of
//! harness/tests/30-renew.test.ts and of ts-sdk's `renewProgramContractOutputs`, on ark-core's
//! batch primitives and ark-grpc, modelled on rust-sdk's private `join_next_batch`.
//!
//! Safeguards, as in ts-sdk `renew.ts`:
//! - the event stream (filtered by Striker's cosigner key and the coin) is open before the intent
//!   is registered, so a batch that starts meanwhile is not missed;
//! - the delete proof is signed up front, and the intent deleted on any failure before the forfeits
//!   go out;
//! - once the forfeits are out, the driver waits for the batch to finalize or fail: the coin may be
//!   renewed either way ([`Failure::Unknown`]);
//! - the tree is checked against the renewed coin before Striker co-signs it ([`super::tree`]);
//! - events of batches the intent is not in are ignored (rust-sdk PR #279).
//!
//! Fees: arkd's fee for an intent is Σin − Σout, and the offer lets a renewal pay at most its
//! `maxFee`. The driver asks arkd what the renewal costs (`EstimateIntentFee`, which runs the
//! renew function like a registration) and pays exactly that, never more; above `maxFee` it
//! refuses ([`Failure::FeeAboveMax`]). Should arkd still refuse the registration naming a higher
//! minimum (its clock moved on), the driver pays that, within `maxFee`.

use super::tree;
use crate::error::Context;
use crate::Result;
use ark_core::asset::packet::add_asset_packet_to_psbt;
use ark_core::asset::packet::AssetGroup;
use ark_core::asset::packet::AssetInput;
use ark_core::asset::packet::AssetOutput;
use ark_core::asset::packet::Packet as AssetPacket;
use ark_core::asset::AssetId;
use ark_core::batch::aggregate_nonces;
use ark_core::batch::create_and_sign_forfeit_txs;
use ark_core::batch::generate_nonce_tree;
use ark_core::batch::sign_batch_tree_tx;
use ark_core::batch::NonceKps;
use ark_core::intent;
use ark_core::intent::Intent;
use ark_core::intent::IntentMessage;
use ark_core::introspector::packet as introspector_packet;
use ark_core::introspector::packet::IntrospectorEntry;
use ark_core::server::Asset;
use ark_core::server::BatchTreeEventType;
use ark_core::server::Info;
use ark_core::server::PartialSigTree;
use ark_core::server::StreamEvent;
use ark_core::TxGraph;
use ark_core::TxGraphChunk;
use bitcoin::absolute;
use bitcoin::hashes::sha256;
use bitcoin::hashes::Hash;
use bitcoin::hex::DisplayHex;
use bitcoin::key::Keypair;
use bitcoin::secp256k1::rand::rngs::OsRng;
use bitcoin::secp256k1::Secp256k1;
use bitcoin::transaction::Version;
use bitcoin::Amount;
use bitcoin::OutPoint;
use bitcoin::Psbt;
use bitcoin::Sequence;
use bitcoin::Transaction;
use bitcoin::TxOut;
use bitcoin::Txid;
use bitcoin::Witness;
use futures::StreamExt;
use std::collections::HashMap;
use std::time::Duration;
use striker_contracts::offer::Offer;
use tokio::time::Instant;

/// How long arkd may take to open the event stream.
const STREAM_START_TIMEOUT: Duration = Duration::from_secs(10);

/// An offer coin to renew.
#[derive(Debug, Clone)]
pub struct Target {
    pub offer: Offer,
    pub asset: AssetId,
    pub coin: OutPoint,
    pub sats: u64,
    pub units: u64,
}

/// A renewal that settled: the coin's new outpoint and what it holds.
#[derive(Debug, Clone)]
pub struct Renewed {
    pub intent_id: String,
    pub commitment_txid: Txid,
    pub coin: OutPoint,
    /// The renewed coin's sats: the old coin's less `fee`.
    pub sats: u64,
    pub fee: u64,
    /// The batch-tree leaf that creates the coin (its `prevarktx` for later spends).
    pub leaf: Transaction,
    /// The batch's VTXO lifetime, in seconds (from its relative expiry).
    pub lifetime_secs: Option<u64>,
}

/// Why a renewal did not complete.
#[derive(Debug)]
pub enum Failure {
    /// arkd charges more than the offer lets a renewal pay: nothing was registered.
    FeeAboveMax { fee: u64, max_fee: u64 },
    /// The coin was not renewed, and the intent was deleted (or never registered). If the
    /// deletion itself failed, the error says so; arkd then drops the intent at its next batch.
    NotRenewed(crate::Error),
    /// The forfeits went out but the batch's outcome was not seen: the coin may have been
    /// renewed. The caller asks the indexer.
    Unknown(crate::Error),
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Failure::FeeAboveMax { fee, max_fee } => {
                write!(
                    f,
                    "arkd charges {fee} sats, above the offer's maxFee {max_fee}"
                )
            }
            Failure::NotRenewed(e) => write!(f, "not renewed: {e}"),
            Failure::Unknown(e) => write!(f, "outcome unknown after forfeiting: {e}"),
        }
    }
}

/// Milestones, for the caller's renewal record.
#[derive(Debug, Clone)]
pub enum Progress {
    Registered { intent_id: String, fee: u64 },
    Forfeiting { batch_id: String },
}

/// What a renewal may pay arkd: exactly `fee`, if the offer allows it and the coin stays above
/// dust; otherwise the refusal.
pub fn check_fee(fee: u64, max_fee: u64, sats: u64, dust: u64) -> Result<u64, Failure> {
    if fee > max_fee {
        return Err(Failure::FeeAboveMax { fee, max_fee });
    }
    match sats.checked_sub(fee) {
        Some(left) if left >= dust => Ok(fee),
        _ => Err(Failure::NotRenewed(crate::Error(format!(
            "a fee of {fee} sats leaves the {sats}-sat coin below dust ({dust})"
        )))),
    }
}

/// The minimum fee in arkd's refusal of an intent that pays too little
/// (`INTENT_INSUFFICIENT_FEE: got <n> min expected <m>`).
pub fn insufficient_fee(error: &str) -> Option<u64> {
    let rest = &error[error.find("min expected ")? + "min expected ".len()..];
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    digits.parse().ok()
}

/// A relative expiry in seconds (blocks counted at 600 s).
pub fn sequence_secs(s: Sequence) -> Option<u64> {
    match s.to_relative_lock_time()? {
        bitcoin::relative::LockTime::Time(t) => Some(u64::from(t.value()) * 512),
        bitcoin::relative::LockTime::Blocks(b) => Some(u64::from(b.value()) * 600),
    }
}

pub struct Driver<'a> {
    pub client: &'a ark_grpc::Client,
    pub info: &'a Info,
    /// Striker's key: in the renew leaf (x-only) and the batch's only cosigner (compressed).
    pub keypair: &'a Keypair,
    /// How long to wait for the batch to take the intent and settle, and again after forfeiting.
    pub timeout: Duration,
}

impl Driver<'_> {
    /// Renews `t`, paying arkd's estimated fee if the offer's `maxFee` allows it.
    pub async fn renew(
        &self,
        t: &Target,
        progress: &(dyn Fn(Progress) + Send + Sync),
    ) -> Result<Renewed, Failure> {
        let max_fee = t.offer.renew_terms.max_fee;
        let dust = self.info.dust.to_sat();
        let not = Failure::NotRenewed;

        // Subscribed before registering: a batch started meanwhile would otherwise go unseen.
        let cosigner = self.keypair.public_key();
        let topics = vec![
            cosigner.serialize().to_lower_hex_string(),
            t.coin.to_string(),
        ];
        let mut stream = self
            .client
            .get_event_stream(topics)
            .await
            .context("arkd event stream")
            .map_err(not)?;
        loop {
            match tokio::time::timeout(STREAM_START_TIMEOUT, stream.next()).await {
                Ok(Some(Ok(StreamEvent::StreamStarted(_)))) => break,
                Ok(Some(Ok(_))) => continue,
                Ok(Some(Err(e))) => return Err(not(crate::Error(format!("event stream: {e}")))),
                Ok(None) => return Err(not(crate::Error::msg("event stream closed"))),
                Err(_) => return Err(not(crate::Error::msg("event stream did not start"))),
            }
        }

        let estimate = self.proof(t, 0, estimate_message(cosigner)).map_err(not)?;
        let estimated = self
            .client
            .estimate_fees(estimate)
            .await
            .context("arkd fee estimate")
            .map_err(not)?
            .to_sat();
        let mut fee = check_fee(u64::try_from(estimated).unwrap_or(0), max_fee, t.sats, dust)?;
        let delete = self.delete_proof(t).map_err(not)?;
        let intent_id = loop {
            let register = self
                .proof(t, fee, register_message(cosigner))
                .map_err(not)?;
            match self.client.register_intent(register).await {
                Ok(id) => break id,
                Err(e) => {
                    let text = e.to_string();
                    match insufficient_fee(&text) {
                        Some(min) if min > fee => fee = check_fee(min, max_fee, t.sats, dust)?,
                        _ => return Err(not(crate::Error(format!("register intent: {text}")))),
                    }
                }
            }
        };
        progress(Progress::Registered {
            intent_id: intent_id.clone(),
            fee,
        });

        let mut forfeited = false;
        let outcome = self
            .join(t, fee, &intent_id, &mut stream, &mut forfeited, progress)
            .await;
        match outcome {
            Ok((commitment_txid, found, lifetime_secs)) => Ok(Renewed {
                intent_id,
                commitment_txid,
                coin: found.outpoint,
                sats: t.sats - fee,
                fee,
                leaf: found.leaf,
                lifetime_secs,
            }),
            Err(e) if forfeited => Err(Failure::Unknown(e)),
            Err(e) => {
                // An intent left registered holds the coin until arkd's next batch drops it.
                let deleted = self.client.delete_intent(delete).await;
                Err(not(match deleted {
                    Ok(()) => e,
                    Err(d) => crate::Error(format!("{e} (intent not deleted: {d})")),
                }))
            }
        }
    }

    /// The intent proof spending `t.coin` through the renew leaf into one renewed output, `fee`
    /// sats short, plus the extension (asset packet, Arkade script packet), signed by Striker.
    fn proof(&self, t: &Target, fee: u64, message: IntentMessage) -> Result<Intent> {
        let renewed = TxOut {
            value: Amount::from_sat(t.sats - fee),
            script_pubkey: t.offer.instance.script_pubkey(),
        };
        let outputs = vec![
            intent::Output::Offchain(renewed),
            intent::Output::AssetPacket(self.extension(t)?),
        ];
        self.sign(t, outputs, message).context("intent proof")
    }

    /// An intent proof spending `t.coin` through the renew leaf into `outputs`, signed by Striker.
    fn sign(
        &self,
        t: &Target,
        outputs: Vec<intent::Output>,
        message: IntentMessage,
    ) -> Result<Intent> {
        let input = self.input(t)?;
        let secp = Secp256k1::new();
        let keypair = self.keypair;
        intent::make_intent(
            |_, msg| {
                let sig = secp.sign_schnorr(&msg, keypair);
                Ok(vec![(sig, keypair.x_only_public_key().0)])
            },
            |_, _| Err(ark_core::Error::ad_hoc("a renewal has no onchain input")),
            vec![input],
            outputs,
            message,
        )
        .context("intent proof")
    }

    /// The offer coin as a proof input spending the renew leaf.
    fn input(&self, t: &Target) -> Result<intent::Input> {
        let instance = &t.offer.instance;
        let script = instance.script_pubkey();
        let assets = if t.units > 0 {
            vec![Asset {
                asset_id: t.asset,
                amount: t.units,
            }]
        } else {
            vec![]
        };
        Ok(intent::Input::new(
            t.coin,
            Sequence::MAX,
            None,
            TxOut {
                value: Amount::from_sat(t.sats),
                script_pubkey: script,
            },
            instance.leaves.iter().map(|(_, s)| s.clone()).collect(),
            instance.leaf("renew").context("renew leaf")?,
            false,
            false,
            assets,
        ))
    }

    /// The proof withdrawing a registered renewal of `t.coin`: the renew leaf admits a `delete`
    /// whose only output is the packet carrying the renew script (contracts/offer.ark).
    fn delete_proof(&self, t: &Target) -> Result<Intent> {
        self.sign(
            t,
            vec![intent::Output::AssetPacket(self.packets(t, false)?)],
            IntentMessage::Delete { expire_at: 0 },
        )
        .context("delete proof")
    }

    /// The proof's extension output: proof input 1 (the coin; input 0 is the BIP322 message
    /// input) keeps its units at output 0, and arkd runs the renew script on input 1.
    fn extension(&self, t: &Target) -> Result<TxOut> {
        self.packets(t, true)
    }

    /// An extension output with the Arkade script packet for input 1 and, with `assets`, the
    /// asset packet moving the coin's units to output 0.
    fn packets(&self, t: &Target, assets: bool) -> Result<TxOut> {
        let mut psbt = Psbt::from_unsigned_tx(Transaction {
            version: Version::TWO,
            lock_time: absolute::LockTime::ZERO,
            input: vec![],
            output: vec![],
        })
        .context("extension")?;
        if assets && t.units > 0 {
            add_asset_packet_to_psbt(
                &mut psbt,
                &AssetPacket {
                    groups: vec![AssetGroup {
                        asset_id: Some(t.asset),
                        control_asset: None,
                        metadata: None,
                        inputs: vec![AssetInput {
                            input_index: 1,
                            amount: t.units,
                            intent_txid: None,
                        }],
                        outputs: vec![AssetOutput {
                            output_index: 0,
                            amount: t.units,
                        }],
                    }],
                },
            )
            .context("asset packet")?;
        }
        introspector_packet::add_packet_to_psbt(
            &mut psbt,
            &introspector_packet::Packet {
                entries: vec![IntrospectorEntry {
                    vin: 1,
                    script: t.offer.renew_script().clone(),
                    witness: Witness::new(),
                }],
            },
        )
        .context("arkade script packet")?;
        psbt.unsigned_tx
            .output
            .into_iter()
            .next()
            .context("extension output")
    }

    /// Follows the batch that takes the intent, as its only interested cosigner, to the end.
    /// Returns the commitment txid, the renewed coin and the batch's VTXO lifetime.
    async fn join(
        &self,
        t: &Target,
        fee: u64,
        intent_id: &str,
        stream: &mut (impl futures::Stream<Item = Result<StreamEvent, ark_grpc::Error>> + Unpin),
        forfeited: &mut bool,
        progress: &(dyn Fn(Progress) + Send + Sync),
    ) -> Result<(Txid, tree::Found, Option<u64>)> {
        let cosigner = self.keypair.public_key();
        let own_xonly = cosigner.x_only_public_key().0;
        let intent_hash = sha256::Hash::hash(intent_id.as_bytes())
            .as_byte_array()
            .to_lower_hex_string();
        let operator = self.info.forfeit_pk.x_only_public_key().0;
        let expected_script = t.offer.instance.script_pubkey();
        let expected = tree::Expected {
            script: &expected_script,
            sats: t.sats - fee,
            asset: (t.units > 0).then_some((t.asset, t.units)),
        };
        let input = intent::Input::new(
            t.coin,
            Sequence::MAX,
            None,
            TxOut {
                value: Amount::from_sat(t.sats),
                script_pubkey: expected_script.clone(),
            },
            t.offer
                .instance
                .leaves
                .iter()
                .map(|(_, s)| s.clone())
                .collect(),
            t.offer.instance.leaf("renew").context("renew leaf")?,
            false,
            false,
            vec![],
        );

        let mut deadline = Instant::now() + self.timeout;
        let mut batch: Option<(String, Sequence)> = None;
        let mut vtxo_chunks: Vec<TxGraphChunk> = vec![];
        let mut connector_chunks: Vec<TxGraphChunk> = vec![];
        let mut graph: Option<TxGraph> = None;
        let mut commitment: Option<Psbt> = None;
        let mut nonces: Option<NonceKps> = None;
        let mut aggregated = HashMap::new();
        let mut found: Option<tree::Found> = None;
        let mut rng = OsRng;

        loop {
            let event = match tokio::time::timeout_at(deadline, stream.next()).await {
                Err(_) => {
                    return Err(crate::Error::msg(match batch {
                        None => "no batch took the intent in time",
                        Some(_) => "the batch did not finish in time",
                    }))
                }
                Ok(None) => return Err(crate::Error::msg("event stream closed")),
                Ok(Some(Err(e))) => return Err(crate::Error(format!("event stream: {e}"))),
                Ok(Some(Ok(e))) => e,
            };
            let ours = |id: &str| batch.as_ref().is_some_and(|(b, _)| b == id);
            match event {
                StreamEvent::BatchStarted(e) => {
                    if batch.is_some() || !e.intent_id_hashes.contains(&intent_hash) {
                        continue;
                    }
                    self.client
                        .confirm_registration(intent_id.to_string())
                        .await
                        .context("confirm registration")?;
                    batch = Some((e.id, e.batch_expiry));
                }
                StreamEvent::TreeTx(e) if ours(&e.id) => match e.batch_tree_event_type {
                    BatchTreeEventType::Vtxo => vtxo_chunks.push(e.tx_graph_chunk),
                    BatchTreeEventType::Connector => connector_chunks.push(e.tx_graph_chunk),
                },
                StreamEvent::TreeSigningStarted(e) if ours(&e.id) => {
                    let expiry = batch.as_ref().map(|(_, x)| *x).context("batch expiry")?;
                    if !e.cosigners_pubkeys.contains(&cosigner) {
                        return Err(crate::Error::msg("Striker is not a cosigner of the batch"));
                    }
                    let g = TxGraph::new(std::mem::take(&mut vtxo_chunks)).context("vtxo tree")?;
                    found = Some(tree::check(
                        &g,
                        &e.unsigned_commitment_tx,
                        expiry,
                        operator,
                        &cosigner,
                        &expected,
                    )?);
                    let kps =
                        generate_nonce_tree(&mut rng, &g, cosigner, &e.unsigned_commitment_tx)
                            .context("nonces")?;
                    self.client
                        .submit_tree_nonces(&e.id, cosigner, kps.to_nonce_pks())
                        .await
                        .context("submit tree nonces")?;
                    nonces = Some(kps);
                    graph = Some(g);
                    commitment = Some(e.unsigned_commitment_tx);
                }
                StreamEvent::TreeNonces(e) if ours(&e.id) => {
                    let (Some(g), Some(kps), Some(c), Some((_, expiry))) =
                        (&graph, nonces.as_mut(), &commitment, &batch)
                    else {
                        continue;
                    };
                    if !e.nonces.0.contains_key(&own_xonly) {
                        continue;
                    }
                    aggregated.insert(e.txid, aggregate_nonces(e.nonces));
                    if aggregated.len() < g.nb_of_nodes() {
                        continue;
                    }
                    let mut sigs = PartialSigTree::default();
                    for txid in g.as_map().keys() {
                        let agg = aggregated.get(txid).context("aggregated nonce")?;
                        let s = sign_batch_tree_tx(
                            *txid,
                            *expiry,
                            operator,
                            self.keypair,
                            *agg,
                            g,
                            c,
                            kps,
                        )
                        .context("sign tree")?;
                        sigs.0.extend(s.0);
                    }
                    self.client
                        .submit_tree_signatures(&e.id, cosigner, sigs)
                        .await
                        .context("submit tree signatures")?;
                }
                StreamEvent::BatchFinalization(e) if ours(&e.id) => {
                    let validated = commitment
                        .as_ref()
                        .map(|c| c.unsigned_tx.compute_txid())
                        .context("finalization before tree signing")?;
                    if e.commitment_tx.unsigned_tx.compute_txid() != validated {
                        return Err(crate::Error::msg(
                            "the commitment tx to finalize is not the one whose tree was checked",
                        ));
                    }
                    let connectors = TxGraph::new(std::mem::take(&mut connector_chunks))
                        .context("connectors")?;
                    let root = &connectors.root().unsigned_tx;
                    if root.input.first().map(|i| i.previous_output)
                        != Some(OutPoint::new(validated, 1))
                    {
                        return Err(crate::Error::msg(
                            "the connector tree is not rooted in the commitment tx",
                        ));
                    }
                    let secp = Secp256k1::new();
                    let keypair = self.keypair;
                    let forfeits = create_and_sign_forfeit_txs(
                        |_, msg| {
                            let sig = secp.sign_schnorr(&msg, keypair);
                            Ok(vec![(sig, keypair.x_only_public_key().0)])
                        },
                        std::slice::from_ref(&input),
                        &connectors.leaves(),
                        &self.info.forfeit_address,
                        self.info.dust,
                    )
                    .context("forfeit")?;
                    // From here the batch may commit without us: wait for its outcome.
                    *forfeited = true;
                    progress(Progress::Forfeiting { batch_id: e.id });
                    deadline = Instant::now() + self.timeout;
                    self.client
                        .submit_signed_forfeit_txs(forfeits, None)
                        .await
                        .context("submit forfeits")?;
                }
                StreamEvent::BatchFinalized(e) if ours(&e.id) && *forfeited => {
                    let found = found.take().context("renewed coin")?;
                    let lifetime = batch.as_ref().and_then(|(_, x)| sequence_secs(*x));
                    return Ok((e.commitment_txid, found, lifetime));
                }
                StreamEvent::BatchFailed(e) if ours(&e.id) => {
                    return Err(crate::Error(format!("batch {} failed: {}", e.id, e.reason)));
                }
                // Another batch's events, heartbeats, or a step not reached.
                StreamEvent::StreamStarted(_)
                | StreamEvent::TreeTx(_)
                | StreamEvent::TreeSigningStarted(_)
                | StreamEvent::TreeNonces(_)
                | StreamEvent::TreeNoncesAggregated(_)
                | StreamEvent::TreeSignature(_)
                | StreamEvent::BatchFinalization(_)
                | StreamEvent::BatchFinalized(_)
                | StreamEvent::BatchFailed(_)
                | StreamEvent::Heartbeat => {}
            }
        }
    }
}

/// The registration's fields under arkd's fee-estimate type: the renew function checks both alike.
fn estimate_message(cosigner: bitcoin::secp256k1::PublicKey) -> IntentMessage {
    IntentMessage::EstimateIntentFee {
        onchain_output_indexes: vec![],
        valid_at: 0,
        expire_at: 0,
        own_cosigner_pks: vec![cosigner],
    }
}

fn register_message(cosigner: bitcoin::secp256k1::PublicKey) -> IntentMessage {
    IntentMessage::Register {
        onchain_output_indexes: vec![],
        valid_at: 0,
        expire_at: 0,
        own_cosigner_pks: vec![cosigner],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pays_the_fee_within_max_fee_only() {
        assert_eq!(check_fee(0, 0, 10_000, 330).ok(), Some(0));
        assert_eq!(check_fee(200, 1_000, 10_000, 330).ok(), Some(200));
        assert_eq!(check_fee(1_000, 1_000, 10_000, 330).ok(), Some(1_000));
        assert!(matches!(
            check_fee(1_001, 1_000, 10_000, 330),
            Err(Failure::FeeAboveMax {
                fee: 1_001,
                max_fee: 1_000
            })
        ));
        assert!(matches!(
            check_fee(1, 0, 10_000, 330),
            Err(Failure::FeeAboveMax { .. })
        ));
        // The renewed coin must stay at or above dust.
        assert!(check_fee(670, 1_000, 1_000, 330).is_ok());
        assert!(matches!(
            check_fee(671, 1_000, 1_000, 330),
            Err(Failure::NotRenewed(_))
        ));
    }

    #[test]
    fn reads_arkd_minimum_fee() {
        assert_eq!(
            insufficient_fee("INTENT_INSUFFICIENT_FEE (7): got 0 min expected 200"),
            Some(200)
        );
        assert_eq!(insufficient_fee("VTXO_ALREADY_SPENT"), None);
    }

    #[test]
    fn relative_expiry_in_seconds() {
        assert_eq!(
            sequence_secs(Sequence::from_seconds_ceil(86_528).expect("seq")),
            Some(86_528)
        );
        assert_eq!(sequence_secs(Sequence::from_height(144)), Some(86_400));
    }
}
