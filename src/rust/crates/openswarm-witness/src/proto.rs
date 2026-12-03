//! `openswarm.witness.v1` on the wire: a four-byte big-endian length prefix and one strict JSON
//! object ([`openswarm_json::object`]: no duplicate or unknown fields, no trailing data, nesting
//! and value count bounded), one request per connection, every frame within its verb's bound
//! ([`Request::bound`]) and every reply canonical JSON within [`Reply::bound`]. The peer's kernel
//! UID is checked by the listener before [`read_frame`] reads the first prefix byte.
//!
//! Bounds (full frame = body bytes after the prefix): `input`, `event`, `begin` and `seal` carry
//! one record frame (`openswarm_record::MAX_LINE`, 1 MiB) plus a 4 KiB envelope; `events` carries
//! at most [`MAX_EVENTS`] events whose lines total at most one record frame, plus the envelope;
//! `checkpoint_complete` carries C13's `FrozenHead` (1 MiB + 64 KiB); `complete`, `status`,
//! `verdict`, `head` and `page` requests are 4 KiB. Replies are 16 KiB except `head` (1 MiB + 64
//! KiB: a closed projection carries `final.json`) and `page` (C13's 192 KiB page plus a 4 KiB
//! envelope).

use std::time::Duration;

use openswarm_proto::{canonical, Event, Input};
use openswarm_record::format::RecordFormat;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::{
    io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _},
    time::Instant,
};

use crate::{EventAck, Sealed, Status, Verdict, WitnessError, PROTOCOL};

/// One record frame: `openswarm_record::MAX_LINE`.
pub const RECORD_FRAME: usize = openswarm_record::MAX_LINE;
/// The envelope allowance around one record frame.
pub const ENVELOPE: usize = 4 << 10;
/// Small requests (`complete`, `status`, `verdict`, `head`, `page`).
pub const SMALL_REQUEST: usize = 4 << 10;
/// `input` request bound.
pub const INPUT_REQUEST: usize = RECORD_FRAME + ENVELOPE;
/// `begin` request bound (`request` ≤ 1 MiB, the guest world request limit).
pub const BEGIN_REQUEST: usize = RECORD_FRAME + ENVELOPE;
/// `complete` request bound.
pub const COMPLETE_REQUEST: usize = SMALL_REQUEST;
/// `event` request bound: one record frame plus the envelope; no per-input event count.
pub const EVENT_REQUEST: usize = RECORD_FRAME + ENVELOPE;
/// `events` request bound: the client packs at most one record frame of event lines into it.
pub const EVENTS_REQUEST: usize = RECORD_FRAME + ENVELOPE;
/// Most events in one `events` request.
pub const MAX_EVENTS: usize = 1024;
/// `checkpoint_complete` request bound (C13's closed projection carries `final.json`).
pub const CHECKPOINT_REQUEST: usize = RECORD_FRAME + (64 << 10);
/// `seal` request bound (`final` ≤ 1 MiB, `openswarm_record::replay::MAX_FINAL`).
pub const SEAL_REQUEST: usize = RECORD_FRAME + ENVELOPE;
/// The largest request any world-socket verb may send (what the listener reads up to).
pub const MAX_WORLD_REQUEST: usize = CHECKPOINT_REQUEST;
/// The largest request on the coordinator and observer sockets.
pub const MAX_READ_REQUEST: usize = SMALL_REQUEST;
/// Ordinary replies (acks, `sealed`, `status`, `verdict`, `refused`).
pub const REPLY: usize = 16 << 10;
/// `head` reply bound.
pub const HEAD_REPLY: usize = RECORD_FRAME + (64 << 10);
/// C13's page cap (`openswarm-recovery` `Limits::page_bytes`).
pub const PAGE_BYTES: usize = 192 << 10;
/// `page` reply bound.
pub const PAGE_REPLY: usize = PAGE_BYTES + ENVELOPE;
/// The largest reply of any verb.
pub const MAX_REPLY: usize = HEAD_REPLY;
/// The deadline of one read, write or initial wait.
pub const DEADLINE: Duration = crate::DEADLINE;

/// C13's exact committed stream extent (`openswarm-recovery` `Extent`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Extent {
    /// Byte length including LF terminators.
    pub bytes: u64,
    /// Frame count.
    pub count: u64,
    /// Lowercase hex SHA-256 over the exact prefix bytes.
    pub sha256: String,
}

