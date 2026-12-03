//! The world side of `openswarm.witness.v1`: one connection per request through
//! `openswarm_service_auth::connect_checked` to the registered Witness UID, the request written
//! only after the peer check, the reply read within [`crate::DEADLINE`]. Implements
//! `openswarm_world::access::WitnessInputLog` for the sequencer: the acknowledgment is returned
//! as received and `WitnessJournal` judges its `seq` and digest. Writes no file.
//!
//! # Composition
//!
//! `openswarm-witness` depends on `openswarm-world`; nothing in the world or guest crates imports
//! this one. C9 (the binary composition) constructs a [`WitnessClient`] and hands it in as
//! `Box<dyn WitnessInputLog>` for the journal seam and, for `begin`/`complete`/`event`/`seal`, as
//! `Box<dyn openswarm_world_guest::WitnessExchange>` to `GuestWorld::accept` (no adapter). The
//! dependency runs witness → world-guest only.

use std::{io, path::PathBuf, time::Duration};

use openswarm_proto::{canonical, Event, Input};
use openswarm_service_auth::{connect_checked, AuthError, ExpectedPeer};
use openswarm_world::access::{WitnessError as WorldWitnessError, WitnessInputLog};
use openswarm_world_guest::{self as guest, ExchangeError};
use serde_json::Value;
use tokio::{net::UnixStream, time::Instant};

use crate::{
    proto::{decode_reply, encode_request, read_frame, write_frame, Reply, Request},
    sha256_hex, Ack, EventAck, Sealed, Status, Verdict, WitnessError, DEADLINE,
};

/// How one call failed, before it is folded into the caller's error type.
#[derive(Debug)]
enum CallError {
    /// Could not connect, or the peer is not the Witness.
    Unavailable(io::Error),
    /// The reply did not arrive in time.
    Timeout,
    /// The Witness answered `refused`, or something else than the expected reply.
    Refused(String),
    /// A frame fault.
    Frame(String),
}

impl From<CallError> for WitnessError {
    fn from(e: CallError) -> Self {
        match e {
            CallError::Unavailable(source) => {
                WitnessError::Frame { why: format!("the Witness is unavailable: {source}") }
            }
            CallError::Timeout => {
                WitnessError::Frame { why: format!("no reply within {DEADLINE:?}") }
            }
            CallError::Refused(why) => WitnessError::Refused { verb: "witness", why },
            CallError::Frame(why) => WitnessError::Frame { why },
        }
    }
}

/// A failure of one exchange verb, kept typed until the caller's error type is chosen: the
/// inherent verbs answer [`WitnessError`], the guest exchange answers [`ExchangeError`] with
/// `Unavailable` and `Timeout` preserved.
#[derive(Debug)]
enum Fail {
    Call(CallError),
    Witness(WitnessError),
}

impl From<CallError> for Fail {
    fn from(e: CallError) -> Self {
        Fail::Call(e)
    }
}

impl From<WitnessError> for Fail {
    fn from(e: WitnessError) -> Self {
        Fail::Witness(e)
    }
}

impl From<Fail> for WitnessError {
    fn from(e: Fail) -> Self {
        match e {
            Fail::Call(c) => c.into(),
            Fail::Witness(w) => w,
        }
    }
}

impl Fail {
    /// The guest crate's error for a failure of `verb`. Never panics.
    fn exchange(self, verb: &'static str) -> ExchangeError {
        match self {
            Fail::Call(CallError::Unavailable(source)) => {
                ExchangeError::Unavailable { why: source.to_string() }
            }
            Fail::Call(CallError::Timeout) => ExchangeError::Timeout,
            Fail::Call(CallError::Refused(why)) => ExchangeError::Refused { verb, why },
            Fail::Call(CallError::Frame(why)) => ExchangeError::Frame { why },
            Fail::Witness(WitnessError::Refused { verb, why }) => {
                ExchangeError::Refused { verb, why }
            }
            Fail::Witness(WitnessError::Frame { why }) => ExchangeError::Frame { why },
            // a refused sequence, record, evidence, replay or peer check: the closest is a
            // refusal of this verb, its reason kept
            Fail::Witness(
                e @ (WitnessError::OutOfOrder { .. } |
                WitnessError::Storage(_) |
                WitnessError::Evidence { .. } |
                WitnessError::Replay(_) |
                WitnessError::Auth(_)),
            ) => ExchangeError::Refused { verb, why: e.to_string() },
        }
    }
}

