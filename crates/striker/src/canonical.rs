//! Canonical JSON and the order/cancel digests (docs/api.md §4), byte-identical to the TypeScript
//! SDK's `canonicalJson` (sdk/ts/src/order.ts): object keys sorted, no whitespace, strings,
//! booleans, null and safe integers only.

use bitcoin::hashes::sha256;
use bitcoin::hashes::Hash;
use serde_json::Value;

pub const ORDER_TAG: &str = "striker/order/v1";
pub const CANCEL_TAG: &str = "striker/cancel/v1";

/// JavaScript's `Number.MAX_SAFE_INTEGER`.
const MAX_SAFE: u64 = (1 << 53) - 1;

pub fn canonical_json(v: &Value) -> Result<String, String> {
    let mut out = String::new();
    write(v, &mut out)?;
    Ok(out)
}

fn write(v: &Value, out: &mut String) -> Result<(), String> {
    match v {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => {
            let safe = n.as_u64().map(|u| u <= MAX_SAFE).unwrap_or(false)
                || n.as_i64()
                    .map(|i| i.unsigned_abs() <= MAX_SAFE)
                    .unwrap_or(false);
            if !safe {
                return Err(format!("canonical JSON allows safe integers only, got {n}"));
            }
            out.push_str(&n.to_string());
        }
        Value::String(s) => out.push_str(&quote(s)?),
        Value::Array(items) => {
            out.push('[');
            for (i, x) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write(x, out)?;
            }
            out.push(']');
        }
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            // JavaScript sorts by UTF-16 code units, Rust by bytes; they agree on ASCII, the only
            // keys the API uses.
            if let Some(k) = keys.iter().find(|k| !k.is_ascii()) {
                return Err(format!("non-ASCII key {k:?}"));
            }
            keys.sort();
            out.push('{');
            for (i, k) in keys.into_iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&quote(k)?);
                out.push(':');
                write(&map[k], out)?;
            }
            out.push('}');
        }
    }
    Ok(())
}

/// A JSON string as `JSON.stringify` writes it (serde_json escapes the same characters).
fn quote(s: &str) -> Result<String, String> {
    serde_json::to_string(s).map_err(|e| e.to_string())
}

fn tagged(tag: &str, body: &[u8]) -> [u8; 32] {
    let mut data = tag.as_bytes().to_vec();
    data.extend_from_slice(body);
    sha256::Hash::hash(&data).to_byte_array()
}

/// SHA256("striker/order/v1" ‖ canonical JSON of the order without `signature`).
pub fn order_digest(body: &Value) -> Result<[u8; 32], String> {
    Ok(tagged(ORDER_TAG, canonical_json(body)?.as_bytes()))
}

/// SHA256("striker/cancel/v1" ‖ order id).
pub fn cancel_digest(order_id: &str) -> [u8; 32] {
    tagged(CANCEL_TAG, order_id.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn sorts_keys_and_drops_whitespace() {
        let v = json!({"b": [1, "x"], "a": {"d": null, "c": true}});
        assert_eq!(
            canonical_json(&v).unwrap(),
            r#"{"a":{"c":true,"d":null},"b":[1,"x"]}"#
        );
    }

    #[test]
    fn escapes_like_json_stringify() {
        let v = json!("a\"b\\c\nd\u{1}é/");
        assert_eq!(canonical_json(&v).unwrap(), "\"a\\\"b\\\\c\\nd\\u0001é/\"");
    }

    #[test]
    fn refuses_unsafe_numbers() {
        assert!(canonical_json(&json!(1.5)).is_err());
        assert!(canonical_json(&json!(9_007_199_254_740_992u64)).is_err());
        assert!(canonical_json(&json!(9_007_199_254_740_991u64)).is_ok());
    }
}