/// C13's `Head` (`openswarm.replica-head.v1`), field for field.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Head {
    /// `openswarm.replica-head.v1`.
    pub schema: String,
    /// `openswarm-run/1`.
    pub record_format: RecordFormat,
    /// The registered source.
    pub source_id: String,
    /// The pinned spec digest.
    pub spec_sha256: String,
    /// The pinned config digest.
    pub config_sha256: String,
    /// The pinned world digest.
    pub world_sha256: String,
    /// Last completed transition time on the input axis.
    pub through_t: i64,
    /// The committed inputs.
    pub inputs: Extent,
    /// The committed events.
    pub events: Extent,
    /// Canonical projection digest.
    pub materialized_sha256: String,
}

/// C13's `Projection`: pure engine scalars plus the sealed final document once closed.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Projection {
    /// `waiting`, `open` or `closed`.
    pub state: String,
    /// Accepted inputs.
    pub seq: u64,
    /// Event cursor.
    pub cursor: u64,
    /// Engine-relative time.
    pub now: i64,
    /// Opening time.
    pub opened: Option<i64>,
    /// Next timer.
    pub next_timer: Option<i64>,
    /// The sealed final document, null before closure.
    #[serde(rename = "final")]
    pub final_document: Option<Value>,
}

impl std::fmt::Debug for Projection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Projection")
            .field("seq", &self.seq)
            .field("cursor", &self.cursor)
            .finish_non_exhaustive()
    }
}

/// C13's `FrozenHead`: what `checkpoint_complete` submits and `head` answers.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FrozenHead {
    /// The head.
    pub head: Head,
    /// The producer's projection.
    pub materialized: Projection,
}

/// Which committed stream a `page` reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stream {
    /// `inputs.jsonl`.
    Inputs,
    /// `events.jsonl`.
    Events,
}

/// A request, by verb. Record payloads (`input`, `event`, `request`, `final`) arrive as strict JSON
/// values and are typed by [`typed_input`] / [`typed_event`], which refuse any field the record
/// type would silently drop.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "verb", rename_all = "snake_case", deny_unknown_fields)]
pub enum Request {
    /// One input, before the world server applies it.
    Input {
        /// Previous + 1.
        seq: u64,
        /// The input (`openswarm_proto::Input`).
        input: Value,
        /// Diagnostic only, on the first input only; outside every digest.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        epoch_ms: Option<i64>,
    },
    /// A world call is about to be sent to the guest.
    Begin {
        /// Previous + 1.
        call: u64,
        /// The input the call belongs to.
        seq: u64,
        /// The world operation.
        op: String,
        /// Lowercase hex SHA-256 of the canonical request.
        request_sha256: String,
        /// The request line's document.
        request: Value,
    },
    /// The guest answered the pending call and the answer passed validation.
    Complete {
        /// The pending call.
        call: u64,
        /// Lowercase hex SHA-256 of the canonical answer.
        answer_sha256: String,
        /// Lowercase hex SHA-256 of the canonical validated effects.
        effects_sha256: String,
        /// How many effects.
        effects: u64,
    },
    /// One event, before the reply that carries it leaves.
    Event {
        /// Previous + 1.
        n: u64,
        /// The input it belongs to.
        seq: u64,
        /// The event (`openswarm_proto::Event`).
        event: Value,
    },
    /// Several events, in order, before the reply that carries any of them leaves: one write and
    /// one fsync for all of them (a score pass emits one event per agent).
    Events {
        /// The events (`openswarm_proto::Event`), consecutive `n`.
        events: Vec<Value>,
    },
    /// C13's barrier: every call and event of a transition is acknowledged.
    CheckpointComplete {
        /// The frozen head and projection.
        #[serde(flatten)]
        frozen: Box<FrozenHead>,
    },
    /// The game closed; publish `final.json`.
    Seal {
        /// The final state.
        #[serde(rename = "final")]
        final_document: Value,
        /// The close reason.
        close_reason: String,
    },
    /// The coordinator asks where the Witness is.
    Status {},
    /// The coordinator asks for the verdict.
    Verdict {},
    /// The observer asks for the last completed barrier.
    Head {},
    /// The observer asks for committed bytes.
    Page {
        /// Which stream.
        stream: Stream,
        /// Byte offset.
        offset: u64,
        /// At most this many bytes.
        max_bytes: u64,
    },
}

