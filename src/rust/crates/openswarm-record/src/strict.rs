//! Strict JSON for record files: the pure parser is [`openswarm_json`] (re-exported here as
//! [`parse`], [`object`], [`MAX_DEPTH`], [`MAX_NODES`], so the guest validates with the same code
//! without this crate); this module adds the record shapes: a whole-file document and JSON-lines
//! files, where every line ends in `\n` (a torn last line is a truncated record, refused), no blank
//! lines, each line at most [`crate::MAX_LINE`] bytes, every line an object.

use openswarm_proto::{Event, Input};
use serde_json::{Map, Value};

use crate::{
    files,
    replay::{EVENT_LIMIT, INPUT_KINDS, INPUT_LIMIT},
};

const MAX_NAME: usize = 128;
const MAX_WHY: usize = 4000;

pub use openswarm_json::{object, parse, Error as JsonError, MAX_DEPTH, MAX_NODES};

use crate::error::RecordError;

pub(crate) fn cut(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

/// A recorded digest: `sha256:` and 64 lowercase hex, or the 64 lowercase hex alone (the shapes
/// record, recipe and image digests are written in).
pub fn digest(s: &str) -> bool {
    hex64(s.strip_prefix("sha256:").unwrap_or(s))
}

/// Exactly 64 lowercase hex characters.
pub fn hex64(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f'))
}

/// A whole-file document, strict, an object: for `config.json`, `world.json`, `final.json`,
/// `manifest.json`.
pub fn document(file: &'static str, raw: &[u8]) -> Result<Map<String, Value>, RecordError> {
    object(raw).map_err(|why| RecordError::invalid(file, why.to_string()))
}

/// The lines of a JSON-lines record: `(line number, object)`.
pub type Lines = Vec<(usize, Map<String, Value>)>;

/// Every line of a JSON-lines record, strict: `(line number, object)`. At most `max_lines` lines of
/// at most [`crate::MAX_LINE`] bytes; every line newline-terminated and an object.
pub fn lines(file: &'static str, raw: &[u8], max_lines: usize) -> Result<Lines, RecordError> {
    let mut out = Vec::new();
    let mut rest = raw;
    let mut n = 0;
    while !rest.is_empty() {
        n += 1;
        if n > max_lines {
            return Err(RecordError::at_line(file, n, format!("more than {max_lines} lines")));
        }
        let (line, tail) = match rest.iter().position(|b| *b == b'\n') {
            Some(i) => (&rest[..i], &rest[i + 1..]),
            None => {
                return Err(RecordError::at_line(file, n, "truncated: the last line has no newline"))
            }
        };
        rest = tail;
        if line.len() > crate::MAX_LINE {
            return Err(RecordError::at_line(
                file,
                n,
                format!("{} bytes, over the {} byte line bound", line.len(), crate::MAX_LINE),
            ));
        }
        if line.iter().all(u8::is_ascii_whitespace) {
            return Err(RecordError::at_line(file, n, "a blank line"));
        }
        let m = object(line).map_err(|why| RecordError::at_line(file, n, why.to_string()))?;
        out.push((n, m));
    }
    Ok(out)
}

fn bound_raw(file: &'static str, raw: &[u8]) -> Result<(), RecordError> {
    if raw.len() as u64 > crate::safe::MAX_EVIDENCE_BYTES {
        return Err(RecordError::invalid(file, "over the total evidence byte bound"));
    }
    Ok(())
}

fn plain_name(s: &str) -> bool {
    !s.is_empty() &&
        s.len() <= MAX_NAME &&
        s.bytes().all(|c| c.is_ascii_alphanumeric() || b"._:/-".contains(&c))
}

fn only_keys(
    file: &'static str,
    line: usize,
    seq: Option<u64>,
    m: &Map<String, Value>,
    allowed: &[&'static str],
) -> Result<(), RecordError> {
    for k in m.keys() {
        if !allowed.contains(&k.as_str()) {
            return Err(RecordError::Validation {
                file,
                line: Some(line),
                seq,
                field: None,
                why: format!("unknown field {:?}", cut(k, 40)),
            });
        }
    }
    Ok(())
}

fn whole(
    file: &'static str,
    line: usize,
    seq: Option<u64>,
    field: &'static str,
    v: Option<&Value>,
) -> Result<i64, RecordError> {
    match v {
        Some(Value::Number(n)) if n.is_i64() => Ok(n.as_i64().unwrap_or_default()),
        Some(Value::Number(n)) if n.is_u64() => {
            Err(RecordError::field(file, Some(line), seq, field, "out of range"))
        }
        Some(_) => Err(RecordError::field(file, Some(line), seq, field, "not a whole number")),
        None => Err(RecordError::field(file, Some(line), seq, field, "missing")),
    }
}

fn text<'a>(
    file: &'static str,
    line: usize,
    seq: Option<u64>,
    field: &'static str,
    v: Option<&'a Value>,
    max: usize,
) -> Result<Option<&'a str>, RecordError> {
    match v {
        None => Ok(None),
        Some(Value::String(s)) if s.chars().count() <= max => Ok(Some(s)),
        Some(Value::String(_)) => {
            Err(RecordError::field(file, Some(line), seq, field, format!("over {max} characters")))
        }
        Some(_) => Err(RecordError::field(file, Some(line), seq, field, "not text")),
    }
}

