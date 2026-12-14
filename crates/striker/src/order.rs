//! Order authentication and validation (docs/api.md §4). An order is accepted only if its
//! signature verifies, its terms are ones Striker serves, and every coin is unspent on arkd's
//! indexer, has the script its tree commits to, and is spent through a leaf that needs the order
//! key and the operator.

use crate::ark;
use crate::book::Want;
use crate::canonical;
use crate::indexer::Indexer;
use crate::indexer::Query;
use crate::wire;
use crate::wire::parse_amount;
use ark_core::asset::AssetId;
use ark_core::send::VtxoInput;
use ark_core::server::Asset;
use ark_core::server::Info;
use ark_core::ArkAddress;
use ark_core::Vtxo;
use bitcoin::secp256k1::schnorr;
use bitcoin::secp256k1::Message;
use bitcoin::secp256k1::Secp256k1;
use bitcoin::OutPoint;
use bitcoin::Transaction;
use bitcoin::Txid;
use bitcoin::XOnlyPublicKey;
use serde_json::Value;
use std::str::FromStr;

/// Why an order (or cancel) is refused: an HTTP status and a stable code.
#[derive(Debug, Clone)]
pub struct Rejection {
    pub status: u16,
    pub code: &'static str,
    pub message: String,
}

pub fn reject(status: u16, code: &'static str, message: impl Into<String>) -> Rejection {
    Rejection {
        status,
        code,
        message: message.into(),
    }
}

fn invalid(message: impl Into<String>) -> Rejection {
    reject(400, "invalid_order", message)
}

pub const MAX_COINS: usize = 16;
pub const MAX_TTL_MS: u64 = 120_000;

/// One of the taker's coins, resolved on the indexer.
#[derive(Debug, Clone)]
pub struct TakerCoin {
    pub input: VtxoInput,
    pub sats: u64,
    pub assets: Vec<Asset>,
    pub prev_tx: Option<Transaction>,
}

/// An authenticated, validated order.
#[derive(Debug, Clone)]
pub struct ValidOrder {
    pub id: String,
    pub key: XOnlyPublicKey,
    pub asset: AssetId,
    pub want: Want,
    pub coins: Vec<TakerCoin>,
    pub payout: ArkAddress,
    pub change: ArkAddress,
    pub ttl_ms: u64,
}

impl ValidOrder {
    pub fn total_sats(&self) -> u64 {
        self.coins.iter().map(|c| c.sats).sum()
    }

    pub fn outpoints(&self) -> Vec<OutPoint> {
        self.coins.iter().map(|c| c.input.outpoint()).collect()
    }
}

/// Checks the signature over the canonical JSON of the order without `signature`. Returns the
/// typed order, its id (the digest, hex) and key.
pub fn authenticate(raw: &Value) -> Result<(wire::Order, String, XOnlyPublicKey), Rejection> {
    let order: wire::Order =
        serde_json::from_value(raw.clone()).map_err(|e| invalid(format!("malformed: {e}")))?;
    let mut body = raw.clone();
    body.as_object_mut()
        .ok_or_else(|| invalid("not an object"))?
        .remove("signature");
    let digest = canonical::order_digest(&body).map_err(invalid)?;
    let key = XOnlyPublicKey::from_str(&order.key).map_err(|e| invalid(format!("key: {e}")))?;
    verify(&order.signature, &digest, &key).map_err(|e| invalid(format!("signature: {e}")))?;
    Ok((order, hex::encode(digest), key))
}

pub fn verify(sig_hex: &str, digest: &[u8; 32], key: &XOnlyPublicKey) -> Result<(), String> {
    let bytes = hex::decode(sig_hex).map_err(|e| e.to_string())?;
    let sig = schnorr::Signature::from_slice(&bytes).map_err(|e| e.to_string())?;
    Secp256k1::verification_only()
        .verify_schnorr(&sig, &Message::from_digest(*digest), key)
        .map_err(|e| e.to_string())
}

/// What validation needs from Striker's configuration.
pub struct Terms<'a> {
    pub info: &'a Info,
    pub assets: &'a [AssetId],
    pub fee_sats: u64,
    pub min_order: u64,
}