impl Request {
    /// The verb's name.
    pub fn verb(&self) -> &'static str {
        match self {
            Request::Input { .. } => "input",
            Request::Begin { .. } => "begin",
            Request::Complete { .. } => "complete",
            Request::Event { .. } => "event",
            Request::Events { .. } => "events",
            Request::CheckpointComplete { .. } => "checkpoint_complete",
            Request::Seal { .. } => "seal",
            Request::Status {} => "status",
            Request::Verdict {} => "verdict",
            Request::Head {} => "head",
            Request::Page { .. } => "page",
        }
    }

    /// The full-frame bound of this verb's request.
    pub fn bound(&self) -> usize {
        match self {
            Request::Input { .. } => INPUT_REQUEST,
            Request::Begin { .. } => BEGIN_REQUEST,
            Request::Complete { .. } => COMPLETE_REQUEST,
            Request::Event { .. } => EVENT_REQUEST,
            Request::Events { .. } => EVENTS_REQUEST,
            Request::CheckpointComplete { .. } => CHECKPOINT_REQUEST,
            Request::Seal { .. } => SEAL_REQUEST,
            Request::Status {} | Request::Verdict {} | Request::Head {} | Request::Page { .. } => {
                SMALL_REQUEST
            }
        }
    }

    /// The bound of this verb's reply.
    pub fn reply_bound(&self) -> usize {
        match self {
            Request::Head {} => HEAD_REPLY,
            Request::Page { .. } => PAGE_REPLY,
            _ => REPLY,
        }
    }

    /// Whether `caller` may send this verb (the route ACL).
    pub fn allowed(&self, caller: crate::Caller) -> bool {
        use crate::Caller::*;
        matches!(
            (caller, self),
            (
                World,
                Request::Input { .. } |
                    Request::Begin { .. } |
                    Request::Complete { .. } |
                    Request::Event { .. } |
                    Request::Events { .. } |
                    Request::CheckpointComplete { .. } |
                    Request::Seal { .. }
            ) | (Coordinator, Request::Status {} | Request::Verdict {}) |
                (Observer, Request::Head {} | Request::Page { .. })
        )
    }
}

/// A reply. `refused` is the only reply a poisoned Witness gives a mutating verb.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "reply", rename_all = "snake_case", deny_unknown_fields)]
pub enum Reply {
    /// `input` acknowledged.
    InputAck {
        /// The input's `seq`.
        seq: u64,
        /// `sha256:<hex>` of the fsynced line.
        digest: String,
    },
    /// `begin` acknowledged.
    BeginAck {
        /// The call.
        call: u64,
        /// As sent.
        request_sha256: String,
    },
    /// `complete` acknowledged.
    CompleteAck {
        /// The call.
        call: u64,
        /// As sent.
        answer_sha256: String,
        /// As sent.
        effects_sha256: String,
    },
    /// `event` acknowledged.
    EventAck(EventAck),
    /// `events` acknowledged: `n` is the last event's, the digest is over all their lines.
    EventsAck(EventAck),
    /// `checkpoint_complete` acknowledged: the barrier is durable.
    BarrierAck {
        /// The head's `through_t`.
        through_t: i64,
        /// Committed inputs.
        inputs: u64,
        /// Committed events.
        events: u64,
        /// The head's canonical digest.
        head_sha256: String,
    },
    /// `seal` acknowledged.
    Sealed(Sealed),
    /// `status`.
    Status(Status),
    /// `verdict`: published.
    Verdict(Box<Verdict>),
    /// `verdict`: not yet.
    Pending {
        /// The state's name.
        state: String,
    },
    /// `head`: the last completed barrier.
    Head(Box<FrozenHead>),
    /// `page`.
    Page {
        /// Which stream.
        stream: Stream,
        /// The last completed barrier's digest.
        head_sha256: String,
        /// Start offset.
        offset: u64,
        /// Start plus data length.
        next: u64,
        /// Complete LF-terminated frames (UTF-8 text).
        data: String,
    },
    /// Refused.
    Refused {
        /// Why.
        why: String,
    },
}

impl Reply {
    /// The bound a reply of this kind must fit.
    pub fn bound(&self) -> usize {
        match self {
            Reply::Head(_) => HEAD_REPLY,
            Reply::Page { .. } => PAGE_REPLY,
            _ => REPLY,
        }
    }

    /// A refusal.
    pub fn refused(why: impl Into<String>) -> Self {
        Reply::Refused { why: why.into() }
    }
}

/// The envelope key every frame carries beside its verb or reply.
const PROTOCOL_KEY: &str = "protocol";

