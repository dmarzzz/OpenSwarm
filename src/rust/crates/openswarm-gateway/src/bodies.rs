//! `bodies.jsonl`: the exact prompt and reply of every admitted model call, one JSON line per call
//! once it is settled, for a person reading a run (`[gateway] record_bodies`,
//! docs/specs/LIVE_API.md §9.2). Off unless the gateway's config says `record_bodies: true`;
//! `openswarm run` turns it on by default on the development profile.
//!
//! A line: `{"call", "request", "agent", "model", "route", "t", "requestBody", "responseBody",
//! "status", "truncated": {"request", "response"}}`. `t` is the call's admission time,
//! `calls.jsonl`'s and `spend.jsonl`'s `at_ms`, so the three files join on `call`. `requestBody` is
//! the JSON body as sent upstream (after the gateway's policy rewrite; the key travels only in a
//! header, so it is never in it). `responseBody` is the JSON body received, the concatenated SSE
//! text as one string for a streamed reply, or `null` when no body came back (a timeout, a
//! connect or transport failure). Headers are never recorded. The provider key is redacted from
//! each side before it is cut, any tail of a cut side that begins the key is dropped, and the
//! whole line is redacted again before it is written.
//!
//! **Caps.** Each side keeps at most [`MAX_SIDE`] bytes of its body as received (or as sent). A
//! JSON body over it is replaced by a string holding its first [`MAX_SIDE`] bytes, a streamed
//! reply's text is cut at [`MAX_SIDE`] bytes, and the side's `truncated` flag is set. The cap
//! counts body bytes, before the JSON string escaping a text side gets, so a line is at most a few
//! times `2 × MAX_SIDE`; the file as a whole is bounded by the ledger's `max_bodies_bytes`. A
//! streamed reply is teed as it passes through ([`Tee`]): never more than the cap (plus a key's
//! length, so the key can be redacted before the cut) is held, and the guest's stream is never
//! waited on.
//!
//! **A debugging record, not accounting.** A bodies problem never fails the ledger: at the file's
//! bound, on a write error, or with the writer's queue full for the settle wait, recording stops
//! for the rest of the run, once, and the last line says why ([`stopped_line`]:
//! `{"call": null, "stopped": "cap" | "write-error" | "queue-full", "t": <ms>}`) when the file can
//! still be written. The run's manifest carries the reason as `bodiesStopped`.
//!
//! **Which calls.** Every admitted call that settles in this process, mock calls included. A
//! request refused before admission has no call number and nothing was sent upstream: it has no
//! line (a guest's refused requests cost no budget, so recording them would let a guest fill the
//! file). A call cancelled by a shutdown and settled by the backstop has none either. The file has
//! no reconciliation against the journal; readers tolerate a torn last line.

use std::borrow::Cow;

use serde::Serialize;
use serde_json::{value::RawValue, Value};

/// The file, in the run directory beside `spend.jsonl`.
pub const BODIES: &str = "bodies.jsonl";
/// The most body bytes kept per side: 1 MiB.
pub const MAX_SIDE: usize = 1 << 20;
/// Bytes a [`Tee`] holds past the cap: at least a key's length (keys are at most 4 KiB), so a key
/// straddling the cut is redacted whole before the cut.
const SLACK: usize = 4 << 10;

/// The last line of a stopped `bodies.jsonl`: why recording stopped and when (unix ms).
pub fn stopped_line(why: &str, t: i64) -> Vec<u8> {
    let mut v = serde_json::to_vec(&serde_json::json!({"call": null, "stopped": why, "t": t}))
        .expect("a stop line serializes");
    v.push(b'\n');
    v
}

/// A copy of the first bytes of a body (the cap plus a key's length), fed as the body passes, with
/// the total seen.
#[derive(Debug, Default, Clone)]
pub struct Tee {
    buf: Vec<u8>,
    total: u64,
}

impl Tee {
    pub fn new() -> Tee {
        Tee::default()
    }

