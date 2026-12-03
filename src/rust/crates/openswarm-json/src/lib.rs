//! openswarm-json: strict JSON on the raw text, for everything the host and the guest validate.
//!
//! One parser for every record and frame that crosses a trust boundary: the record files and the
//! Witness frames (`openswarm-record`, `openswarm-witness`), the world bundle (`openswarm-bundle`),
//! the collector's tail of a live run (`openswarm-collector`), facts and control lines. The crate
//! is a leaf: no dependency but serde and serde_json, no `unsafe`, no I/O, so the guest validates
//! with exactly the code the host does.
//!
//! What [`parse`] refuses that serde_json alone would accept: a duplicate key at any level
//! (serde_json silently keeps the last), nesting past [`MAX_DEPTH`], more than [`MAX_NODES`]
//! values, a non-finite or out-of-range number (`NaN`, `Infinity`, `1e999`), and anything after
//! the document but whitespace. [`object`] adds that the document is an object. The value is built
//! by a map visitor over serde_json's token stream, so a duplicate is seen before any `Value`
//! could normalise it. An [`Error`] is the fault as text.
//!
//! Every input is hostile until this function returns `Ok`: a caller hands it a whole text whose
//! size it has already bounded, and only the returned `Value` is looked at.
//!
//! ```
//! use openswarm_json::{object, parse};
//!
//! let v = parse(br#"{"seq": 1, "body": {"a": "ping", "x": [1, 2.5]}}"#).unwrap();
//! assert_eq!(v["body"]["x"][1], 2.5);
//! assert!(parse(br#"{"a": 1, "a": 2}"#)
//!     .unwrap_err()
//!     .to_string()
//!     .starts_with("duplicate key \"a\""));
//! assert!(parse(b"[1e999]").is_err());
//! assert!(parse(b"{} trailing").is_err());
//! assert_eq!(object(b"[]").unwrap_err().to_string(), "not a JSON object");
//! ```
#![warn(missing_docs)]

use serde::de::{self, DeserializeSeed, Deserializer, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Number, Value};

/// Deepest nesting of a value (the legacy reader's `MAX_JSON_DEPTH`).
pub const MAX_DEPTH: usize = 64;
/// Most values (objects, arrays, scalars) in one document (the legacy reader's `max_nodes`).
pub const MAX_NODES: usize = 1_000_000;

/// Why a text is not a strict JSON document: the message names the fault (a duplicate key, the
/// nesting, the value count, a non-finite number, trailing data, the top-level shape) and, from
/// serde_json, the line and column.
///
/// ```
/// let e = openswarm_json::parse(b"{\"k\": NaN}").unwrap_err();
/// assert!(!e.to_string().is_empty());
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error {
    message: String,
}

impl Error {
    /// The fault, as text.
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Error {}

impl From<serde_json::Error> for Error {
    fn from(e: serde_json::Error) -> Error {
        Error { message: e.to_string() }
    }
}

struct Seed<'a> {
    depth: usize,
    nodes: &'a mut usize,
}