/// Take `protocol` out of a strict object and check it, leaving the tagged body.
fn strip_protocol(
    mut doc: serde_json::Map<String, Value>,
    what: &str,
) -> Result<Value, WitnessError> {
    match doc.remove(PROTOCOL_KEY) {
        Some(Value::String(p)) if p == PROTOCOL => Ok(Value::Object(doc)),
        Some(Value::String(p)) => {
            Err(WitnessError::frame(format!("protocol {:?} is not {PROTOCOL}", cut(&p, 40))))
        }
        _ => Err(WitnessError::frame(format!("a {what} names its protocol"))),
    }
}

/// Put `protocol` into an encoded body.
fn with_protocol(v: Value) -> Result<Vec<u8>, WitnessError> {
    let Value::Object(mut m) = v else {
        return Err(WitnessError::frame("a frame body is an object"));
    };
    m.insert(PROTOCOL_KEY.into(), Value::String(PROTOCOL.into()));
    Ok(canonical(&Value::Object(m)).into_bytes())
}

/// The prefix of every deadline fault, so callers can tell a late peer from a malformed one.
pub const TIMED_OUT: &str = "deadline elapsed: ";

fn timed_out(what: &'static str) -> WitnessError {
    WitnessError::frame(format!("{TIMED_OUT}{what} did not complete within {DEADLINE:?}"))
}

/// Whether `e` is a frame deadline fault from [`read_frame`] or [`write_frame`].
pub fn is_timeout(e: &WitnessError) -> bool {
    matches!(e, WitnessError::Frame { why } if why.starts_with(TIMED_OUT))
}

/// The decoded value must re-encode to the body it came from: serde would otherwise accept a
/// field a flattened or defaulted shape drops (a junk key beside a unit state, say).
fn exact<T: serde::Serialize>(decoded: &T, body: &Value, what: &str) -> Result<(), WitnessError> {
    let back = serde_json::to_value(decoded)
        .map_err(|e| WitnessError::frame(format!("encode {what}: {e}")))?;
    if canonical(&back) != canonical(body) {
        return Err(WitnessError::frame(format!("a {what} carries fields its verb does not")));
    }
    Ok(())
}

/// Read one frame body of at most `max` bytes before `deadline`: the prefix, then exactly that
/// many bytes. A prefix over `max`, EOF, an I/O error or the deadline is a [`WitnessError::Frame`].
pub async fn read_frame<R: AsyncRead + Unpin>(
    r: &mut R,
    max: usize,
    deadline: Instant,
) -> Result<Vec<u8>, WitnessError> {
    let mut prefix = [0u8; 4];
    tokio::time::timeout_at(deadline, r.read_exact(&mut prefix))
        .await
        .map_err(|_| timed_out("the request"))?
        .map_err(|e| WitnessError::frame(format!("reading the length prefix: {e}")))?;
    let len = u32::from_be_bytes(prefix) as usize;
    if len > max {
        return Err(WitnessError::frame(format!("a {len} byte frame is over the {max} byte bound")));
    }
    let mut body = vec![0u8; len];
    tokio::time::timeout_at(deadline, r.read_exact(&mut body))
        .await
        .map_err(|_| timed_out("the request"))?
        .map_err(|e| WitnessError::frame(format!("reading the frame: {e}")))?;
    Ok(body)
}

/// Write one frame (prefix and body) before `deadline` and flush.
pub async fn write_frame<W: AsyncWrite + Unpin>(
    w: &mut W,
    body: &[u8],
    deadline: Instant,
) -> Result<(), WitnessError> {
    let len = u32::try_from(body.len()).map_err(|_| WitnessError::frame("a frame over 4 GiB"))?;
    let mut out = Vec::with_capacity(body.len() + 4);
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(body);
    tokio::time::timeout_at(deadline, async {
        w.write_all(&out).await?;
        w.flush().await
    })
    .await
    .map_err(|_| timed_out("the reply"))?
    .map_err(|e| WitnessError::frame(format!("writing the frame: {e}")))
}

/// Decode one request body: strict JSON, the protocol name, the verb's own full-frame bound.
pub fn decode_request(raw: &[u8]) -> Result<Request, WitnessError> {
    let doc = openswarm_json::object(raw).map_err(|e| WitnessError::frame(e.to_string()))?;
    let body = strip_protocol(doc, "request")?;
    let request: Request = serde_json::from_value(body.clone())
        .map_err(|e| WitnessError::frame(format!("not a witness request: {e}")))?;
    exact(&request, &body, "request")?;
    if raw.len() > request.bound() {
        return Err(WitnessError::frame(format!(
            "a {} byte {} frame is over its {} byte bound",
            raw.len(),
            request.verb(),
            request.bound()
        )));
    }
    Ok(request)
}