    /// Keep what still fits under the cap; count the rest.
    pub fn feed(&mut self, data: &[u8]) {
        let room = (MAX_SIDE + SLACK).saturating_sub(self.buf.len());
        self.buf.extend_from_slice(&data[..data.len().min(room)]);
        self.total = self.total.saturating_add(data.len() as u64);
    }

    /// Whether bytes went by that are not held.
    pub fn truncated(&self) -> bool {
        self.total > self.buf.len() as u64
    }

    pub fn bytes(&self) -> &[u8] {
        &self.buf
    }
}

/// What came back for a call.
#[derive(Debug, Clone)]
pub struct Reply {
    pub tee: Tee,
    /// The upstream said `text/event-stream`: the side is the stream's text.
    pub sse: bool,
}

/// One call's line, before encoding.
#[derive(Debug, Clone)]
pub struct Entry<'a> {
    pub call: u64,
    pub request: &'a str,
    pub agent: &'a str,
    pub model: &'a str,
    pub route: &'a str,
    /// The admission time (unix ms), `calls.jsonl`'s `at_ms`.
    pub t: i64,
    /// The body as sent upstream (compact JSON, as the gateway serialized it).
    pub request_body: &'a [u8],
    /// `None`: no body came back.
    pub reply: Option<&'a Reply>,
    pub status: u16,
}

#[derive(Serialize)]
#[serde(untagged)]
enum Side {
    Raw(Box<RawValue>),
    Json(Value),
    Text(String),
}

#[derive(Serialize)]
struct Flags {
    request: bool,
    response: bool,
}

#[derive(Serialize)]
struct Line<'a> {
    call: u64,
    request: &'a str,
    agent: &'a str,
    model: &'a str,
    route: &'a str,
    t: i64,
    #[serde(rename = "requestBody")]
    request_body: Side,
    #[serde(rename = "responseBody")]
    response_body: Option<Side>,
    status: u16,
    truncated: Flags,
}

/// The first `n` bytes of `b` as text: a character cut by the limit is dropped, other invalid UTF-8
/// replaced.
fn text_prefix(b: &[u8], n: usize) -> Cow<'_, str> {
    let b = &b[..b.len().min(n)];
    match std::str::from_utf8(b) {
        Ok(s) => Cow::Borrowed(s),
        // Only an incomplete sequence at the very end: the cut landed inside a character.
        Err(e) if e.error_len().is_none() => String::from_utf8_lossy(&b[..e.valid_up_to()]),
        Err(_) => String::from_utf8_lossy(b),
    }
}

/// One side's kept bytes and whether it was cut: `key` redacted from everything held, then the cap
/// applied, then (when cut) any tail of at least four bytes that begins the key dropped, so no part
/// of a key straddling the cut survives.
fn keep<'a>(b: &'a [u8], held_cut: bool, key: Option<&str>) -> (Cow<'a, [u8]>, bool) {
    let key = key.filter(|k| !k.is_empty()).map(str::as_bytes);
    let mut kept: Cow<'a, [u8]> = match key {
        Some(k) if memchr::memmem::find(b, k).is_some() => {
            let k = std::str::from_utf8(k).unwrap_or_default();
            Cow::Owned(crate::server::redact(bytes::Bytes::copy_from_slice(b), k).to_vec())
        }
        _ => Cow::Borrowed(b),
    };
    let mut cut = held_cut;
    if kept.len() > MAX_SIDE {
        match &mut kept {
            Cow::Borrowed(s) => *s = &s[..MAX_SIDE],
            Cow::Owned(v) => v.truncate(MAX_SIDE),
        }
        cut = true;
    }
    if cut && let Some(k) = key {
        let strip = (4..k.len()).rev().find(|&n| kept.ends_with(&k[..n])).unwrap_or(0);
        if strip > 0 {
            let len = kept.len() - strip;
            match &mut kept {
                Cow::Borrowed(s) => *s = &s[..len],
                Cow::Owned(v) => v.truncate(len),
            }
        }
    }
    (kept, cut)
}

