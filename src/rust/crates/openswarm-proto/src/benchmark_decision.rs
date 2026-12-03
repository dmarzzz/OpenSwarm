//! Pure, bounded Responses decoding for the finite Echo benchmark.
//!
//! This module performs no capture, transport, logging or identity authentication. Callers supply
//! independently pinned requested/served models and complete raw bytes, before JSON normalization.
//! No-body and interrupted transport remain distinct; neither proves a zero-byte upstream reply.
//! The decision is not an authoritative workload verdict: native facts and world replay still join
//! it.

use std::{cell::Cell, fmt};

use serde::de::{self, DeserializeSeed, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Number, Value};
use sha2::{Digest, Sha256};

mod profile;

pub use profile::{
    observe_echo_profile, EchoProfileObservation, Observed, ProfileVerdict, ReasoningEffort,
    ReasoningTokens, ServedTier, MAX_SAFE_REASONING_TOKENS,
};

/// Decoder behavior identifier. The source/corpus digests also belong in the execution pins.
pub const DECODER: &str = "openswarm.responses-decoder/1";
/// Complete response bound, matching the benchmark guest's existing HTTP reply ceiling.
pub const MAX_RESPONSE_BYTES: usize = 1024 * 1024;
/// Maximum permitted caller-supplied UTF-8 decision-text bound.
pub const MAX_DECISION_BYTES: usize = 4096;
/// Maximum container nesting; the root object is depth one. Strings do not add nesting.
pub const RESPONSE_DEPTH: usize = 8;
/// Maximum container nesting in the JSON text, including the root decision object.
pub const DECISION_DEPTH: usize = 3;
/// Numeric lexemes outside strings are at most this many ASCII bytes, including sign/exponent.
pub const MAX_NUMBER_BYTES: usize = 128;
/// Absolute explicit exponent bound. Together with the lexeme cap this excludes float overflow
/// and underflow boundaries where otherwise-valid provider metadata could decode differently.
pub const MAX_EXPONENT: u32 = 100;

/// Successful decoding retains only the fixed permutation, never arbitrary upstream content.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Decision {
    order: [u8; 10],
}

impl Decision {
    pub fn order(&self) -> &[u8; 10] {
        &self.order
    }

    /// Sorted-key, compact JSON with one canonical spelling per accepted decision.
    pub fn canonical_bytes(&self) -> Vec<u8> {
        let mut bytes = b"{\"order\":[".to_vec();
        for (i, value) in self.order.iter().enumerate() {
            if i != 0 {
                bytes.push(b',');
            }
            bytes.push(b'0' + value);
        }
        bytes.extend_from_slice(b"]}");
        bytes
    }

    /// SHA-256 of canonical decision bytes; this is not the upstream raw-body digest.
    pub fn sha256(&self) -> [u8; 32] {
        Sha256::digest(self.canonical_bytes()).into()
    }
}

/// Trusted adapter outcome. An interrupted or truncated body must use `TransportFailure`.
/// Debug is intentionally absent because a complete body may contain sensitive text.
pub enum Input<'a> {
    NoBody,
    TransportFailure,
    Complete { status: u16, body: &'a [u8] },
}

/// Independently supplied execution pins, never inferred from the response being checked.
pub struct Pins<'a> {
    pub requested_model: &'a str,
    pub served_model: &'a str,
    pub max_decision_bytes: usize,
}

/// Bounded error codes contain no body fragments, arbitrary keys or provider errors.
/// Configuration and Transport are adapter/configuration failures, not A14 output verdicts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    Configuration,
    Transport,
    NoBody,
    Refused,
    Incomplete,
    Outputs,
    Model,
    Json,
    Size,
    Depth,
    Schema,
    Duplicate,
}

impl Error {
    pub fn code(self) -> &'static str {
        match self {
            Self::Configuration => "configuration",
            Self::Transport => "transport",
            Self::NoBody => "no-body",
            Self::Refused => "refused",
            Self::Incomplete => "incomplete",
            Self::Outputs => "outputs",
            Self::Model => "model",
            Self::Json => "json",
            Self::Size => "size",
            Self::Depth => "depth",
            Self::Schema => "schema",
            Self::Duplicate => "duplicate",
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.code())
    }
}

impl std::error::Error for Error {}

/// Decode one attempt. Precedence is configuration, requested pin, transport/status, response
/// size/UTF-8/depth/numeric bounds/JSON/duplicates, response shape/served pin/status/output,
/// then decision size/UTF-8/depth/numeric bounds/JSON/duplicates/schema. Numeric bounds fail
/// as `json`, as do syntax errors; both precede duplicate-key errors.
/// Model aliases are never resolved; distinct requested and served pins are supported explicitly.
pub fn decode(input: Input<'_>, requested_model: &str, pins: &Pins<'_>) -> Result<Decision, Error> {
    let value = response(input, requested_model, pins)?;
    output(&value, pins)
}