/// A client of one Witness socket. Each request opens, authenticates and closes one connection.
pub struct WitnessClient {
    socket: PathBuf,
    witness: ExpectedPeer,
    runtime: tokio::runtime::Runtime,
    deadline: Duration,
}

impl std::fmt::Debug for WitnessClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WitnessClient")
            .field("socket", &self.socket)
            .field("witness", &self.witness)
            .finish()
    }
}

impl WitnessClient {
    /// To the Witness at `socket`, which must answer as `witness` (its registered UID). Owns a
    /// current-thread runtime for its connections, so it is callable from the sequencer's thread.
    pub fn new(socket: PathBuf, witness: ExpectedPeer) -> Result<Self, WitnessError> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| WitnessError::frame(format!("client runtime: {e}")))?;
        Ok(Self { socket, witness, runtime, deadline: DEADLINE })
    }

    /// A shorter deadline (tests).
    pub fn with_deadline(mut self, deadline: Duration) -> Self {
        self.deadline = deadline;
        self
    }

    fn exchange(&self, request: &Request) -> Result<Reply, CallError> {
        let body = encode_request(request).map_err(|e| CallError::Frame(e.to_string()))?;
        let bound = request.reply_bound();
        self.runtime.block_on(async {
            let deadline = Instant::now() + self.deadline;
            let mut stream: UnixStream = connect_checked(&self.socket, self.witness, deadline)
                .await
                .map_err(|e| match e {
                    AuthError::Connect { source } => CallError::Unavailable(source),
                    AuthError::DeadlineElapsed => CallError::Unavailable(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "connecting to the Witness timed out",
                    )),
                    other => CallError::Unavailable(io::Error::other(other.to_string())),
                })?;
            let late = |e: WitnessError| {
                if crate::proto::is_timeout(&e) {
                    CallError::Timeout
                } else {
                    CallError::Frame(e.to_string())
                }
            };
            write_frame(&mut stream, &body, deadline).await.map_err(late)?;
            let raw = read_frame(&mut stream, bound, deadline).await.map_err(late)?;
            decode_reply(&raw, bound).map_err(|e| CallError::Frame(e.to_string()))
        })
    }

    /// One request, one reply (`refused` is returned as a reply, not an error).
    pub fn call(&self, request: &Request) -> Result<Reply, WitnessError> {
        Ok(self.exchange(request)?)
    }

    fn expect<T>(
        reply: Reply,
        pick: impl FnOnce(Reply) -> Result<T, Reply>,
    ) -> Result<T, CallError> {
        match reply {
            Reply::Refused { why } => Err(CallError::Refused(why)),
            other => pick(other)
                .map_err(|r| CallError::Refused(format!("unexpected reply {:?}", kind(&r)))),
        }
    }

    /// `begin`: `request_sha256` is computed here over the canonical request and the ack must
    /// name the same call and digest.
    pub fn begin(
        &self,
        call: u64,
        seq: u64,
        op: &str,
        request: &Value,
    ) -> Result<String, WitnessError> {
        Ok(self.begin_typed(call, seq, op, request)?)
    }

    /// `complete`; the ack must repeat the call and both digests.
    pub fn complete(
        &self,
        call: u64,
        answer_sha256: &str,
        effects_sha256: &str,
        effects: u64,
    ) -> Result<(), WitnessError> {
        Ok(self.complete_typed(call, answer_sha256, effects_sha256, effects)?)
    }

    /// `event`; the ack must name `event.n` and the digest of canonical(event) + LF.
    pub fn event(&self, event: &Event) -> Result<EventAck, WitnessError> {
        Ok(self.event_typed(event)?)
    }

    /// `events`: consecutive events in as few requests as their bounds allow; the last ack (the
    /// last event's `n`, the digest over the lines of its request).
    pub fn events(&self, events: &[Event]) -> Result<EventAck, WitnessError> {
        Ok(self.events_typed(events)?)
    }

    /// `seal`.
    pub fn seal(&self, final_document: &Value, close_reason: &str) -> Result<Sealed, WitnessError> {
        Ok(self.seal_typed(final_document, close_reason)?)
    }

    /// `begin`: `request_sha256` is computed here over the canonical request and the ack must
    /// name the same call and digest.
    fn begin_typed(&self, call: u64, seq: u64, op: &str, request: &Value) -> Result<String, Fail> {
        let request_sha256 = sha256_hex(canonical(request).as_bytes());
        let reply = self.exchange(&Request::Begin {
            call,
            seq,
            op: op.to_string(),
            request_sha256: request_sha256.clone(),
            request: request.clone(),
        })?;
        let (c, d) = Self::expect(reply, |r| match r {
            Reply::BeginAck { call, request_sha256 } => Ok((call, request_sha256)),
            other => Err(other),
        })?;
        if c != call || d != request_sha256 {
            return Err(WitnessError::refused(
                "begin",
                "the acknowledgment names another call or digest",
            )
            .into());
        }
        Ok(d)
    }

    /// `complete`; the ack must repeat the call and both digests.
    fn complete_typed(
        &self,
        call: u64,
        answer_sha256: &str,
        effects_sha256: &str,
        effects: u64,
    ) -> Result<(), Fail> {
        let reply = self.exchange(&Request::Complete {
            call,
            answer_sha256: answer_sha256.to_string(),
            effects_sha256: effects_sha256.to_string(),
            effects,
        })?;
        let (c, a, e) = Self::expect(reply, |r| match r {
            Reply::CompleteAck { call, answer_sha256, effects_sha256 } => {
                Ok((call, answer_sha256, effects_sha256))
            }
            other => Err(other),
        })?;
        if c != call || a != answer_sha256 || e != effects_sha256 {
            return Err(WitnessError::refused(
                "complete",
                "the acknowledgment names another call or digest",
            )
            .into());
        }
        Ok(())
    }

    /// `event`; the ack must name `event.n` and the digest of canonical(event) + LF.
    fn event_typed(&self, event: &Event) -> Result<EventAck, Fail> {
        let value = serde_json::to_value(event)
            .map_err(|e| WitnessError::frame(format!("encode event: {e}")))?;
        let mut line = canonical(&value).into_bytes();
        line.push(b'\n');
        let expected = crate::sha256_prefixed(&line);
        let reply = self.exchange(&Request::Event { n: event.n, seq: event.seq, event: value })?;
        let ack = Self::expect(reply, |r| match r {
            Reply::EventAck(ack) => Ok(ack),
            other => Err(other),
        })?;
        if ack.n != event.n || ack.event_sha256 != expected {
            return Err(WitnessError::refused(
                "event",
                "the acknowledgment names another event or digest",
            )
            .into());
        }
        Ok(ack)
    }

    /// `events`, packed into requests of at most `MAX_EVENTS` events and one record frame of
    /// lines; each ack must name its request's last `n` and the digest of exactly its lines.
    fn events_typed(&self, events: &[Event]) -> Result<EventAck, Fail> {
        let mut last = None;
        let mut i = 0;
        while i < events.len() {
            let (mut values, mut lines, mut bytes) = (Vec::new(), Vec::new(), 0);
            while let Some(event) = events.get(i) &&
                values.len() < crate::proto::MAX_EVENTS
            {
                let value = serde_json::to_value(event)
                    .map_err(|e| WitnessError::frame(format!("encode event: {e}")))?;
                let mut line = canonical(&value).into_bytes();
                line.push(b'\n');
                if !values.is_empty() && bytes + line.len() > crate::proto::RECORD_FRAME {
                    break;
                }
                bytes += line.len();
                values.push(value);
                lines.push(line);
                i += 1;
            }
            let n = events[i - 1].n;
            let expected = crate::sha256_prefixed(&lines.concat());
            let reply = self.exchange(&Request::Events { events: values })?;
            let ack = Self::expect(reply, |r| match r {
                Reply::EventsAck(ack) => Ok(ack),
                other => Err(other),
            })?;
            if ack.n != n || ack.event_sha256 != expected {
                return Err(WitnessError::refused(
                    "events",
                    "the acknowledgment names another event or digest",
                )
                .into());
            }
            last = Some(ack);
        }
        last.ok_or_else(|| WitnessError::refused("events", "no events").into())
    }

    /// `seal`.
    fn seal_typed(&self, final_document: &Value, close_reason: &str) -> Result<Sealed, Fail> {
        let reply = self.exchange(&Request::Seal {
            final_document: final_document.clone(),
            close_reason: close_reason.to_string(),
        })?;
        Ok(Self::expect(reply, |r| match r {
            Reply::Sealed(s) => Ok(s),
            other => Err(other),
        })?)
    }

    /// `status` (coordinator).
    pub fn status(&self) -> Result<Status, WitnessError> {
        let reply = self.exchange(&Request::Status {})?;
        Ok(Self::expect(reply, |r| match r {
            Reply::Status(s) => Ok(s),
            other => Err(other),
        })?)
    }

    /// `verdict` (coordinator): `Ok(None)` while pending; a refusal is the error.
    pub fn verdict(&self) -> Result<Option<Verdict>, WitnessError> {
        let reply = self.exchange(&Request::Verdict {})?;
        Ok(Self::expect(reply, |r| match r {
            Reply::Verdict(v) => Ok(Some(*v)),
            Reply::Pending { .. } => Ok(None),
            other => Err(other),
        })?)
    }
}