/// Validates an authenticated order's terms and resolves its coins on the indexer.
pub async fn validate(
    client: &ark_grpc::Client,
    indexer: &Indexer,
    terms: &Terms<'_>,
    order: wire::Order,
    id: String,
    key: XOnlyPublicKey,
) -> Result<ValidOrder, Rejection> {
    let unsupported = |m: &str| reject(400, "unsupported", m.to_string());
    if order.market.base != wire::BTC {
        return Err(unsupported("markets are btc/<asset>"));
    }
    let asset = AssetId::from_str(&order.market.quote)
        .map_err(|e| invalid(format!("market quote: {e}")))?;
    if !terms.assets.contains(&asset) {
        return Err(reject(400, "unknown_market", "no maker quotes this asset"));
    }
    if order.sell != wire::BTC || order.amount.exact != "in" {
        return Err(unsupported(
            "only exact-in orders selling btc are served so far",
        ));
    }
    let amount = |s: &str, what: &str| {
        parse_amount(s).ok_or_else(|| invalid(format!("{what}: not an amount")))
    };
    let sats = amount(&order.amount.value, "amount.value")?;
    let min_fill = amount(&order.min_fill, "minFill")?;
    let (limit_num, limit_den) = (
        amount(&order.limit.num, "limit.num")?,
        amount(&order.limit.den, "limit.den")?,
    );
    if limit_num == 0 || limit_den == 0 {
        return Err(invalid("limit must be positive"));
    }
    if min_fill > sats {
        return Err(invalid("minFill above the amount"));
    }
    if sats < terms.min_order || sats <= terms.fee_sats {
        return Err(invalid(format!(
            "below the minimum order of {} sats",
            terms.min_order
        )));
    }
    if order.ttl_ms == 0 || order.ttl_ms > MAX_TTL_MS {
        return Err(invalid(format!("ttlMs must be in 1..={MAX_TTL_MS}")));
    }
    let nonce = hex::decode(&order.nonce).map_err(|e| invalid(format!("nonce: {e}")))?;
    if nonce.len() != 16 {
        return Err(invalid("nonce must be 16 bytes"));
    }

    let server = terms.info.signer_pk.x_only_public_key().0;
    let address = |s: &str, what: &str| -> Result<ArkAddress, Rejection> {
        let a = ArkAddress::decode(s).map_err(|e| invalid(format!("{what}: {e}")))?;
        if a.server() != server {
            return Err(invalid(format!("{what}: not an address of this operator")));
        }
        Ok(a)
    };
    let payout = address(&order.payout, "payout")?;
    let change = address(&order.change, "change")?;

    let coins = resolve_coins(client, indexer, terms.info, &order.coins, &key).await?;
    let total: u64 = coins.iter().map(|c| c.sats).sum();
    // What comes back to the taker: payout and change merged when they are one address, else
    // dust on the payout (to carry the asset) and the rest as change. No sub-dust outputs.
    let dust = terms.info.dust.to_sat();
    let back = total
        .checked_sub(sats)
        .ok_or_else(|| reject(400, "insufficient_funds", "coins hold less than the amount"))?;
    let enough = if payout == change {
        back >= dust
    } else {
        back >= 2 * dust
    };
    if !enough {
        return Err(reject(
            400,
            "insufficient_funds",
            format!(
                "coins must cover the amount plus {} sats of dust",
                if payout == change { dust } else { 2 * dust }
            ),
        ));
    }

    Ok(ValidOrder {
        id,
        key,
        asset,
        want: Want {
            sats,
            fee: terms.fee_sats,
            limit_num,
            limit_den,
        },
        coins,
        payout,
        change,
        ttl_ms: order.ttl_ms,
    })
}

async fn resolve_coins(
    client: &ark_grpc::Client,
    indexer: &Indexer,
    info: &Info,
    coins: &[wire::OrderCoin],
    key: &XOnlyPublicKey,
) -> Result<Vec<TakerCoin>, Rejection> {
    if coins.is_empty() || coins.len() > MAX_COINS {
        return Err(invalid(format!("1 to {MAX_COINS} coins")));
    }
    let outpoints = coins
        .iter()
        .map(|c| {
            Txid::from_str(&c.txid)
                .map(|txid| OutPoint::new(txid, c.vout))
                .map_err(|e| invalid(format!("coin txid: {e}")))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let mut unique = outpoints.clone();
    unique.sort();
    unique.dedup();
    if unique.len() != outpoints.len() {
        return Err(invalid("duplicate coin"));
    }
    let unavailable = |m: String| reject(503, "indexer_unavailable", m);
    let found = indexer
        .vtxos(Query::Outpoints(&outpoints))
        .await
        .map_err(|e| unavailable(e.0))?;
    let prev = ark::prev_txs(client, &outpoints).await.unwrap_or_default();

    let server = info.signer_pk.x_only_public_key().0;
    let secp = Secp256k1::verification_only();
    let mut out = vec![];
    for (c, outpoint) in coins.iter().zip(outpoints) {
        let unknown = |m: &str| reject(400, "unknown_coin", format!("{outpoint}: {m}"));
        let vtxo = found
            .iter()
            .find(|v| v.outpoint == outpoint)
            .ok_or_else(|| unknown("not on the indexer"))?;
        if vtxo.is_spent || vtxo.is_swept || vtxo.is_unrolled {
            return Err(unknown("not spendable offchain"));
        }
        let tree = hex::decode(&c.tap_tree).map_err(|e| invalid(format!("tapTree: {e}")))?;
        let scripts = ark::decode_tap_tree(&tree).map_err(|e| invalid(e.0))?;
        let leaf = bitcoin::ScriptBuf::from_bytes(
            hex::decode(&c.leaf).map_err(|e| invalid(format!("leaf: {e}")))?,
        );
        if !scripts.contains(&leaf) {
            return Err(invalid(format!("{outpoint}: leaf is not in the tree")));
        }
        // The leaf must need the order key (so only the taker can sign it away) and the operator.
        if !ark::pushes_key(&leaf, key) || !ark::pushes_key(&leaf, &server) {
            return Err(invalid(format!(
                "{outpoint}: leaf must require the order key and the operator"
            )));
        }
        let tree = Vtxo::new_with_custom_scripts(
            &secp,
            server,
            *key,
            scripts.clone(),
            info.unilateral_exit_delay,
            info.network,
        )
        .map_err(|e| invalid(format!("{outpoint}: tree: {e}")))?;
        if tree.script_pubkey() != vtxo.script {
            return Err(unknown("its script is not the one the tree commits to"));
        }
        let control = tree
            .get_spend_info(leaf.clone())
            .map_err(|e| invalid(format!("{outpoint}: {e}")))?;
        out.push(TakerCoin {
            input: VtxoInput::new(
                leaf,
                None,
                control,
                scripts,
                vtxo.script.clone(),
                vtxo.amount,
                outpoint,
                vtxo.assets.clone(),
            ),
            sats: vtxo.amount.to_sat(),
            assets: vtxo.assets.clone(),
            prev_tx: prev.get(&outpoint.txid).cloned(),
        });
    }
    Ok(out)
}