impl Entry<'_> {
    /// The line, newline-terminated, with no occurrence or cut-off start of `key` in it.
    pub fn encode(&self, key: Option<&str>) -> Vec<u8> {
        let (req, req_cut) = keep(self.request_body, false, key);
        let request_body = if req_cut {
            Side::Text(text_prefix(&req, MAX_SIDE).into_owned())
        } else {
            match serde_json::from_slice::<Box<RawValue>>(&req) {
                Ok(raw) => Side::Raw(raw),
                Err(_) => Side::Text(String::from_utf8_lossy(&req).into_owned()),
            }
        };
        let (response_body, resp_cut) = match self.reply {
            None => (None, false),
            Some(r) => {
                let (b, cut) = keep(r.tee.bytes(), r.tee.truncated(), key);
                let side = if r.sse || cut {
                    Side::Text(text_prefix(&b, MAX_SIDE).into_owned())
                } else {
                    // Parsed and written compact: a pretty-printed reply's newlines must not split
                    // the line.
                    match serde_json::from_slice::<Value>(&b) {
                        Ok(v) => Side::Json(v),
                        Err(_) => Side::Text(String::from_utf8_lossy(&b).into_owned()),
                    }
                };
                (Some(side), cut)
            }
        };
        let line = Line {
            call: self.call,
            request: self.request,
            agent: self.agent,
            model: self.model,
            route: self.route,
            t: self.t,
            request_body,
            response_body,
            status: self.status,
            truncated: Flags { request: req_cut, response: resp_cut },
        };
        let mut text = serde_json::to_vec(&line).expect("a bodies line serializes");
        if let Some(k) = key {
            text = crate::server::redact(text.into(), k).to_vec();
        }
        text.push(b'\n');
        text
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry<'a>(body: &'a [u8], reply: Option<&'a Reply>) -> Entry<'a> {
        Entry {
            call: 3,
            request: "r-1",
            agent: "local/agent-1",
            model: "m",
            route: "/v1/responses",
            t: 1_700_000_000_000,
            request_body: body,
            reply,
            status: 200,
        }
    }

    fn parse(line: &[u8]) -> Value {
        assert_eq!(line.last(), Some(&b'\n'));
        assert_eq!(line.iter().filter(|&&b| b == b'\n').count(), 1, "one line");
        serde_json::from_slice(line).unwrap()
    }

    #[test]
    fn a_json_call_keeps_both_bodies_as_json() {
        let mut tee = Tee::new();
        tee.feed(b"{\n  \"id\": \"r1\",\n  \"output\": [\"hi\"]\n}");
        let reply = Reply { tee, sse: false };
        let v = parse(&entry(br#"{"model":"m","input":"hello"}"#, Some(&reply)).encode(None));
        assert_eq!(
            v,
            serde_json::json!({"call": 3, "request": "r-1", "agent": "local/agent-1", "model": "m",
                "route": "/v1/responses", "t": 1_700_000_000_000_i64,
                "requestBody": {"model": "m", "input": "hello"}, "responseBody": {"id": "r1", "output": ["hi"]},
                "status": 200, "truncated": {"request": false, "response": false}})
        );
        let keys: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
        assert_eq!(
            keys,
            [
                "call",
                "request",
                "agent",
                "model",
                "route",
                "t",
                "requestBody",
                "responseBody",
                "status",
                "truncated"
            ]
        );
    }

    #[test]
    fn a_streamed_reply_is_its_text() {
        let mut tee = Tee::new();
        tee.feed(b"event: a\ndata: {\"x\":1}\n\n");
        tee.feed(b"data: [DONE]\n\n");
        let reply = Reply { tee, sse: true };
        let v = parse(&entry(b"{}", Some(&reply)).encode(None));
        assert_eq!(v["responseBody"], "event: a\ndata: {\"x\":1}\n\ndata: [DONE]\n\n");
        assert_eq!(v["truncated"]["response"], false);
    }

    #[test]
    fn each_side_is_cut_at_the_cap_and_flagged() {
        let big = format!(r#"{{"input":"x{}"}}"#, "é".repeat(MAX_SIDE));
        let mut tee = Tee::new();
        for _ in 0..3 {
            tee.feed(&vec![b'z'; MAX_SIDE / 2]);
        }
        assert!(tee.truncated());
        assert_eq!(tee.bytes().len(), MAX_SIDE + SLACK);
        let sse = Reply { tee: tee.clone(), sse: true };
        let v = parse(&entry(big.as_bytes(), Some(&sse)).encode(None));
        let req = v["requestBody"].as_str().expect("a cut JSON side is a string");
        assert!(req.len() <= MAX_SIDE && req.len() >= MAX_SIDE - 3, "{}", req.len());
        assert!(req.starts_with(r#"{"input":"xéé"#));
        assert!(!req.contains('\u{FFFD}'), "the cut lands on a character boundary");
        assert_eq!(v["responseBody"].as_str().unwrap().len(), MAX_SIDE);
        assert_eq!(v["truncated"], serde_json::json!({"request": true, "response": true}));
        // A JSON reply over the cap is a string of its first bytes, flagged.
        let json = Reply { tee, sse: false };
        let v = parse(&entry(b"{}", Some(&json)).encode(None));
        assert!(v["responseBody"].is_string());
        assert_eq!(v["truncated"], serde_json::json!({"request": false, "response": true}));
        // At exactly the cap nothing is cut.
        let mut tee = Tee::new();
        tee.feed(&vec![b'a'; MAX_SIDE]);
        assert!(!tee.truncated());
        let r = Reply { tee, sse: true };
        let v = parse(&entry(b"{}", Some(&r)).encode(None));
        assert_eq!(v["truncated"]["response"], false);
    }

    #[test]
    fn a_key_split_across_the_cut_leaves_nothing_of_it() {
        let key = "sk-live-0123456789abcdefSECRET";
        for at in [1, 4, 10, key.len() - 1] {
            // The key starts `at` bytes before the cap: its head would survive a plain cut.
            let mut body = vec![b'a'; MAX_SIDE - at];
            body.extend_from_slice(key.as_bytes());
            body.extend_from_slice(&[b'b'; 100]);
            let mut tee = Tee::new();
            tee.feed(&body);
            let reply = Reply { tee, sse: true };
            let line = entry(&body, Some(&reply)).encode(Some(key));
            let text = String::from_utf8(line.clone()).unwrap();
            for n in 4..=key.len() {
                assert!(!text.contains(&key[..n]), "at {at}: {n} bytes of the key survive");
            }
            let v = parse(&line);
            assert_eq!(v["truncated"], serde_json::json!({"request": true, "response": true}));
            let side = v["responseBody"].as_str().unwrap();
            assert!(side.len() <= MAX_SIDE && side.len() + at >= MAX_SIDE - 3, "{}", side.len());
        }
        // Redacted before the cut: a key wholly under the cap becomes [redacted], kept.
        let mut body = br#"{"k":""#.to_vec();
        body.extend_from_slice(key.as_bytes());
        body.extend_from_slice(br#""}"#);
        let v = parse(&entry(&body, None).encode(Some(key)));
        assert_eq!(v["requestBody"], serde_json::json!({"k": "[redacted]"}));
    }

    #[test]
    fn the_stop_line_names_its_reason() {
        let v = parse(&stopped_line("cap", 5));
        assert_eq!(v, serde_json::json!({"call": null, "stopped": "cap", "t": 5}));
    }

    #[test]
    fn no_reply_is_null_and_the_key_is_redacted() {
        let v = parse(&entry(br#"{"note":"sk-KEY-1"}"#, None).encode(Some("sk-KEY-1")));
        assert_eq!(v["responseBody"], Value::Null);
        assert_eq!(v["requestBody"], serde_json::json!({"note": "[redacted]"}));
        let mut tee = Tee::new();
        tee.feed(b"not json");
        let r = Reply { tee, sse: false };
        let v = parse(&entry(b"{}", Some(&r)).encode(None));
        assert_eq!(v["responseBody"], "not json");
    }
}