fn kind(r: &Reply) -> &'static str {
    match r {
        Reply::InputAck { .. } => "input_ack",
        Reply::BeginAck { .. } => "begin_ack",
        Reply::CompleteAck { .. } => "complete_ack",
        Reply::EventAck(_) => "event_ack",
        Reply::EventsAck(_) => "events_ack",
        Reply::BarrierAck { .. } => "barrier_ack",
        Reply::Sealed(_) => "sealed",
        Reply::Status(_) => "status",
        Reply::Verdict(_) => "verdict",
        Reply::Pending { .. } => "pending",
        Reply::Head(_) => "head",
        Reply::Page { .. } => "page",
        Reply::Refused { .. } => "refused",
    }
}

impl WitnessInputLog for WitnessClient {
    /// `input`: the acknowledgment is returned exactly as received (`WitnessJournal` checks its
    /// `seq` and digest). Failures map to C10's variants: no connection or a foreign peer is
    /// `Unavailable`, a late reply `Timeout`, a refusal or malformed reply `Storage`.
    fn append_acknowledged(&mut self, input: &Input) -> Result<Ack, WorldWitnessError> {
        let value = serde_json::to_value(input)
            .map_err(|e| WorldWitnessError::Storage { reason: format!("encode input: {e}") })?;
        let epoch_ms = None;
        let reply = self
            .exchange(&Request::Input { seq: input.seq, input: value, epoch_ms })
            .map_err(|e| match e {
                CallError::Unavailable(source) => WorldWitnessError::Unavailable { source },
                CallError::Timeout => WorldWitnessError::Timeout { deadline: self.deadline },
                CallError::Refused(reason) | CallError::Frame(reason) => {
                    WorldWitnessError::Storage { reason }
                }
            })?;
        match reply {
            Reply::InputAck { seq, digest } => Ok(Ack { seq, digest }),
            Reply::Refused { why } => Err(WorldWitnessError::Storage { reason: why }),
            other => Err(WorldWitnessError::Storage {
                reason: format!("unexpected reply {}", kind(&other)),
            }),
        }
    }
}