/// Encode one request (the client side), canonical JSON.
pub fn encode_request(request: &Request) -> Result<Vec<u8>, WitnessError> {
    let v = serde_json::to_value(request)
        .map_err(|e| WitnessError::frame(format!("encode request: {e}")))?;
    let bytes = with_protocol(v)?;
    if bytes.len() > request.bound() {
        return Err(WitnessError::frame(format!(
            "a {} byte {} request is over its {} byte bound",
            bytes.len(),
            request.verb(),
            request.bound()
        )));
    }
    Ok(bytes)
}

/// Encode one reply, canonical JSON, within its bound (an oversize reply becomes `refused`).
pub fn encode_reply(reply: &Reply) -> Vec<u8> {
    let encode = |r: &Reply| {
        serde_json::to_value(r)
            .map_err(|e| WitnessError::frame(format!("encode reply: {e}")))
            .and_then(with_protocol)
    };
    match encode(reply) {
        Ok(b) if b.len() <= reply.bound() => b,
        Ok(b) => encode(&Reply::refused(format!(
            "a {} byte reply is over its {} byte bound",
            b.len(),
            reply.bound()
        )))
        .unwrap_or_default(),
        Err(e) => encode(&Reply::refused(format!("encode reply: {e}"))).unwrap_or_default(),
    }
}

/// Decode one reply body (the client side): strict JSON, the protocol name, the bound.
pub fn decode_reply(raw: &[u8], bound: usize) -> Result<Reply, WitnessError> {
    if raw.len() > bound {
        return Err(WitnessError::frame(format!(
            "a {} byte reply is over the {bound} byte bound",
            raw.len()
        )));
    }
    let doc = openswarm_json::object(raw).map_err(|e| WitnessError::frame(e.to_string()))?;
    let body = strip_protocol(doc, "reply")?;
    let reply: Reply = serde_json::from_value(body.clone())
        .map_err(|e| WitnessError::frame(format!("not a witness reply: {e}")))?;
    exact(&reply, &body, "reply")?;
    Ok(reply)
}

/// The record `Input` of a strict value: typed, and refused if the record type would drop or
/// reshape any field (the canonical forms must agree).
pub fn typed_input(v: &Value) -> Result<Input, WitnessError> {
    let input: Input = serde_json::from_value(v.clone())
        .map_err(|e| WitnessError::refused("input", format!("not an input: {e}")))?;
    let back =
        serde_json::to_value(&input).map_err(|e| WitnessError::refused("input", e.to_string()))?;
    if canonical(&back) != canonical(v) {
        return Err(WitnessError::refused("input", "the input carries fields the record does not"));
    }
    Ok(input)
}

/// The record `Event` of a strict value, as [`typed_input`].
pub fn typed_event(v: &Value) -> Result<Event, WitnessError> {
    let event: Event = serde_json::from_value(v.clone())
        .map_err(|e| WitnessError::refused("event", format!("not an event: {e}")))?;
    let back =
        serde_json::to_value(&event).map_err(|e| WitnessError::refused("event", e.to_string()))?;
    if canonical(&back) != canonical(v) {
        return Err(WitnessError::refused("event", "the event carries fields the record does not"));
    }
    Ok(event)
}

