//! Helpers around arkd (via `ark-grpc`) and Arkade transactions shared by the maker wallet and the
//! round engine.

use crate::error::Context;
use crate::Result;
use ark_core::server::Info;
use bitcoin::hashes::Hash;
use bitcoin::key::Keypair;
use bitcoin::psbt::Psbt;
use bitcoin::secp256k1::schnorr;
use bitcoin::secp256k1::Message;
use bitcoin::secp256k1::Secp256k1;
use bitcoin::sighash::Prevouts;
use bitcoin::sighash::SighashCache;
use bitcoin::taproot::LeafVersion;
use bitcoin::taproot::TapLeafHash;
use bitcoin::OutPoint;
use bitcoin::ScriptBuf;
use bitcoin::TapSighashType;
use bitcoin::Transaction;
use bitcoin::Txid;
use bitcoin::XOnlyPublicKey;
use std::collections::HashMap;

/// The operator's exit delay in seconds (arkd announces a BIP68 time-based sequence).
pub fn exit_delay_seconds(info: &Info) -> Result<u32> {
    match info.unilateral_exit_delay.to_relative_lock_time() {
        Some(bitcoin::relative::LockTime::Time(t)) => Ok(u32::from(t.value()) * 512),
        other => Err(crate::Error(format!(
            "unsupported unilateral exit delay {other:?}: expected seconds"
        ))),
    }
}

/// Decodes a taproot tree as Arkade wallets serialize it (TS `VtxoScript.encode`, ark-core's
/// `taptree` PSBT field): repeated `depth(1) ‖ leaf version(1) ‖ compact size ‖ script`.
pub fn decode_tap_tree(bytes: &[u8]) -> Result<Vec<ScriptBuf>> {
    let mut scripts = vec![];
    let mut rest = bytes;
    while !rest.is_empty() {
        let [_depth, version, tail @ ..] = rest else {
            return Err(crate::Error::msg("tap tree: truncated leaf header"));
        };
        if *version != LeafVersion::TapScript.to_consensus() {
            return Err(crate::Error(format!(
                "tap tree: unsupported leaf version {version:#x}"
            )));
        }
        let (len, tail) = compact_size(tail)?;
        let len = usize::try_from(len).context("tap tree: leaf length")?;
        if tail.len() < len {
            return Err(crate::Error::msg("tap tree: truncated leaf script"));
        }
        let (script, tail) = tail.split_at(len);
        scripts.push(ScriptBuf::from_bytes(script.to_vec()));
        rest = tail;
    }
    if scripts.is_empty() {
        return Err(crate::Error::msg("tap tree: no leaves"));
    }
    Ok(scripts)
}

fn compact_size(b: &[u8]) -> Result<(u64, &[u8])> {
    let (&first, rest) = b.split_first().context("tap tree: truncated length")?;
    let take = |n: usize| -> Result<(u64, &[u8])> {
        if rest.len() < n {
            return Err(crate::Error::msg("tap tree: truncated length"));
        }
        let mut v = [0u8; 8];
        v[..n].copy_from_slice(&rest[..n]);
        Ok((u64::from_le_bytes(v), &rest[n..]))
    };
    match first {
        0xfd => take(2),
        0xfe => take(4),
        0xff => take(8),
        n => Ok((u64::from(n), rest)),
    }
}

/// Whether `script` pushes the 32-byte `key` as data.
pub fn pushes_key(script: &ScriptBuf, key: &XOnlyPublicKey) -> bool {
    let key = key.serialize();
    script
        .instructions()
        .any(|i| matches!(i, Ok(bitcoin::script::Instruction::PushBytes(p)) if p.as_bytes() == key))
}

/// A sign function for `ark_core::send::sign_*`: one BIP340 signature by `keypair`.
pub fn signer(
    keypair: &Keypair,
) -> impl FnOnce(
    &mut bitcoin::psbt::Input,
    Message,
) -> Result<Vec<(schnorr::Signature, XOnlyPublicKey)>, ark_core::Error>
       + '_ {
    move |_, msg| {
        let sig = Secp256k1::new().sign_schnorr(&msg, keypair);
        Ok(vec![(sig, keypair.x_only_public_key().0)])
    }
}

/// The spend leaf hash of PSBT input `i` (its only `tap_scripts` entry).
pub fn leaf_hash(psbt: &Psbt, i: usize) -> Result<TapLeafHash> {
    let input = psbt.inputs.get(i).context("no such input")?;
    if input.tap_scripts.len() != 1 {
        return Err(crate::Error(format!("input {i}: expected one spend leaf")));
    }
    let (_, (script, version)) = input
        .tap_scripts
        .first_key_value()
        .context("no spend leaf")?;
    Ok(TapLeafHash::from_script(script, *version))
}

