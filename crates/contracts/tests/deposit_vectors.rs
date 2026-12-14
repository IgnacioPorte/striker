//! The Rust loader reproduces Ark Labs' own `offerVtxoScript` for `asset-swap-directed-nonce-v2`
//! (`contracts/vectors/asset-swap-directed-nonce-v2.json`, from the pinned `@arkade-os/swap`).

use bitcoin::Network;
use bitcoin::XOnlyPublicKey;
use serde_json::Value as Json;
use std::str::FromStr;
use striker_contracts::deposit::rfq_nonce;
use striker_contracts::deposit::Deposit;
use striker_contracts::deposit::Terms;
use striker_contracts::deposit::VERSION;
use striker_contracts::Operator;

fn vector() -> Json {
    serde_json::from_str(include_str!(
        "../../../contracts/vectors/asset-swap-directed-nonce-v2.json"
    ))
    .expect("vector parses")
}

fn s<'a>(v: &'a Json, path: &str) -> &'a str {
    path.split('.')
        .fold(v, |v, k| &v[k])
        .as_str()
        .unwrap_or_else(|| panic!("vector {path} is not a string"))
}

fn bytes32(v: &Json, path: &str) -> [u8; 32] {
    hex::decode(s(v, path))
        .expect("hex")
        .try_into()
        .expect("32 bytes")
}

fn key(v: &Json, path: &str) -> XOnlyPublicKey {
    XOnlyPublicKey::from_str(s(v, path)).expect("x-only key")
}

#[test]
fn deposit_matches_ark_labs_offer_vtxo_script() {
    let v = vector();
    assert!(s(&v, "source").ends_with(&format!("({VERSION})")));
    let rfq_id = bytes32(&v, "inputs.rfqId");
    let nonce = rfq_nonce(&rfq_id);
    assert_eq!(hex::encode(nonce), s(&v, "inputs.nonce"));

    let deposit = Deposit::new(
        Terms {
            receiver: bytes32(&v, "inputs.receiver"),
            user: key(&v, "inputs.user"),
            taker: key(&v, "inputs.taker"),
            asset: s(&v, "inputs.assetId").into(),
            amount: s(&v, "inputs.wantAmount").parse().expect("amount"),
            nonce,
        },
        Operator {
            key: key(&v, "inputs.server"),
            exit_delay_seconds: s(&v, "inputs.exitDelaySeconds").parse().expect("delay"),
        },
        Network::Regtest,
    )
    .expect("deposit instantiates");

    assert_eq!(
        hex::encode(deposit.fulfill_script().as_bytes()),
        s(&v, "fulfillArkadeScript")
    );
    let order: Vec<&str> = v["leafOrder"]
        .as_array()
        .expect("leafOrder")
        .iter()
        .map(|x| x.as_str().expect("name"))
        .collect();
    let ours: Vec<&str> = deposit
        .instance
        .leaves
        .iter()
        .map(|(n, _)| n.as_str())
        .collect();
    assert_eq!(ours, order);
    for (name, script) in &deposit.instance.leaves {
        assert_eq!(
            hex::encode(script.as_bytes()),
            s(&v, &format!("leaves.{name}")),
            "leaf {name}"
        );
    }
    assert_eq!(
        hex::encode(deposit.instance.script_pubkey().as_bytes()),
        s(&v, "pkScript")
    );
    assert_eq!(
        &deposit.receiver_script().as_bytes()[2..],
        &bytes32(&v, "inputs.receiver")
    );
}