/// The guest world's exchange (`GuestWorld::accept` takes it as a trait object): each verb is the
/// inherent one, its failure mapped onto [`ExchangeError`] and its acknowledgment copied field by
/// field into the guest crate's struct.
impl guest::WitnessExchange for WitnessClient {
    fn begin(
        &mut self,
        call: u64,
        seq: u64,
        op: &str,
        request: &Value,
    ) -> Result<String, ExchangeError> {
        self.begin_typed(call, seq, op, request).map_err(|e| e.exchange("begin"))
    }

    fn complete(
        &mut self,
        call: u64,
        answer_sha256: &str,
        effects_sha256: &str,
        effects: u64,
    ) -> Result<(), ExchangeError> {
        self.complete_typed(call, answer_sha256, effects_sha256, effects)
            .map_err(|e| e.exchange("complete"))
    }

    fn event(&mut self, event: &Event) -> Result<guest::EventAck, ExchangeError> {
        let EventAck { n, event_sha256 } =
            self.event_typed(event).map_err(|e| e.exchange("event"))?;
        Ok(guest::EventAck { n, event_sha256 })
    }

    fn events(&mut self, events: &[Event]) -> Result<guest::EventAck, ExchangeError> {
        let EventAck { n, event_sha256 } =
            self.events_typed(events).map_err(|e| e.exchange("events"))?;
        Ok(guest::EventAck { n, event_sha256 })
    }

    fn seal(
        &mut self,
        final_document: &Value,
        close_reason: &str,
    ) -> Result<guest::Sealed, ExchangeError> {
        let Sealed { inputs, events, calls, inputs_sha256, events_sha256, final_sha256 } =
            self.seal_typed(final_document, close_reason).map_err(|e| e.exchange("seal"))?;
        Ok(guest::Sealed { inputs, events, calls, inputs_sha256, events_sha256, final_sha256 })
    }
}