/// One line of the world state record (`world/state.jsonl`) as the replay check reads it.
#[derive(Debug, Clone, PartialEq)]
pub struct StateLine {
    /// The line number (1-based).
    pub line: usize,
    /// The world's move number: accepted actions so far.
    pub n: u64,
    /// `snapshot` rather than `diff`.
    pub snapshot: bool,
    /// A snapshot's point: `open`, `move` or `close`.
    pub point: Option<String>,
    /// The state or diff; `None` when the line records a skip.
    pub state: Option<Value>,
    /// Its recorded digest.
    pub digest: Option<String>,
}

/// The most lines a state record may have: a snapshot or diff per accepted action, a skip marker
/// per dropped line, and the open and close snapshots.
pub const STATE_LIMIT: usize = 2 * INPUT_LIMIT + 4;

/// `world/state.jsonl`, strictly: every line `{n, kind, t, g, state, digest}` (a snapshot adds
/// `point`, a skip has a null state and digest and says `skipped`, with `bytes` when known), `n`
/// never decreasing, a state an object with a well-formed digest.
pub fn states(raw: &[u8]) -> Result<Vec<StateLine>, RecordError> {
    const F: &str = files::STATE;
    bound_raw(F, raw)?;
    let mut out = Vec::new();
    let mut last = 0;
    for (line, mut m) in lines(F, raw, STATE_LIMIT)? {
        only_keys(
            F,
            line,
            None,
            &m,
            &["n", "kind", "t", "g", "state", "digest", "point", "skipped", "bytes"],
        )?;
        let n = match m.get("n") {
            Some(Value::Number(n)) if n.is_u64() => n.as_u64().unwrap_or_default(),
            _ => return Err(RecordError::field(F, Some(line), None, "n", "not a whole number")),
        };
        if n < last {
            return Err(RecordError::field(F, Some(line), None, "n", format!("{n} after {last}")));
        }
        last = n;
        whole(F, line, None, "t", m.get("t"))?;
        whole(F, line, None, "g", m.get("g"))?;
        let snapshot = match m.get("kind").and_then(Value::as_str) {
            Some("snapshot") => true,
            Some("diff") => false,
            _ => {
                return Err(RecordError::field(F, Some(line), None, "kind", "not snapshot or diff"))
            }
        };
        let point = text(F, line, None, "point", m.get("point"), 8)?.map(str::to_string);
        match (&point, snapshot) {
            (Some(p), true) if ["open", "move", "close"].contains(&p.as_str()) => {}
            (None, false) => {}
            _ => {
                return Err(RecordError::field(
                    F,
                    Some(line),
                    None,
                    "point",
                    "a snapshot says open, move or close; a diff says none",
                ))
            }
        }
        let (state, digest) = match (m.remove("state"), m.get("digest")) {
            (Some(s @ Value::Object(_)), Some(Value::String(d))) if crate::strict::digest(d) => {
                (Some(s), Some(d.clone()))
            }
            (Some(Value::Null), Some(Value::Null))
                if m.get("skipped").is_some_and(Value::is_string) =>
            {
                (None, None)
            }
            _ => return Err(RecordError::field(
                F,
                Some(line),
                None,
                "state",
                "an object with its sha256 digest, or null with null digest and why it was skipped",
            )),
        };
        out.push(StateLine { line, n, snapshot, point, state, digest });
    }
    Ok(out)
}