fn response(input: Input<'_>, requested_model: &str, pins: &Pins<'_>) -> Result<Value, Error> {
    let model_pin = |s: &str| !s.is_empty() && s.len() <= 128 && !s.chars().any(char::is_control);
    if !model_pin(pins.requested_model) ||
        !model_pin(pins.served_model) ||
        !(1..=MAX_DECISION_BYTES).contains(&pins.max_decision_bytes)
    {
        return Err(Error::Configuration);
    }
    if requested_model != pins.requested_model {
        return Err(Error::Model);
    }
    let body = match input {
        Input::NoBody => return Err(Error::NoBody),
        Input::TransportFailure => return Err(Error::Transport),
        Input::Complete { status, .. } if !(100..=599).contains(&status) => {
            return Err(Error::Configuration)
        }
        Input::Complete { status, .. } if !(200..300).contains(&status) => {
            return Err(Error::Refused)
        }
        Input::Complete { body: [], .. } => return Err(Error::NoBody),
        Input::Complete { body, .. } => body,
    };
    let value = strict_json(body, MAX_RESPONSE_BYTES, RESPONSE_DEPTH)?;
    let object = value.as_object().ok_or(Error::Schema)?;
    if object.get("model").and_then(Value::as_str) != Some(pins.served_model) {
        return Err(Error::Model);
    }
    if object.get("status").and_then(Value::as_str) != Some("completed") {
        return Err(Error::Incomplete);
    }
    Ok(value)
}

fn output(value: &Value, pins: &Pins<'_>) -> Result<Decision, Error> {
    let object = value.as_object().ok_or(Error::Schema)?;
    let output = object.get("output").and_then(Value::as_array).ok_or(Error::Outputs)?;
    let mut text = None;
    for entry in output {
        match entry.get("type").and_then(Value::as_str) {
            Some("reasoning") => continue,
            Some("message") => {}
            _ => return Err(Error::Outputs),
        }
        for part in entry.get("content").and_then(Value::as_array).ok_or(Error::Outputs)? {
            match part.get("type").and_then(Value::as_str) {
                Some("refusal") => return Err(Error::Refused),
                Some("output_text") => {}
                _ => return Err(Error::Outputs),
            }
            let next = part.get("text").and_then(Value::as_str).ok_or(Error::Outputs)?;
            if text.replace(next).is_some() {
                return Err(Error::Outputs);
            }
        }
    }
    decode_text(text.ok_or(Error::Outputs)?.as_bytes(), pins.max_decision_bytes)
}

/// Additional fixed Echo profile; the generic `decode/1` contract remains unchanged.
pub const ECHO_PROFILE: &str = "openswarm.echo-model-profile/1";

/// Profile mismatch is terminal for the fixed workload, separate from A14 decoder verdicts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EchoProfileError {
    Decision(Error),
    Profile,
}

impl EchoProfileError {
    pub fn code(self) -> &'static str {
        match self {
            Self::Decision(error) => error.code(),
            Self::Profile => "model-profile",
        }
    }
}

impl fmt::Display for EchoProfileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.code())
    }
}

impl std::error::Error for EchoProfileError {}

/// Parse the same strict envelope as `decode/1`, then check the fixed profile before
/// deciding whether a permutation is valid. A profile failure never spends retries.
/// `default` is the actual served tier. Missing reasoning-token accounting is not zero.
/// An effort echo is optional, but cannot contradict the pinned request. This validates
/// response bytes only; request capture, binary provenance and native acceptance are separate.
/// Envelope errors retain `decode/1` precedence; profile failures precede output/decision errors.
pub fn decode_echo(
    input: Input<'_>,
    requested_model: &str,
    pins: &Pins<'_>,
) -> Result<Decision, EchoProfileError> {
    let value = response(input, requested_model, pins).map_err(EchoProfileError::Decision)?;
    if profile::from_response(&value).verdict != ProfileVerdict::Match {
        return Err(EchoProfileError::Profile);
    }
    output(&value, pins).map_err(EchoProfileError::Decision)
}

fn decode_text(text: &[u8], max_bytes: usize) -> Result<Decision, Error> {
    let value = strict_json(text, max_bytes, DECISION_DEPTH)?;
    let object = value.as_object().ok_or(Error::Schema)?;
    if object.len() != 1 {
        return Err(Error::Schema);
    }
    let items = object.get("order").and_then(Value::as_array).ok_or(Error::Schema)?;
    if items.len() != 10 {
        return Err(Error::Schema);
    }
    let mut order = [0; 10];
    let mut seen = 0u16;
    for (at, item) in items.iter().enumerate() {
        let number = item.as_u64().filter(|n| *n < 10).ok_or(Error::Schema)? as u8;
        let bit = 1u16 << number;
        if seen & bit != 0 {
            return Err(Error::Schema);
        }
        seen |= bit;
        order[at] = number;
    }
    Ok(Decision { order })
}

