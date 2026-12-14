//! Orders signed by the TypeScript taker SDK (sdk/ts/src/order.ts) verify in Rust: both sides
//! hash the same canonical JSON. The fixture was written by `signOrder` with a fixed key.

use serde_json::Value;
use striker::order::authenticate;

fn fixture() -> Value {
    serde_json::from_str(include_str!("fixtures/ts-order.json")).expect("fixture parses")
}

#[test]
fn verifies_an_order_signed_by_the_typescript_sdk() {
    let f = fixture();
    let (order, id, key) = authenticate(&f["order"]).expect("the TS signature verifies");
    assert_eq!(
        id,
        f["digest"].as_str().unwrap(),
        "same order digest as the TS SDK"
    );
    assert_eq!(key.to_string(), order.key);
}

#[test]
fn refuses_any_change_to_a_signed_order() {
    let f = fixture();
    for (path, value) in [
        ("/amount/value", Value::from("50001")),
        ("/payout", Value::from("tark1elsewhere")),
        ("/coins/0/vout", Value::from(2)),
        ("/ttlMs", Value::from(10001)),
    ] {
        let mut o = f["order"].clone();
        *o.pointer_mut(path).unwrap() = value;
        assert!(
            authenticate(&o).is_err(),
            "{path} changed but still verifies"
        );
    }
    // An extra field is signed over too.
    let mut o = f["order"].clone();
    o["extra"] = Value::from("x");
    assert!(authenticate(&o).is_err());
}