impl<'de> DeserializeSeed<'de> for Seed<'_> {
    type Value = Value;

    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<Value, D::Error> {
        d.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Seed<'_> {
    type Value = Value;

    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("a JSON value")
    }

    fn visit_bool<E: de::Error>(mut self, v: bool) -> Result<Value, E> {
        self.node()?;
        Ok(Value::Bool(v))
    }

    fn visit_i64<E: de::Error>(mut self, v: i64) -> Result<Value, E> {
        self.node()?;
        Ok(Value::Number(v.into()))
    }

    fn visit_u64<E: de::Error>(mut self, v: u64) -> Result<Value, E> {
        self.node()?;
        Ok(Value::Number(v.into()))
    }

    fn visit_f64<E: de::Error>(mut self, v: f64) -> Result<Value, E> {
        self.node()?;
        if !v.is_finite() {
            return Err(E::custom("a non-finite number"));
        }
        Number::from_f64(v).map(Value::Number).ok_or_else(|| E::custom("a number out of range"))
    }

    fn visit_str<E: de::Error>(mut self, v: &str) -> Result<Value, E> {
        self.node()?;
        Ok(Value::String(v.to_owned()))
    }

    fn visit_string<E: de::Error>(mut self, v: String) -> Result<Value, E> {
        self.node()?;
        Ok(Value::String(v))
    }

    fn visit_unit<E: de::Error>(mut self) -> Result<Value, E> {
        self.node()?;
        Ok(Value::Null)
    }

    fn visit_none<E: de::Error>(mut self) -> Result<Value, E> {
        self.node()?;
        Ok(Value::Null)
    }

    fn visit_seq<A: SeqAccess<'de>>(mut self, mut seq: A) -> Result<Value, A::Error> {
        self.node()?;
        let depth = self.depth + 1;
        if depth > MAX_DEPTH {
            return Err(de::Error::custom(format!("nesting over {MAX_DEPTH} levels")));
        }
        let mut out = Vec::new();
        while let Some(v) = seq.next_element_seed(Seed { depth, nodes: self.nodes })? {
            out.push(v);
        }
        Ok(Value::Array(out))
    }

    fn visit_map<A: MapAccess<'de>>(mut self, mut map: A) -> Result<Value, A::Error> {
        self.node()?;
        let depth = self.depth + 1;
        if depth > MAX_DEPTH {
            return Err(de::Error::custom(format!("nesting over {MAX_DEPTH} levels")));
        }
        let mut out = Map::new();
        while let Some(k) = map.next_key::<String>()? {
            let v = map.next_value_seed(Seed { depth, nodes: self.nodes })?;
            if out.insert(k.clone(), v).is_some() {
                let shown: String = k.chars().take(40).collect();
                return Err(de::Error::custom(format!("duplicate key {shown:?}")));
            }
        }
        Ok(Value::Object(out))
    }
}

impl Seed<'_> {
    fn node<E: de::Error>(&mut self) -> Result<(), E> {
        *self.nodes += 1;
        if *self.nodes > MAX_NODES {
            return Err(E::custom(format!("over {MAX_NODES} values")));
        }
        Ok(())
    }
}

/// One strict JSON document from `raw`: whitespace around it is allowed, nothing else.
///
/// ```
/// let v = openswarm_json::parse(b" {\"a\": [1, 2]} \n").unwrap();
/// assert_eq!(v["a"][1], 2);
/// assert!(openswarm_json::parse(b"{}{}").is_err());
/// ```
pub fn parse(raw: &[u8]) -> Result<Value, Error> {
    let mut d = serde_json::Deserializer::from_slice(raw);
    let mut nodes = 0;
    let v = Seed { depth: 0, nodes: &mut nodes }.deserialize(&mut d)?;
    d.end()?;
    Ok(v)
}

/// A strict JSON *object* from `raw` (an array or scalar at the top is refused, as serde would
/// otherwise take a positional array for a struct).
///
/// ```
/// let m = openswarm_json::object(br#"{"k": "open", "seq": 1}"#).unwrap();
/// assert_eq!(m["seq"], 1);
/// assert!(openswarm_json::object(br#"["open", 1]"#).is_err());
/// ```
pub fn object(raw: &[u8]) -> Result<Map<String, Value>, Error> {
    match parse(raw)? {
        Value::Object(m) => Ok(m),
        _ => Err(Error { message: "not a JSON object".into() }),
    }
}

