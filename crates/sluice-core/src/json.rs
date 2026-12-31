//! Canonical JSON hashing, used for cache keys, tool fingerprints, approval
//! argument binding, and audit chaining.

use serde_json::Value;
use sha2::{Digest, Sha256};

fn feed(v: &Value, h: &mut Sha256) {
    match v {
        Value::Object(m) => {
            let mut keys: Vec<_> = m.keys().collect();
            keys.sort_unstable();
            h.update(b"{");
            for k in keys {
                h.update(Value::String(k.clone()).to_string().as_bytes());
                h.update(b":");
                feed(&m[k], h);
                h.update(b",");
            }
            h.update(b"}");
        }
        Value::Array(a) => {
            h.update(b"[");
            for x in a {
                feed(x, h);
                h.update(b",");
            }
            h.update(b"]");
        }
        other => h.update(other.to_string().as_bytes()),
    }
}

pub fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes.iter().fold(String::with_capacity(bytes.len() * 2), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

pub fn sha256_hex(data: &[u8]) -> String {
    hex(&Sha256::digest(data))
}

/// SHA-256 of a value with object keys sorted, independent of insertion order.
pub fn canonical_hash(v: &Value) -> String {
    let mut h = Sha256::new();
    feed(v, &mut h);
    hex(&h.finalize())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn key_order_is_irrelevant_but_values_are_not() {
        let a: Value = serde_json::from_str(r#"{"a":1,"b":[1,{"x":1,"y":2}]}"#).unwrap();
        let b: Value = serde_json::from_str(r#"{"b":[1,{"y":2,"x":1}],"a":1}"#).unwrap();
        assert_eq!(canonical_hash(&a), canonical_hash(&b));
        assert_ne!(canonical_hash(&a), canonical_hash(&json!({"a":"1","b":[1,{"x":1,"y":2}]})));
        assert_ne!(canonical_hash(&json!(["a", "b"])), canonical_hash(&json!(["a,b"])));
    }
}