/// `inputs.jsonl`, strictly: exact contiguous `seq` from 1, non-decreasing `t`, known kinds with
/// their fields.
pub fn inputs(raw: &[u8]) -> Result<Vec<Input>, RecordError> {
    const F: &str = files::INPUTS;
    bound_raw(F, raw)?;
    let mut out = Vec::new();
    let mut last_t = 0;
    for (line, m) in lines(F, raw, INPUT_LIMIT)? {
        let claimed = m.get("seq").and_then(Value::as_u64);
        only_keys(F, line, claimed, &m, &["seq", "t", "k", "agent", "body", "why", "req"])?;
        let seq = match m.get("seq") {
            Some(Value::Number(n)) if n.is_u64() => n.as_u64().unwrap_or_default(),
            _ => {
                return Err(RecordError::field(
                    F,
                    Some(line),
                    claimed,
                    "seq",
                    "not a whole number from 1",
                ))
            }
        };
        if seq != line as u64 {
            return Err(RecordError::field(
                F,
                Some(line),
                Some(seq),
                "seq",
                format!("expected {line} (exact, contiguous from 1)"),
            ));
        }
        let t = whole(F, line, Some(seq), "t", m.get("t"))?;
        if t < 0 {
            return Err(RecordError::field(F, Some(line), Some(seq), "t", "negative"));
        }
        if t < last_t {
            return Err(RecordError::field(
                F,
                Some(line),
                Some(seq),
                "t",
                format!("{t} is before the previous input's {last_t}"),
            ));
        }
        last_t = t;
        let k = text(F, line, Some(seq), "k", m.get("k"), 16)?
            .ok_or_else(|| RecordError::field(F, Some(line), Some(seq), "k", "missing"))?;
        if !INPUT_KINDS.contains(&k) {
            return Err(RecordError::field(
                F,
                Some(line),
                Some(seq),
                "k",
                format!("unknown kind {:?} (kinds: {})", cut(k, 16), INPUT_KINDS.join(", ")),
            ));
        }
        let agent = text(F, line, Some(seq), "agent", m.get("agent"), MAX_NAME)?;
        let why = text(F, line, Some(seq), "why", m.get("why"), MAX_WHY)?;
        let req = text(F, line, Some(seq), "req", m.get("req"), MAX_NAME)?;
        if let Some(r) = req &&
            (k != "act" || !plain_name(r))
        {
            return Err(RecordError::field(
                F,
                Some(line),
                Some(seq),
                "req",
                "only an act carries a request id, a plain name",
            ));
        }
        match k {
            "act" => {
                match agent {
                    Some(a) if plain_name(a) => {}
                    Some(_) => {
                        return Err(RecordError::field(
                            F,
                            Some(line),
                            Some(seq),
                            "agent",
                            "not a plain name",
                        ));
                    }
                    None => {
                        return Err(RecordError::field(
                            F,
                            Some(line),
                            Some(seq),
                            "agent",
                            "missing: an act names its agent",
                        ));
                    }
                }
                if !matches!(m.get("body"), Some(Value::Object(_))) {
                    return Err(RecordError::field(
                        F,
                        Some(line),
                        Some(seq),
                        "body",
                        "an act's body is an object",
                    ));
                }
                if why.is_some() {
                    return Err(RecordError::field(
                        F,
                        Some(line),
                        Some(seq),
                        "why",
                        "an act has no why",
                    ));
                }
            }
            "open" | "close" => {
                if agent.is_some() || m.contains_key("body") {
                    return Err(RecordError::field(
                        F,
                        Some(line),
                        Some(seq),
                        "agent",
                        format!("an {k} has no agent or body"),
                    ));
                }
                if k == "open" && why.is_some() {
                    return Err(RecordError::field(
                        F,
                        Some(line),
                        Some(seq),
                        "why",
                        "an open has no why",
                    ));
                }
            }
            _ => unreachable!("kinds are checked above"),
        }
        let i: Input = serde_json::from_value(Value::Object(m))
            .map_err(|e| RecordError::at_line(F, line, e.to_string()))?;
        out.push(i);
    }
    Ok(out)
}

