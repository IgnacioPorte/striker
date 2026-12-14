//! Ark Labs' Intents deposit (`asset-swap-directed-nonce-v2`): what an Intents client (Taker A)
//! funds after Striker quotes it. The artifact is theirs, copied verbatim from the pinned
//! `@arkade-os/swap` by `harness/actors/taker-a/gen-contracts.mjs`, and
//! `contracts/vectors/asset-swap-directed-nonce-v2.json` (their `offerVtxoScript`) pins the bytes.
//!
//! ```text
//! fulfill  Arkade:   the output at this input's index pays `receiver` ≥ `amount` of the asset
//!          tapscript [taker, operator⊕fulfill]    taker = Striker, operator = arkd
//! cancel   [user, operator]
//! exit     <operator exit delay> CSV DROP <user> CHECKSIG     added by the SDK, as here
//! ```

use crate::loader::Error;
use crate::loader::Function;
use crate::loader::Instance;
use crate::loader::Leaf;
use crate::loader::Operator;
use crate::loader::Value;
use crate::Artifact;
use bitcoin::hashes::sha256;
use bitcoin::hashes::Hash;
use bitcoin::Network;
use bitcoin::ScriptBuf;
use bitcoin::XOnlyPublicKey;
use std::collections::HashMap;
use std::sync::OnceLock;

/// The contract version Striker serves to Intents clients (AGENTS.md: arkd co-signs, no emulator).
pub const VERSION: &str = "asset-swap-directed-nonce-v2";
pub const ARTIFACT_JSON: &str =
    include_str!("../../../contracts/intents/asset-swap-directed-nonce.json");
const NONCE_DOMAIN: &[u8] = b"arkade/asset-rfq-nonce/v1";

/// SHA256("arkade/asset-rfq-nonce/v1" ‖ rfq_id): gives every request its own deposit address.
pub fn rfq_nonce(rfq_id: &[u8; 32]) -> [u8; 32] {
    let mut data = NONCE_DOMAIN.to_vec();
    data.extend(rfq_id);
    sha256::Hash::hash(&data).to_byte_array()
}

/// Their artifact plus the exit leaf the SDK appends when the client sets an exit delay
/// (`createOffer` always does: arkd's unilateral exit delay).
fn artifact() -> Result<&'static Artifact, Error> {
    static ARTIFACT: OnceLock<Result<Artifact, String>> = OnceLock::new();
    ARTIFACT
        .get_or_init(|| {
            let mut a = Artifact::from_json(ARTIFACT_JSON).map_err(|e| e.to_string())?;
            a.functions.push(Function {
                name: "exit".into(),
                arkade: None,
                leaves: vec![Leaf {
                    name: "exit".into(),
                    asm: [
                        "<OPERATOR_EXIT_DELAY>",
                        "OP_CHECKSEQUENCEVERIFY",
                        "OP_DROP",
                        "<user>",
                        "OP_CHECKSIG",
                    ]
                    .map(String::from)
                    .to_vec(),
                }],
            });
            Ok(a)
        })
        .as_ref()
        .map_err(|e| Error::Artifact(e.clone()))
}

/// What a quote binds the deposit to.
#[derive(Debug, Clone)]
pub struct Terms {
    /// Witness program (32 bytes) of the client's payout script, `OP_1 <program>`.
    pub receiver: [u8; 32],
    /// The client's key for `cancel` and `exit`.
    pub user: XOnlyPublicKey,
    /// The solver's key: only it can complete `fulfill`. Striker's key.
    pub taker: XOnlyPublicKey,
    /// Asset id as hex: txid ‖ group index (u16 LE), 34 bytes.
    pub asset: String,
    /// Asset base units the client must receive.
    pub amount: u64,
    pub nonce: [u8; 32],
}

#[derive(Debug, Clone)]
pub struct Deposit {
    pub terms: Terms,
    pub instance: Instance,
}

impl Deposit {
    pub fn new(terms: Terms, operator: Operator, network: Network) -> Result<Self, Error> {
        let value_error = |message: String| Error::Value {
            contract: "AssetSwapDirectedNonce".into(),
            message,
        };
        let asset = hex::decode(&terms.asset).map_err(|e| value_error(format!("asset: {e}")))?;
        let [txid @ .., g0, g1] = asset.as_slice() else {
            return Err(value_error("asset id must be 34 bytes".into()));
        };
        if txid.len() != 32 {
            return Err(value_error("asset id must be 34 bytes".into()));
        }
        // The artifact's `bytes32 assetTxid` is pushed as given: the VM's internal byte order,
        // the reverse of the serialized id.
        let mut internal = txid.to_vec();
        internal.reverse();
        let amount = i64::try_from(terms.amount)
            .map_err(|_| value_error(format!("amount out of range: {}", terms.amount)))?;
        let args = HashMap::from([
            ("receiver", Value::Bytes(terms.receiver.to_vec())),
            ("amount", Value::Int(amount)),
            ("assetTxid", Value::Bytes(internal)),
            (
                "assetGroupIndex",
                Value::Int(i64::from(u16::from_le_bytes([*g0, *g1]))),
            ),
            ("user", Value::Bytes(terms.user.serialize().to_vec())),
            ("taker", Value::Bytes(terms.taker.serialize().to_vec())),
            ("nonce", Value::Bytes(terms.nonce.to_vec())),
        ]);
        let instance = Instance::new(artifact()?, &args, operator, network)?;
        Ok(Self { terms, instance })
    }

    /// The `fulfill` Arkade Script arkd runs for the input (no witness).
    pub fn fulfill_script(&self) -> &ScriptBuf {
        &self.instance.arkade["fulfill"]
    }

    /// `OP_1 <receiver>`: where the paired output must pay.
    pub fn receiver_script(&self) -> ScriptBuf {
        let mut s = vec![0x51, 0x20];
        s.extend(self.terms.receiver);
        ScriptBuf::from_bytes(s)
    }
}