// Preflight bounds recursive parsing before allocation. Only containers count toward depth;
// braces in strings are opaque. Syntax remains serde_json's responsibility.
fn depth_bound(bytes: &[u8], limit: usize) -> Result<(), Error> {
    let (mut depth, mut string, mut escape) = (0usize, false, false);
    for byte in bytes {
        if string {
            if escape {
                escape = false;
            } else if *byte == b'\\' {
                escape = true;
            } else if *byte == b'"' {
                string = false;
            }
        } else {
            match byte {
                b'"' => string = true,
                b'{' | b'[' => {
                    depth += 1;
                    if depth > limit {
                        return Err(Error::Depth);
                    }
                }
                b'}' | b']' => depth = depth.saturating_sub(1),
                _ => {}
            }
        }
    }
    Ok(())
}

// This decoder-local preflight runs before either language's numeric conversion. A 128-byte
// mantissa with exponent magnitude <=100 stays comfortably inside finite f64 magnitudes.
// JSON grammar (including leading zeros, signs and decimal syntax) remains the parser's job.
fn number_bounds(bytes: &[u8]) -> Result<(), Error> {
    let (mut at, mut string, mut escape) = (0, false, false);
    while let Some(&byte) = bytes.get(at) {
        if string {
            if escape {
                escape = false;
            } else if byte == b'\\' {
                escape = true;
            } else if byte == b'"' {
                string = false;
            }
        } else if byte == b'"' {
            string = true;
        } else if byte == b'-' || byte.is_ascii_digit() {
            let start = at;
            while bytes
                .get(at)
                .is_some_and(|byte| matches!(byte, b'0'..=b'9' | b'+' | b'-' | b'.' | b'e' | b'E'))
            {
                at += 1;
            }
            let token = &bytes[start..at];
            if token.len() > MAX_NUMBER_BYTES {
                return Err(Error::Json);
            }
            if let Some(e) = token.iter().position(|byte| matches!(byte, b'e' | b'E')) {
                let exponent = &token[e + 1..];
                let digits = exponent
                    .strip_prefix(b"+")
                    .or_else(|| exponent.strip_prefix(b"-"))
                    .unwrap_or(exponent);
                if digits.is_empty() {
                    return Err(Error::Json);
                }
                let mut magnitude = 0;
                for digit in digits {
                    if !digit.is_ascii_digit() {
                        return Err(Error::Json);
                    }
                    magnitude = magnitude * 10 + u32::from(digit - b'0');
                    if magnitude > MAX_EXPONENT {
                        return Err(Error::Json);
                    }
                }
            }
            continue;
        }
        at += 1;
    }
    Ok(())
}

fn strict_json(bytes: &[u8], max_bytes: usize, depth: usize) -> Result<Value, Error> {
    if bytes.len() > max_bytes {
        return Err(Error::Size);
    }
    std::str::from_utf8(bytes).map_err(|_| Error::Json)?;
    depth_bound(bytes, depth)?;
    number_bounds(bytes)?;
    let duplicate = Cell::new(false);
    let mut deserializer = serde_json::Deserializer::from_slice(bytes);
    let value = Strict(&duplicate).deserialize(&mut deserializer).map_err(|_| Error::Json)?;
    deserializer.end().map_err(|_| Error::Json)?;
    if duplicate.get() {
        return Err(Error::Duplicate);
    }
    Ok(value)
}

// Decode every key before comparing it, including ignored provider metadata. Continue after
// duplicates so a later syntax error has the same precedence in Rust and the Python evaluator.
struct Strict<'a>(&'a Cell<bool>);

impl<'de> DeserializeSeed<'de> for Strict<'_> {
    type Value = Value;

    fn deserialize<D: de::Deserializer<'de>>(self, d: D) -> Result<Value, D::Error> {
        d.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Strict<'_> {
    type Value = Value;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("JSON")
    }

    fn visit_bool<E: de::Error>(self, value: bool) -> Result<Value, E> {
        Ok(Value::Bool(value))
    }

    fn visit_i64<E: de::Error>(self, value: i64) -> Result<Value, E> {
        Ok(Value::Number(value.into()))
    }

    fn visit_u64<E: de::Error>(self, value: u64) -> Result<Value, E> {
        Ok(Value::Number(value.into()))
    }

    fn visit_f64<E: de::Error>(self, value: f64) -> Result<Value, E> {
        Number::from_f64(value).map(Value::Number).ok_or_else(|| E::custom("finite JSON number"))
    }

    fn visit_str<E: de::Error>(self, value: &str) -> Result<Value, E> {
        Ok(Value::String(value.to_owned()))
    }

    fn visit_string<E: de::Error>(self, value: String) -> Result<Value, E> {
        Ok(Value::String(value))
    }

    fn visit_unit<E: de::Error>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Value, A::Error> {
        let mut values = Vec::new();
        while let Some(value) = seq.next_element_seed(Strict(self.0))? {
            values.push(value);
        }
        Ok(Value::Array(values))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Value, A::Error> {
        let mut values = Map::new();
        while let Some(key) = map.next_key::<String>()? {
            let value = map.next_value_seed(Strict(self.0))?;
            if values.insert(key, value).is_some() {
                self.0.set(true);
            }
        }
        Ok(Value::Object(values))
    }
}