/// Apply a JSON merge patch (RFC 7396) to `target` in place: an object patch sets each of its keys,
/// recursively, and removes a key whose value is `null`; any other patch replaces the target. The
/// world state record's diffs are merge patches (`src/docs/reference/run-record.md`), so a reader
/// rebuilds the state at a move from the snapshot before it and the diffs after it. Recursion
/// follows the patch's depth, which [`parse`] bounds at [`MAX_DEPTH`].
///
/// ```
/// use serde_json::json;
///
/// let mut board = json!({"rows": {"0": "x..", "1": "..."}, "turn": "o"});
/// openswarm_json::merge_patch(&mut board, &json!({"rows": {"1": ".o."}, "turn": "x"}));
/// assert_eq!(board, json!({"rows": {"0": "x..", "1": ".o."}, "turn": "x"}));
/// openswarm_json::merge_patch(&mut board, &json!({"turn": null}));
/// assert_eq!(board, json!({"rows": {"0": "x..", "1": ".o."}}));
/// ```
pub fn merge_patch(target: &mut Value, patch: &Value) {
    let Value::Object(p) = patch else {
        *target = patch.clone();
        return;
    };
    if !target.is_object() {
        *target = Value::Object(Map::new());
    }
    let Value::Object(t) = target else { return };
    for (k, v) in p {
        if v.is_null() {
            t.remove(k);
        } else {
            merge_patch(t.entry(k.clone()).or_insert(Value::Null), v);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merge_patch_follows_rfc_7396_appendix_a() {
        use serde_json::json;
        // the RFC's own examples (Appendix A), target, patch, result
        let cases = [
            (json!({"a": "b"}), json!({"a": "c"}), json!({"a": "c"})),
            (json!({"a": "b"}), json!({"b": "c"}), json!({"a": "b", "b": "c"})),
            (json!({"a": "b"}), json!({"a": null}), json!({})),
            (json!({"a": "b", "b": "c"}), json!({"a": null}), json!({"b": "c"})),
            (json!({"a": ["b"]}), json!({"a": "c"}), json!({"a": "c"})),
            (json!({"a": "c"}), json!({"a": ["b"]}), json!({"a": ["b"]})),
            (
                json!({"a": {"b": "c"}}),
                json!({"a": {"b": "d", "c": null}}),
                json!({"a": {"b": "d"}}),
            ),
            (json!({"a": [{"b": "c"}]}), json!({"a": [1]}), json!({"a": [1]})),
            (json!(["a", "b"]), json!(["c", "d"]), json!(["c", "d"])),
            (json!({"a": "b"}), json!(["c"]), json!(["c"])),
            (json!({"a": "foo"}), json!(null), json!(null)),
            (json!({"a": "foo"}), json!("bar"), json!("bar")),
            (json!({"e": null}), json!({"a": 1}), json!({"e": null, "a": 1})),
            (json!([1, 2]), json!({"a": "b", "c": null}), json!({"a": "b"})),
            (json!({}), json!({"a": {"bb": {"ccc": null}}}), json!({"a": {"bb": {}}})),
        ];
        for (mut target, patch, want) in cases {
            merge_patch(&mut target, &patch);
            assert_eq!(target, want, "patch {patch}");
        }
    }

    #[test]
    fn duplicate_keys_depth_and_numbers() {
        assert!(parse(br#"{"a":1,"b":[1,2,{"c":null}]}"#).is_ok());
        assert!(parse(br#"{"a":1,"a":2}"#)
            .unwrap_err()
            .to_string()
            .starts_with("duplicate key \"a\""));
        assert!(parse(br#"{"x":{"a":1,"a":2}}"#)
            .unwrap_err()
            .to_string()
            .contains("duplicate key"));
        let deep = format!("{}1{}", "[".repeat(65), "]".repeat(65));
        assert!(
            parse(deep.as_bytes()).unwrap_err().to_string().contains("nesting over 64"),
            "{deep}"
        );
        let ok = format!("{}1{}", "[".repeat(64), "]".repeat(64));
        assert!(parse(ok.as_bytes()).is_ok());
        assert!(parse(b"1e999").is_err());
        assert!(parse(b"NaN").is_err());
        assert!(parse(b"[Infinity]").is_err());
        assert!(parse(b"{} x").is_err());
        assert!(parse(b"{}{}").is_err());
        assert!(object(b"[]").is_err());
        assert!(object(b"  {\"a\":\"\\u00e9\"}\n").is_ok());
        let e = object(b"[]").unwrap_err();
        assert_eq!(
            (e.message(), e.to_string().as_str()),
            ("not a JSON object", "not a JSON object")
        );
    }

    #[test]
    fn the_value_count_is_bounded() {
        let many = format!("[{}]", "0,".repeat(MAX_NODES).trim_end_matches(','));
        assert!(parse(many.as_bytes()).unwrap_err().to_string().contains("over 1000000 values"));
    }
}
