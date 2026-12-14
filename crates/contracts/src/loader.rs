//! Loads an `arkadec` artifact (`contracts/*.json`) into scripts, a taproot tree and an address.
//! The Rust twin of `contracts/loader.ts`; golden vectors (`contracts/vectors/`) pin both to the
//! same bytes.
//!
//! ```text
//! <OPERATOR_KEY>          arkd's signer key (x-only)
//! <OPERATOR_KEY:fn>       arkd's signer key tweaked by fn's Arkade Script: arkd co-signs
//! <OPERATOR_EXIT_DELAY>   arkd's unilateral exit delay as a BIP68 time-based sequence
//! <param>, <param.field>  a constructor value; AssetId flattens to `.txid` (pushed in the VM's
//!                         internal byte order, the reverse of the serialized id) and `.gidx`
//! ```
//!
//! Tokens: `OP_N` (0–16) small ints, `OP_X` opcodes, decimal script numbers, `0x…` byte pushes.
//! Leaves keep the artifact's spend-group order, which fixes the tree and so the address.

use ark_core::ArkAddress;
use ark_core::Vtxo;
use bitcoin::key::Secp256k1;
use bitcoin::taproot::ControlBlock;
use bitcoin::Network;
use bitcoin::ScriptBuf;
use bitcoin::Sequence;
use bitcoin::XOnlyPublicKey;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::collections::HashMap;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("artifact: {0}")]
    Artifact(String),
    #[error("{contract}: {message}")]
    Value { contract: String, message: String },
    #[error("unresolved placeholder <{0}>")]
    Unresolved(String),
    #[error("unknown asm token {0}")]
    Token(String),
    #[error("operator key tweak: {0}")]
    Tweak(#[from] ark_script::TweakError),
    #[error("taproot tree: {0}")]
    Tree(#[from] ark_core::Error),
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Artifact {
    pub contract_name: String,
    pub constructor_inputs: Vec<Param>,
    pub functions: Vec<Function>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Param {
    pub name: String,
    #[serde(rename = "type")]
    pub ty: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Function {
    pub name: String,
    pub arkade: Option<ArkadeFn>,
    pub leaves: Vec<Leaf>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ArkadeFn {
    pub inputs: Vec<Param>,
    pub asm: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Leaf {
    pub name: String,
    pub asm: Vec<String>,
}

impl Artifact {
    pub fn from_json(json: &str) -> Result<Self, Error> {
        serde_json::from_str(json).map_err(|e| Error::Artifact(e.to_string()))
    }
}

/// What the operator contributes to every instance: its signer key and unilateral exit delay.
#[derive(Debug, Clone, Copy)]
pub struct Operator {
    pub key: XOnlyPublicKey,
    pub exit_delay_seconds: u32,
}

/// A constructor value: `pubkey`/`bytes32`/`bytes` as bytes, `int` as a number, `AssetId` as its
/// hex id (txid ‖ group index u16 LE, 34 bytes).
#[derive(Debug, Clone)]
pub enum Value {
    Bytes(Vec<u8>),
    Int(i64),
    AssetId(String),
}

/// A script element before encoding.
#[derive(Debug, Clone)]
enum Op {
    Code(u8),
    Num(i64),
    Bytes(Vec<u8>),
}

/// BIP68: type flag (bit 22) and the delay in units of 512 seconds.
pub fn bip68_seconds(seconds: u32) -> Result<i64, Error> {
    if seconds == 0 || !seconds.is_multiple_of(512) || seconds / 512 > 0xffff {
        return Err(Error::Artifact(format!(
            "exit delay {seconds}s is not a positive multiple of 512 below 2^25"
        )));
    }
    Ok((1 << 22) | i64::from(seconds / 512))
}

/// Flattens constructor values to the placeholder paths the artifact uses.
fn flatten(artifact: &Artifact, args: &HashMap<&str, Value>) -> Result<HashMap<String, Op>, Error> {
    let err = |message: String| Error::Value {
        contract: artifact.contract_name.clone(),
        message,
    };
    let mut out = HashMap::new();
    for Param { name, ty } in &artifact.constructor_inputs {
        let v = args
            .get(name.as_str())
            .ok_or_else(|| err(format!("missing constructor value \"{name}\"")))?;
        match (ty.as_str(), v) {
            ("AssetId", Value::AssetId(id)) => {
                let bytes = hex::decode(id).map_err(|e| err(format!("\"{name}\": {e}")))?;
                if bytes.len() != 34 {
                    return Err(err(format!("\"{name}\" must be 34 bytes")));
                }
                let mut txid = bytes[..32].to_vec();
                txid.reverse();
                out.insert(format!("{name}.txid"), Op::Bytes(txid));
                out.insert(
                    format!("{name}.gidx"),
                    Op::Num(i64::from(u16::from_le_bytes([bytes[32], bytes[33]]))),
                );
            }
            ("pubkey" | "bytes32", Value::Bytes(b)) => {
                if b.len() != 32 {
                    return Err(err(format!("\"{name}\" must be 32 bytes")));
                }
                out.insert(name.clone(), Op::Bytes(b.clone()));
            }
            ("bytes", Value::Bytes(b)) => {
                out.insert(name.clone(), Op::Bytes(b.clone()));
            }
            ("int", Value::Int(n)) => {
                out.insert(name.clone(), Op::Num(*n));
            }
            (ty, _) => return Err(err(format!("\"{name}\": value does not fit type {ty}"))),
        }
    }
    Ok(out)
}

fn token_op(token: &str, resolve: &mut dyn FnMut(&str) -> Result<Op, Error>) -> Result<Op, Error> {
    if let Some(p) = token.strip_prefix('<').and_then(|t| t.strip_suffix('>')) {
        return resolve(p);
    }
    if let Some(rest) = token.strip_prefix("OP_") {
        if let Ok(n) = rest.parse::<i64>() {
            return Ok(Op::Num(n));
        }
        return ark_script::opcode_from_name(token)
            .map(Op::Code)
            .ok_or_else(|| Error::Token(token.into()));
    }
    if let Some(h) = token.strip_prefix("0x") {
        return hex::decode(h)
            .map(Op::Bytes)
            .map_err(|_| Error::Token(token.into()));
    }
    token
        .parse::<i64>()
        .map(Op::Num)
        .map_err(|_| Error::Token(token.into()))
}

/// Minimal script number: little-endian magnitude, sign in the top bit of the last byte.
fn script_num(n: i64) -> Vec<u8> {
    if n == 0 {
        return vec![];
    }
    let neg = n < 0;
    let mut abs = n.unsigned_abs();
    let mut out = vec![];
    while abs > 0 {
        out.push((abs & 0xff) as u8);
        abs >>= 8;
    }
    if out.last().is_some_and(|b| b & 0x80 != 0) {
        out.push(if neg { 0x80 } else { 0 });
    } else if neg {
        if let Some(last) = out.last_mut() {
            *last |= 0x80;
        }
    }
    out
}

fn push_data(out: &mut Vec<u8>, data: &[u8]) {
    let len = data.len();
    if len < 0x4c {
        out.push(len as u8);
    } else if len <= 0xff {
        out.extend([0x4c, len as u8]);
    } else if len <= 0xffff {
        out.push(0x4d);
        out.extend((len as u16).to_le_bytes());
    } else {
        out.push(0x4e);
        out.extend((len as u32).to_le_bytes());
    }
    out.extend(data);
}

/// Which encoder the TypeScript side uses, so both produce the same bytes:
/// - `Arkade` (`arkade.ArkadeScript`): every push is minimal, so a one-byte push of 1–16 or 0x81
///   becomes `OP_N` / `OP_1NEGATE`, numbers included.
/// - `Tapscript` (`@scure/btc-signer` `Script`): numbers 0, −1, 1–16 become opcodes; byte pushes
///   stay byte pushes.
#[derive(Clone, Copy, PartialEq)]
enum Encoding {
    Arkade,
    Tapscript,
}

fn encode(ops: &[Op], encoding: Encoding) -> ScriptBuf {
    let mut out = vec![];
    for op in ops {
        let data = match op {
            Op::Code(b) => {
                out.push(*b);
                continue;
            }
            Op::Num(n) if encoding == Encoding::Tapscript => match *n {
                0 => {
                    out.push(0x00);
                    continue;
                }
                -1 => {
                    out.push(0x4f);
                    continue;
                }
                1..=16 => {
                    out.push(0x50 + *n as u8);
                    continue;
                }
                _ => script_num(*n),
            },
            Op::Num(n) => script_num(*n),
            Op::Bytes(b) => b.clone(),
        };
        if encoding == Encoding::Arkade && data.len() == 1 && (1..=16).contains(&data[0]) {
            out.push(0x50 + data[0]);
        } else if encoding == Encoding::Arkade && data == [0x81] {
            out.push(0x4f);
        } else {
            push_data(&mut out, &data);
        }
    }
    ScriptBuf::from_bytes(out)
}

fn ops(
    asm: &[String],
    resolve: &mut dyn FnMut(&str) -> Result<Op, Error>,
) -> Result<Vec<Op>, Error> {
    asm.iter().map(|t| token_op(t, resolve)).collect()
}

/// An artifact instantiated with constructor values under one operator.
#[derive(Debug, Clone)]
pub struct Instance {
    /// Arkade Script per operator-enforced function.
    pub arkade: BTreeMap<String, ScriptBuf>,
    /// Tapleaf scripts in artifact order, by leaf name.
    pub leaves: Vec<(String, ScriptBuf)>,
    vtxo: Vtxo,
    inputs: HashMap<String, Vec<String>>,
}

impl Instance {
    pub fn new(
        artifact: &Artifact,
        args: &HashMap<&str, Value>,
        operator: Operator,
        network: Network,
    ) -> Result<Self, Error> {
        let values = flatten(artifact, args)?;
        let mut constructor = |p: &str| {
            values
                .get(p)
                .cloned()
                .ok_or_else(|| Error::Unresolved(p.into()))
        };

        let mut arkade = BTreeMap::new();
        let mut inputs = HashMap::new();
        for f in &artifact.functions {
            if let Some(a) = &f.arkade {
                arkade.insert(
                    f.name.clone(),
                    encode(&ops(&a.asm, &mut constructor)?, Encoding::Arkade),
                );
                inputs.insert(
                    f.name.clone(),
                    a.inputs.iter().map(|i| i.name.clone()).collect(),
                );
            }
        }

        let exit_delay = bip68_seconds(operator.exit_delay_seconds)?;
        let mut leaves: Vec<(String, ScriptBuf)> = vec![];
        for f in &artifact.functions {
            for l in &f.leaves {
                let mut resolve = |p: &str| -> Result<Op, Error> {
                    if p == "OPERATOR_KEY" {
                        return Ok(Op::Bytes(operator.key.serialize().to_vec()));
                    }
                    if let Some(fname) = p.strip_prefix("OPERATOR_KEY:") {
                        let script = arkade
                            .get(fname)
                            .ok_or_else(|| Error::Unresolved(p.into()))?;
                        let key =
                            ark_script::compute_arkade_script_public_key(&operator.key, script)?;
                        return Ok(Op::Bytes(key.serialize().to_vec()));
                    }
                    if p == "OPERATOR_EXIT_DELAY" {
                        return Ok(Op::Num(exit_delay));
                    }
                    constructor(p)
                };
                let script = encode(&ops(&l.asm, &mut resolve)?, Encoding::Tapscript);
                if leaves.iter().any(|(n, _)| n == &l.name) {
                    return Err(Error::Artifact(format!("duplicate leaf name {}", l.name)));
                }
                leaves.push((l.name.clone(), script));
            }
        }

        // ark-core assembles the tree exactly as the TypeScript SDK's `VtxoScript` (btcd's
        // construction). `Vtxo` wants an owner and exit delay; they only label the tree here.
        let secp = Secp256k1::new();
        let vtxo = Vtxo::new_with_custom_scripts(
            &secp,
            operator.key,
            operator.key,
            leaves.iter().map(|(_, s)| s.clone()).collect(),
            Sequence::from_consensus(exit_delay as u32),
            network,
        )?;
        Ok(Self {
            arkade,
            leaves,
            vtxo,
            inputs,
        })
    }

    pub fn leaf_script(&self, name: &str) -> Option<&ScriptBuf> {
        self.leaves.iter().find(|(n, _)| n == name).map(|(_, s)| s)
    }

    /// The tapleaf script and control block to spend a leaf by name.
    pub fn leaf(&self, name: &str) -> Result<(ScriptBuf, ControlBlock), Error> {
        let script = self
            .leaf_script(name)
            .ok_or_else(|| Error::Artifact(format!("no leaf {name}")))?
            .clone();
        let control = self.vtxo.get_spend_info(script.clone())?;
        Ok((script, control))
    }

    pub fn script_pubkey(&self) -> ScriptBuf {
        self.vtxo.script_pubkey()
    }

    pub fn address(&self) -> ArkAddress {
        self.vtxo.to_ark_address()
    }

    /// Arkade witness for `function`, bottom to top, from values by input name.
    pub fn witness(
        &self,
        function: &str,
        values: &HashMap<&str, Vec<u8>>,
    ) -> Result<Vec<Vec<u8>>, Error> {
        let names = self
            .inputs
            .get(function)
            .ok_or_else(|| Error::Artifact(format!("no Arkade Script function {function}")))?;
        // ABI: inputs are pushed in reverse, so the first declared input ends up on top.
        names
            .iter()
            .rev()
            .map(|n| {
                values.get(n.as_str()).cloned().ok_or_else(|| {
                    Error::Artifact(format!("{function}: missing witness value \"{n}\""))
                })
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn script_numbers_are_minimal() {
        assert_eq!(script_num(0), Vec::<u8>::new());
        assert_eq!(script_num(127), vec![0x7f]);
        assert_eq!(script_num(128), vec![0x80, 0x00]);
        assert_eq!(script_num(-1), vec![0x81]);
        assert_eq!(script_num(-128), vec![0x80, 0x80]);
        assert_eq!(script_num(43_200), vec![0xc0, 0xa8, 0x00]);
    }
}