/// Verifies that `from` carries `key`'s valid signature for input `i` of `ours` (same unsigned
/// transaction), under SIGHASH_DEFAULT or ALL, and copies it into `ours`.
pub fn take_signature(ours: &mut Psbt, from: &Psbt, i: usize, key: &XOnlyPublicKey) -> Result<()> {
    if ours.unsigned_tx != from.unsigned_tx {
        return Err(crate::Error::msg("signed a different transaction"));
    }
    let leaf = leaf_hash(ours, i)?;
    let sig = from
        .inputs
        .get(i)
        .and_then(|inp| inp.tap_script_sigs.get(&(*key, leaf)))
        .ok_or_else(|| crate::Error(format!("input {i}: no signature by the order key")))?;
    if !matches!(
        sig.sighash_type,
        TapSighashType::Default | TapSighashType::All
    ) {
        return Err(crate::Error(format!(
            "input {i}: sighash {} does not commit to the whole transaction",
            sig.sighash_type
        )));
    }
    let prevouts = ours
        .inputs
        .iter()
        .map(|inp| inp.witness_utxo.clone().context("missing prevout"))
        .collect::<Result<Vec<_>>>()?;
    let hash = SighashCache::new(&ours.unsigned_tx)
        .taproot_script_spend_signature_hash(i, &Prevouts::All(&prevouts), leaf, sig.sighash_type)
        .context("sighash")?;
    Secp256k1::verification_only()
        .verify_schnorr(
            &sig.signature,
            &Message::from_digest(hash.to_byte_array()),
            key,
        )
        .context(format!("input {i}: invalid signature"))?;
    let sig = *sig;
    ours.inputs[i].tap_script_sigs.insert((*key, leaf), sig);
    Ok(())
}

/// Connects to arkd over gRPC and fetches its info, whose digest guards every later request.
/// The client is cheap to clone; clones share the connection and the digest.
pub async fn connect(ark_url: &str) -> Result<(ark_grpc::Client, Info)> {
    let mut client = ark_grpc::Client::new(ark_url.to_string());
    client.connect().await.context("arkd connect")?;
    let info = client.get_info().await.context("arkd info")?;
    Ok((client, info))
}

/// Submits a fully signed (but for arkd) ark tx and its checkpoints, and finalizes it unless arkd
/// already did in one shot. Returns the ark txid.
pub async fn submit_and_finalize(
    client: &ark_grpc::Client,
    ark_tx: Psbt,
    checkpoints: Vec<Psbt>,
) -> Result<Txid> {
    let submitted = submit(client, ark_tx, checkpoints).await?;
    finalize(client, submitted).await
}

/// An Arkade transaction arkd accepted, not yet finalized.
#[derive(Clone)]
pub struct Submitted {
    txid: Txid,
    /// arkd's co-signed checkpoints with ours merged in; none if arkd finalized it already.
    checkpoints: Option<Vec<Psbt>>,
}

/// Submits a fully signed Arkade transaction and its checkpoints to arkd.
pub async fn submit(
    client: &ark_grpc::Client,
    ark_tx: Psbt,
    checkpoints: Vec<Psbt>,
) -> Result<Submitted> {
    let txid = ark_tx.unsigned_tx.compute_txid();
    let res = client
        .submit_offchain_transaction_request(ark_tx, checkpoints.clone())
        .await
        .context("arkd submitTx")?;
    if res.finalized {
        return Ok(Submitted {
            txid,
            checkpoints: None,
        });
    }
    // Merge our signatures into arkd's co-signed checkpoints.
    let mut fin = res.signed_checkpoint_txs;
    for (theirs, ours) in fin.iter_mut().zip(&checkpoints) {
        for (inp, mine) in theirs.inputs.iter_mut().zip(&ours.inputs) {
            inp.tap_script_sigs.extend(mine.tap_script_sigs.clone());
        }
    }
    Ok(Submitted {
        txid,
        checkpoints: Some(fin),
    })
}

/// Finalizes a submitted Arkade transaction: once this returns, arkd has settled it.
pub async fn finalize(client: &ark_grpc::Client, s: Submitted) -> Result<Txid> {
    if let Some(fin) = s.checkpoints {
        client
            .finalize_offchain_transaction(s.txid, fin)
            .await
            .context("arkd finalizeTx")?;
    }
    Ok(s.txid)
}

/// The transactions that created `outpoints`, for the `prevarktx` PSBT field arkd's script
/// engine reads. Best effort: a txid the indexer does not know is left out.
pub async fn prev_txs(
    client: &ark_grpc::Client,
    outpoints: &[OutPoint],
) -> Result<HashMap<Txid, Transaction>> {
    let mut txids: Vec<String> = outpoints.iter().map(|o| o.txid.to_string()).collect();
    txids.sort();
    txids.dedup();
    let res = client
        .get_virtual_txs(txids, None, None)
        .await
        .context("indexer getVirtualTxs")?;
    Ok(res
        .txs
        .into_iter()
        .map(|p| (p.unsigned_tx.compute_txid(), p.unsigned_tx))
        .collect())
}

pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}
