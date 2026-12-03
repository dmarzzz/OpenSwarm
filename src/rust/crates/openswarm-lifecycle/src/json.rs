//! Structural validation before typed decoding, preserving duplicate-key checks.
//!
//! Serde's generated visitors accept positional arrays for structs/tagged enums.
//! This protocol permits only named objects, except the explicit `facts` array.
//! Walk the bytes without constructing a `Value`, which would erase duplicates.

use std::{collections::BTreeSet, fmt};

use serde::de::{self, DeserializeSeed, MapAccess, SeqAccess, Visitor};

const MAX_DEPTH: u8 = 16;
const MAX_KEYS: usize = 32;

pub(crate) fn validate(bytes: &[u8], response: bool) -> Result<(), serde_json::Error> {
    let mut decoder = serde_json::Deserializer::from_slice(bytes);
    Shape { depth: 0, response, mode: Mode::Object }.deserialize(&mut decoder)?;
    decoder.end()
}

struct Shape {
    depth: u8,
    response: bool,
    mode: Mode,
}

#[derive(Clone, Copy)]
enum Mode {
    Object,
    Value,
    Facts,
    String,
    NullableString,
}

impl<'de> DeserializeSeed<'de> for Shape {
    type Value = ();

    fn deserialize<D: de::Deserializer<'de>>(self, decoder: D) -> Result<(), D::Error> {
        if self.depth > MAX_DEPTH {
            return Err(de::Error::custom("lifecycle JSON nesting limit"));
        }
        match self.mode {
            Mode::Object => decoder.deserialize_map(self),
            Mode::String => decoder.deserialize_string(self),
            Mode::NullableString => decoder.deserialize_option(self),
            Mode::Value | Mode::Facts => decoder.deserialize_any(self),
        }
    }
}

impl<'de> Visitor<'de> for Shape {
    type Value = ();

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("named lifecycle objects and bounded facts arrays")
    }

    fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<(), M::Error> {
        if matches!(self.mode, Mode::Facts) {
            return Err(de::Error::custom("facts must be a state string or an object array"));
        }
        let mut keys = BTreeSet::new();
        while let Some(key) = map.next_key::<String>()? {
            if keys.len() >= MAX_KEYS || keys.contains(&key) {
                return Err(de::Error::custom("duplicate or excessive lifecycle JSON keys"));
            }
            // String enums otherwise accept externally tagged object aliases;
            // protocol discriminators and state values have exact scalar forms.
            let mode = match key.as_str() {
                "protocol" | "operation" | "by" | "k" | "role" | "state" | "code" | "result" => {
                    Mode::String
                }
                "failure" => Mode::NullableString,
                "facts" if self.response => Mode::Facts,
                _ => Mode::Value,
            };
            keys.insert(key);
            map.next_value_seed(Shape { depth: self.depth + 1, response: self.response, mode })?;
        }
        Ok(())
    }

    fn visit_seq<S: SeqAccess<'de>>(self, mut sequence: S) -> Result<(), S::Error> {
        if !matches!(self.mode, Mode::Facts) {
            return Err(de::Error::custom("positional lifecycle JSON arrays are forbidden"));
        }
        let mut count = 0;
        while sequence
            .next_element_seed(Shape {
                depth: self.depth + 1,
                response: self.response,
                mode: Mode::Object,
            })?
            .is_some()
        {
            count += 1;
            if count > crate::protocol::MAX_PAGE_FACTS {
                return Err(de::Error::custom("lifecycle facts count limit"));
            }
        }
        Ok(())
    }

    fn visit_bool<E: de::Error>(self, _: bool) -> Result<(), E> {
        Ok(())
    }

    fn visit_i64<E: de::Error>(self, _: i64) -> Result<(), E> {
        Ok(())
    }

    fn visit_u64<E: de::Error>(self, _: u64) -> Result<(), E> {
        Ok(())
    }

    fn visit_f64<E: de::Error>(self, _: f64) -> Result<(), E> {
        Ok(())
    }

    fn visit_str<E: de::Error>(self, _: &str) -> Result<(), E> {
        Ok(())
    }

    fn visit_unit<E: de::Error>(self) -> Result<(), E> {
        Ok(())
    }

    fn visit_none<E: de::Error>(self) -> Result<(), E> {
        Ok(())
    }

    fn visit_some<D: de::Deserializer<'de>>(self, decoder: D) -> Result<(), D::Error> {
        decoder.deserialize_string(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_named_objects_and_object_fact_elements_are_allowed() {
        assert!(validate(br#"["openswarm.lifecycle.v1",["START","a","b"]]"#, false).is_err());
        assert!(validate(br#"{"command":["STOP",{"by":"handle","handle":"a"}]}"#, false).is_err());
        assert!(validate(br#"{"facts":[["survivors",0]]}"#, true).is_err());
        assert!(validate(br#"{"facts":[{"k":"survivors","n":0}]}"#, true).is_ok());
        assert!(validate(br#"{"facts":[{"k":"ready"}]}"#, false).is_err());
    }

    #[test]
    fn duplicate_keys_are_not_erased_by_prevalidation() {
        assert!(
            validate(br#"{"command":{"operation":"START","operation":"STOP"}}"#, false).is_err()
        );
        assert!(validate(br#"{"facts":[{"k":"ready","uid":0,"uid":1}]}"#, true).is_err());
        assert!(validate(br#"{"k":"ready","\u006b":"ready"}"#, true).is_err());
    }

    #[test]
    fn excessive_nesting_is_rejected_before_typed_decode() {
        let mut bytes = br#"{"x":"#.repeat(usize::from(MAX_DEPTH) + 2);
        bytes.extend_from_slice(b"0");
        bytes.extend(vec![b'}'; usize::from(MAX_DEPTH) + 2]);
        assert!(validate(&bytes, false).is_err());
    }

    #[test]
    fn enum_fields_require_strings_not_external_tags_or_ordinals() {
        for key in [
            "protocol",
            "operation",
            "result",
            "by",
            "k",
            "role",
            "state",
            "code",
            "failure",
            "facts",
        ] {
            assert!(validate(format!(r#"{{"{key}":{{"agent":null}}}}"#).as_bytes(), true).is_err());
        }
        assert!(validate(br#"{"operation":0}"#, false).is_err());
        assert!(validate(br#"{"failure":null,"facts":"missing"}"#, true).is_ok());
    }
}