/// `events.jsonl`, strictly: exact contiguous `n` from 1, `seq` within the inputs and
/// non-decreasing, non-decreasing `t`, plain names, a reason only as text.
pub fn events(raw: &[u8], inputs: u64) -> Result<Vec<Event>, RecordError> {
    const F: &str = files::EVENTS;
    bound_raw(F, raw)?;
    let mut out = Vec::new();
    let (mut last_seq, mut last_t) = (0, i64::MIN);
    for (line, m) in lines(F, raw, EVENT_LIMIT)? {
        let n = None;
        only_keys(F, line, n, &m, &["n", "seq", "t", "actor", "kind", "data", "reason"])?;
        if m.get("n").and_then(Value::as_u64) != Some(line as u64) {
            return Err(RecordError::field(
                F,
                Some(line),
                n,
                "n",
                format!("expected {line} (exact, contiguous from 1)"),
            ));
        }
        let seq = match m.get("seq") {
            Some(Value::Number(s)) if s.is_u64() => s.as_u64().unwrap_or_default(),
            _ => return Err(RecordError::field(F, Some(line), n, "seq", "not a whole number")),
        };
        if seq > inputs || seq < last_seq {
            return Err(RecordError::field(
                F,
                Some(line),
                n,
                "seq",
                format!("{seq} is not within the {inputs} inputs in order"),
            ));
        }
        last_seq = seq;
        let t = whole(F, line, n, "t", m.get("t"))?;
        if t < last_t {
            return Err(RecordError::field(
                F,
                Some(line),
                n,
                "t",
                format!("{t} is before the previous event's {last_t}"),
            ));
        }
        last_t = t;
        for field in ["actor", "kind"] {
            match text(
                F,
                line,
                n,
                if field == "actor" { "actor" } else { "kind" },
                m.get(field),
                MAX_NAME,
            )? {
                Some(s) if plain_name(s) => {}
                Some(_) => {
                    return Err(RecordError::field(
                        F,
                        Some(line),
                        n,
                        if field == "actor" { "actor" } else { "kind" },
                        "not a plain name",
                    ));
                }
                None => {
                    return Err(RecordError::field(
                        F,
                        Some(line),
                        n,
                        if field == "actor" { "actor" } else { "kind" },
                        "missing",
                    ));
                }
            }
        }
        if !m.contains_key("data") {
            return Err(RecordError::field(F, Some(line), n, "data", "missing"));
        }
        text(F, line, n, "reason", m.get("reason"), MAX_WHY)?;
        let e: Event = serde_json::from_value(Value::Object(m))
            .map_err(|e| RecordError::at_line(F, line, e.to_string()))?;
        out.push(e);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_act_may_carry_its_request_id_and_nothing_else_may() {
        let ok = b"{\"seq\":1,\"t\":0,\"k\":\"open\"}\n\
            {\"seq\":2,\"t\":1,\"k\":\"act\",\"agent\":\"agent-1\",\"body\":{\"a\":\"ping\"},\"req\":\"agent-1-3\"}\n";
        let v = inputs(ok).unwrap();
        assert_eq!(v[1].req.as_deref(), Some("agent-1-3"));
        assert_eq!(v[0].req, None);
        let e = inputs(b"{\"seq\":1,\"t\":0,\"k\":\"open\",\"req\":\"agent-1-3\"}\n").unwrap_err();
        assert!(e.to_string().contains("req"), "{e}");
        let e = inputs(
            b"{\"seq\":1,\"t\":0,\"k\":\"act\",\"agent\":\"agent-1\",\"body\":{},\"req\":\"a b\"}\n",
        )
        .unwrap_err();
        assert!(e.to_string().contains("req"), "{e}");
    }

    #[test]
    fn jsonl_lines_are_strict() {
        let v = lines("inputs.jsonl", b"{\"a\":1}\n{\"a\":2}\n", 10).unwrap();
        assert_eq!(v.len(), 2);
        assert_eq!(v[1].0, 2);
        assert!(lines("inputs.jsonl", b"", 10).unwrap().is_empty());
        let e = lines("inputs.jsonl", b"{\"a\":1}\n{\"a\":", 10).unwrap_err();
        assert_eq!(e.to_string(), "inputs.jsonl:2: truncated: the last line has no newline");
        let e = lines("inputs.jsonl", b"{\"a\":1}\n\n{\"a\":2}\n", 10).unwrap_err();
        assert_eq!(e.to_string(), "inputs.jsonl:2: a blank line");
        let e = lines("inputs.jsonl", b"{\"a\":1}\n[1]\n", 10).unwrap_err();
        assert_eq!(e.to_string(), "inputs.jsonl:2: not a JSON object");
        let e = lines("inputs.jsonl", b"{\"a\":1}\n{\"a\":2}\n{\"a\":3}\n", 2).unwrap_err();
        assert!(e.to_string().contains("more than 2 lines"));
        let big = format!("{{\"a\":\"{}\"}}\n", "x".repeat(crate::MAX_LINE));
        let e = lines("events.jsonl", big.as_bytes(), 10).unwrap_err();
        assert!(e.to_string().contains("over the"), "{e}");
    }
}