pub(crate) fn cut(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(json: &str) -> Vec<u8> {
        json.as_bytes().to_vec()
    }

    #[test]
    fn requests_decode_within_their_bounds_and_refuse_the_rest() {
        let r = decode_request(&frame(r#"{"protocol":"openswarm.witness.v1","verb":"status"}"#))
            .unwrap();
        assert_eq!(r, Request::Status {});
        assert!(r.allowed(crate::Caller::Coordinator) && !r.allowed(crate::Caller::World));
        let e = decode_request(&frame(r#"{"protocol":"openswarm.witness.v2","verb":"status"}"#))
            .unwrap_err();
        assert!(matches!(e, WitnessError::Frame { .. }), "{e}");
        assert!(decode_request(&frame(
            r#"{"protocol":"openswarm.witness.v1","verb":"status","x":1}"#
        ))
        .is_err());
        assert!(decode_request(&frame(
            r#"{"protocol":"openswarm.witness.v1","verb":"status","verb":"seal"}"#
        ))
        .is_err());
        assert!(decode_request(&frame(r#"{"protocol":"openswarm.witness.v1","verb":"status"} x"#))
            .is_err());
        assert!(decode_request(&frame(r#"[1]"#)).is_err());
        let big = format!(
            r#"{{"protocol":"openswarm.witness.v1","verb":"complete","call":1,"answer_sha256":"{}","effects_sha256":"a","effects":0}}"#,
            "a".repeat(SMALL_REQUEST)
        );
        assert!(decode_request(big.as_bytes()).unwrap_err().to_string().contains("over its"));
    }

    #[test]
    fn replies_round_trip_canonically() {
        let r = Reply::InputAck { seq: 1, digest: "sha256:00".into() };
        let bytes = encode_reply(&r);
        assert_eq!(
            std::str::from_utf8(&bytes).unwrap(),
            r#"{"digest":"sha256:00","protocol":"openswarm.witness.v1","reply":"input_ack","seq":1}"#
        );
        assert_eq!(decode_reply(&bytes, REPLY).unwrap(), r);
        let huge = Reply::Refused { why: "x".repeat(REPLY) };
        let d = decode_reply(&encode_reply(&huge), REPLY).unwrap();
        assert!(matches!(d, Reply::Refused { why } if why.contains("over its")));
    }

    #[tokio::test]
    async fn frames_are_length_prefixed_and_bounded() {
        let (mut a, mut b) = tokio::io::duplex(1 << 16);
        let deadline = Instant::now() + Duration::from_secs(1);
        write_frame(&mut a, b"{}", deadline).await.unwrap();
        assert_eq!(read_frame(&mut b, 16, deadline).await.unwrap(), b"{}");
        a.write_all(&[0, 0x10, 0, 0]).await.unwrap();
        let e = read_frame(&mut b, 16, deadline).await.unwrap_err();
        assert!(e.to_string().contains("over the 16 byte bound"), "{e}");
        let (_c, mut d) = tokio::io::duplex(16);
        let e =
            read_frame(&mut d, 16, Instant::now() + Duration::from_millis(20)).await.unwrap_err();
        assert!(e.to_string().contains("did not complete"), "{e}");
    }

    #[test]
    fn status_states_round_trip_and_junk_keys_are_refused() {
        use crate::{State, Status};
        for state in [
            State::Recording,
            State::Replayed { matched: true },
            State::Failed { why: "x".into() },
            State::Poisoned { why: "y".into() },
        ] {
            let r = Reply::Status(Status { state, inputs: 1, events: 2, calls: 3 });
            assert_eq!(decode_reply(&encode_reply(&r), REPLY).unwrap(), r);
        }
        let junk = br#"{"protocol":"openswarm.witness.v1","reply":"status","state":"recording","inputs":1,"events":2,"calls":3,"junk":1}"#;
        let e = decode_reply(junk, REPLY).unwrap_err();
        assert!(e.to_string().contains("fields its verb does not"), "{e}");
        assert!(decode_request(br#"{"protocol":"openswarm.witness.v1","verb":"status","junk":1}"#)
            .is_err());
        // a frame exactly at its bound is accepted
        let bare = r#"{"protocol":"openswarm.witness.v1","verb":"complete","call":1,"answer_sha256":"","effects_sha256":"","effects":0}"#;
        let pad = "a".repeat(SMALL_REQUEST - bare.len());
        let exact = format!(
            r#"{{"protocol":"openswarm.witness.v1","verb":"complete","call":1,"answer_sha256":"{pad}","effects_sha256":"","effects":0}}"#
        );
        assert_eq!(exact.len(), SMALL_REQUEST);
        assert!(decode_request(exact.as_bytes()).is_ok());
    }

    #[test]
    fn typed_record_values_refuse_extra_fields() {
        let v: Value = serde_json::from_str(r#"{"seq":1,"t":0,"k":"open"}"#).unwrap();
        assert_eq!(typed_input(&v).unwrap().k, "open");
        let v: Value = serde_json::from_str(r#"{"seq":1,"t":0,"k":"open","argv":["sh"]}"#).unwrap();
        assert!(typed_input(&v).is_err());
        let v: Value = serde_json::from_str(
            r#"{"n":1,"seq":1,"t":0,"actor":"arena","kind":"open","data":{},"x":1}"#,
        )
        .unwrap();
        assert!(typed_event(&v).is_err());
    }
}
