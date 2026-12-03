//! openswarm-world-guest: a world whose code runs in a guest microVM (RUST_WORLD_GUESTS.md §3c,
//! §3d, §3e(iii)), as the world server sees it.
//!
//! The world server (`openswarm-world`) owns a [`GuestSlot`] on the native profile; the root
//! lifecycle helper relays the guest's one connection into it; and [`GuestWorld`] turns that stream
//! into an [`openswarm_engine::World`] with the Witness round-trip around every call. This crate
//! builds on [`openswarm_world_transport::LineWorld`] over an
//! [`openswarm_world_transport::StreamCarrier`] and on [`openswarm_service_auth::authorize`]; the
//! Witness client (`openswarm-witness`) implements [`WitnessExchange`] and imports this crate,
//! never the reverse.
//!
//! ```text
//!   bind the slot ──► GuestSlot::accept: peer UID is the root helper? else close unread ──► stream
//!   engine call ──► begin (request sha256; the ack must match or nothing is sent) ──► send
//!     ──► receive, validate (the transport's checks) ──► complete (answer and effects digests)
//!     ──► (result, effects) to the engine         any refusal or mismatch ──► GuestFault
//! ```
//!
//! [`GuestSlot::accept`] takes the one relayed connection: kernel peer credentials are checked
//! against the expected root helper before any byte, a connection from any other peer is closed
//! unread and does not poison the slot, and the accept goes on until its deadline
//! ([`GuestDeadlines`]). The listener stays with a [`SlotWatch`]: a later authenticated connection
//! is closed unread and poisons the world ([`GuestFault::Second`]); later unauthenticated ones
//! change nothing. `accept` is `async` and cancellable: the world server binds the slot and world
//! control first, signals readiness, the coordinator starts the VM and waits for its `Ready` fact,
//! and only then does `accept` yield the stream. Nothing here ever connects to the slot to probe
//! it.
//!
//! [`GuestWorld`] wraps every call in `begin → send → receive → complete` through a
//! [`SharedExchange`]; `hello` is call 1 and carries the pinned engine config byte for byte, with
//! no epoch inserted. Any refused, late or mismatching acknowledgment is a typed [`GuestFault`]:
//! the carrier is closed, the world is stopped ([`ShutdownHandle`], [`Poisoner`]) and nothing
//! partial reaches the engine. An [`ExchangeError`] is the Witness side's failure as this crate
//! sees it.
//!
//! Trust. The guest is untrusted code and its lines are validated exactly as a world program's
//! are; the relay is trusted only by its kernel UID; and the Witness's acknowledgment, not this
//! process's memory, decides whether a call happened.
//!
//! [`GuestWorld::with_rpc_observer`] optionally attaches a bounded diagnostic queue to the live
//! stream RPC. It does not replace the authoritative Witness hook. Its process-local timings
//! cover neither slot acceptance nor replay and cannot authorize a world result or run verdict.
#![warn(missing_docs)]

use std::{
    collections::BTreeMap,
    os::unix::net::UnixStream,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

use openswarm_engine::{
    ActOutcome, Effect, StateAnswer, World, WorldError, WorldInfo, WorldResult,
};
use openswarm_proto::{canonical, world_limits as lim, Event};
use openswarm_service_auth::{authorize, AuthError, ExpectedPeer};
use openswarm_world_transport::{observe::RpcObserver, CallHook, LineWorld, StreamCarrier};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use thiserror::Error;

/// Why an exchange with the Witness failed. The Witness client maps its own error onto this.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ExchangeError {
    /// Could not reach the Witness, or the peer is not the Witness.
    #[error("the Witness is unavailable: {why}")]
    Unavailable {
        /// What failed.
        why: String,
    },
    /// No reply within the frame deadline.
    #[error("no Witness reply in time")]
    Timeout,
    /// The Witness refused the request.
    #[error("the Witness refused {verb}: {why}")]
    Refused {
        /// The verb refused.
        verb: &'static str,
        /// Its reason.
        why: String,
    },
    /// A reply that does not match what was sent, or a frame fault.
    #[error("Witness frame: {why}")]
    Frame {
        /// What is wrong.
        why: String,
    },
}

/// The `event` acknowledgment (mirrors `openswarm_witness::EventAck`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventAck {
    /// The event's `n`.
    pub n: u64,
    /// `sha256:<hex>` of canonical(event) + LF.
    pub event_sha256: String,
}

/// The `seal` reply (mirrors `openswarm_witness::Sealed`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sealed {
    /// Inputs recorded.
    pub inputs: u64,
    /// Events recorded.
    pub events: u64,
    /// World calls recorded.
    pub calls: u64,
    /// `sha256:<hex>` of `inputs.jsonl`.
    pub inputs_sha256: String,
    /// `sha256:<hex>` of `events.jsonl`.
    pub events_sha256: String,
    /// `sha256:<hex>` of `final.json`.
    pub final_sha256: String,
}

/// The world server's exchange with the Witness (`openswarm.witness.v1`, §3d). Implemented by
/// `openswarm_witness::WitnessClient`, supplied by the composition as a trait object.
pub trait WitnessExchange: Send {
    /// `begin`: call `call` (previous + 1) for input `seq` is about to be sent; answers the
    /// acknowledged `request_sha256` (lowercase hex of canonical(request)).
    fn begin(
        &mut self,
        call: u64,
        seq: u64,
        op: &str,
        request: &Value,
    ) -> Result<String, ExchangeError>;
    /// `complete`: the validated answer and effects of the pending call.
    fn complete(
        &mut self,
        call: u64,
        answer_sha256: &str,
        effects_sha256: &str,
        effects: u64,
    ) -> Result<(), ExchangeError>;
    /// `event`: one event, before the reply that carries it leaves.
    fn event(&mut self, event: &Event) -> Result<EventAck, ExchangeError>;
    /// `events`: consecutive events committed together, before the reply that carries any of them
    /// leaves; the acknowledgment names the last `n`. The default sends one `event` at a time.
    fn events(&mut self, events: &[Event]) -> Result<EventAck, ExchangeError> {
        let mut last = None;
        for event in events {
            last = Some(self.event(event)?);
        }
        last.ok_or_else(|| ExchangeError::Frame { why: "no events".into() })
    }
    /// `seal`: the game closed with `final_document`.
    fn seal(&mut self, final_document: &Value, close_reason: &str)
        -> Result<Sealed, ExchangeError>;
}

/// One exchange shared by the [`GuestWorld`] (calls) and the event sink (events, seal), so the
/// guest profile has exactly one ordered path to the Witness.
#[derive(Clone)]
pub struct SharedExchange(Arc<Mutex<Box<dyn WitnessExchange>>>);

impl SharedExchange {
    /// Share `exchange`.
    pub fn new(exchange: Box<dyn WitnessExchange>) -> Self {
        SharedExchange(Arc::new(Mutex::new(exchange)))
    }

    fn with<T>(
        &self,
        f: impl FnOnce(&mut dyn WitnessExchange) -> Result<T, ExchangeError>,
    ) -> Result<T, ExchangeError> {
        let mut guard = self
            .0
            .lock()
            .map_err(|_| ExchangeError::Frame { why: "the exchange lock is poisoned".into() })?;
        f(guard.as_mut())
    }

    /// `event` through the shared exchange.
    pub fn event(&self, event: &Event) -> Result<EventAck, ExchangeError> {
        self.with(|x| x.event(event))
    }

    /// `events` through the shared exchange.
    pub fn events(&self, events: &[Event]) -> Result<EventAck, ExchangeError> {
        self.with(|x| x.events(events))
    }

    /// `seal` through the shared exchange.
    pub fn seal(
        &self,
        final_document: &Value,
        close_reason: &str,
    ) -> Result<Sealed, ExchangeError> {
        self.with(|x| x.seal(final_document, close_reason))
    }

    /// `seal`, then end the live carrier whatever the seal answered: the guest profile's seal is
    /// the run's last world exchange (the engine's `close`, `final_state` and `scores` and every
    /// acknowledgement for them come before it), so the guest sees EOF on its relay stream and its
    /// init can finish. A successful seal is a normal end, not a fault; a failed seal stays the
    /// run's failure and leaves no dangling stream. `carrier` is `None` before the world is
    /// accepted.
    pub fn seal_and_end(
        &self,
        final_document: &Value,
        close_reason: &str,
        carrier: Option<&ShutdownHandle>,
    ) -> Result<Sealed, ExchangeError> {
        let r = self.seal(final_document, close_reason);
        if let Some(c) = carrier {
            c.end();
        }
        r
    }
}

/// Ends a [`GuestWorld`]'s live carrier from outside the engine (taken before the world is boxed
/// into it). Dropping the world is not enough: the [`Poisoner`] keeps a clone of the stream, so
/// EOF reaches the guest only through an explicit shutdown.
#[derive(Clone)]
pub struct ShutdownHandle {
    stream: Arc<UnixStream>,
}

impl ShutdownHandle {
    /// Shut the stream down both ways (idempotent): the guest reads EOF, and any later call on the
    /// world fails at once. Records no fault.
    pub fn end(&self) {
        let _ = self.stream.shutdown(std::net::Shutdown::Both);
    }
}

/// Why a guest slot or guest world could not be set up.
#[derive(Debug, Error)]
pub enum GuestError {
    /// No connection arrived before the deadline.
    #[error("no guest world connection within the accept deadline")]
    AcceptTimeout,
    /// `accept` failed.
    #[error("guest world accept: {0}")]
    Accept(std::io::Error),
    /// The connection's kernel peer is not the expected helper.
    #[error("guest world peer refused: {0}")]
    Peer(AuthError),
    /// The accepted stream could not be carried.
    #[error("guest world stream: {0}")]
    Stream(std::io::Error),
    /// A second authenticated connection arrived on the one-shot slot.
    #[error("a second authenticated connection on the guest world slot")]
    SecondConnection,
}

/// One accepted, peer-checked connection from the registered world slot, with the peer it was
/// checked against.
#[derive(Debug)]
pub struct GuestSlot {
    stream: UnixStream,
    peer: ExpectedPeer,
}

impl GuestSlot {
    /// Accept the first connection on `listener` (the registered world slot) whose kernel UID is
    /// `expected` (the root helper that relays the VM's stream) before `deadline`. Connections
    /// from other peers are closed before any byte is read or written and the accept goes on;
    /// the last such refusal is reported if the deadline passes. Cancel-safe: dropping the future
    /// drops the listener with no connection taken. The listener comes back in a [`SlotWatch`].
    pub async fn accept(
        listener: tokio::net::UnixListener,
        expected: ExpectedPeer,
        deadline: tokio::time::Instant,
    ) -> Result<(GuestSlot, SlotWatch), GuestError> {
        let mut refused = None;
        loop {
            let accepted = match tokio::time::timeout_at(deadline, listener.accept()).await {
                Err(_) => return Err(refused.map_or(GuestError::AcceptTimeout, GuestError::Peer)),
                Ok(r) => r.map_err(GuestError::Accept)?,
            };
            let (stream, _) = accepted;
            match authorize(&stream, expected) {
                Ok(_) => {
                    let stream = stream.into_std().map_err(GuestError::Stream)?;
                    stream.set_nonblocking(false).map_err(GuestError::Stream)?;
                    let watch = SlotWatch { listener, expected };
                    return Ok((GuestSlot { stream, peer: expected }, watch));
                }
                // closed unread; an unauthenticated peer never poisons the slot
                Err(e) => refused = Some(e),
            }
        }
    }

    /// The peer the stream was checked against.
    pub fn peer(&self) -> ExpectedPeer {
        self.peer
    }
}

/// The slot listener after the one accepted connection. [`SlotWatch::second`] resolves when a
/// second *authenticated* connection arrives (closed unread); the composition then poisons the
/// world with [`GuestWorld::poisoner`] and stops the VM. Dropping the watch closes the listener.
#[derive(Debug)]
pub struct SlotWatch {
    listener: tokio::net::UnixListener,
    expected: ExpectedPeer,
}

impl SlotWatch {
    /// Wait for a second authenticated connection; unauthenticated ones are closed unread and
    /// ignored. An accept error ends the watch with [`GuestError::Accept`].
    pub async fn second(self) -> GuestError {
        loop {
            match self.listener.accept().await {
                Ok((stream, _)) => {
                    if authorize(&stream, self.expected).is_ok() {
                        return GuestError::SecondConnection;
                    }
                }
                Err(e) => return GuestError::Accept(e),
            }
        }
    }
}

/// A typed guest world fault: why the world stopped. Its `Display` is the `world failed: <why>`
/// reason the engine records.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum GuestFault {
    /// The Witness did not acknowledge `begin` (refused, late, or unreachable).
    #[error("witness begin of call {call}: {error}")]
    Begin {
        /// The call.
        call: u64,
        /// Why.
        error: ExchangeError,
    },
    /// The Witness acknowledged a different request digest; the request was not sent.
    #[error("witness begin of call {call} acknowledged request {acked}, not {ours}")]
    BeginDigest {
        /// The call.
        call: u64,
        /// This side's digest.
        ours: String,
        /// What the Witness acknowledged (at most 64 characters).
        acked: String,
    },
    /// The Witness did not acknowledge `complete`.
    #[error("witness complete of call {call}: {error}")]
    Complete {
        /// The call.
        call: u64,
        /// Why.
        error: ExchangeError,
    },
    /// Call 1 is not `hello`, or `hello` does not carry the pinned config.
    #[error("{0}")]
    Hello(&'static str),
    /// The one-shot slot saw a second authenticated connection.
    #[error("a second authenticated connection on the guest world slot")]
    Second,
    /// The world's answer failed the transport checks (oversize, late, wrong id, effects, ...).
    #[error("{0}")]
    Protocol(String),
}

struct Hook {
    exchange: SharedExchange,
    seq: Arc<AtomicU64>,
    fault: Arc<Mutex<Option<GuestFault>>>,
}

impl Hook {
    fn fail(&self, fault: GuestFault) -> String {
        let why = fault.to_string();
        if let Ok(mut slot) = self.fault.lock() &&
            slot.is_none()
        {
            *slot = Some(fault);
        }
        why
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

impl CallHook for Hook {
    fn begin(&mut self, call: u64, op: &str, request: &Value) -> Result<(), String> {
        if let Ok(f) = self.fault.lock() &&
            let Some(f) = f.as_ref()
        {
            return Err(f.to_string());
        }
        if call == 1 && op != "hello" {
            return Err(self.fail(GuestFault::Hello("call 1 must be hello")));
        }
        let ours = sha256_hex(canonical(request).as_bytes());
        let seq = self.seq.load(Ordering::SeqCst);
        match self.exchange.with(|x| x.begin(call, seq, op, request)) {
            Ok(acked) if acked == ours => Ok(()),
            Ok(acked) => Err(self.fail(GuestFault::BeginDigest {
                call,
                ours,
                acked: acked.chars().take(64).collect(),
            })),
            Err(error) => Err(self.fail(GuestFault::Begin { call, error })),
        }
    }

    fn complete(&mut self, call: u64, answer: &[u8], effects: &[Value]) -> Result<(), String> {
        // poisoned while the call was out: release nothing, and never tell the Witness a call
        // completed whose effects will not be applied
        if let Ok(f) = self.fault.lock() &&
            let Some(f) = f.as_ref()
        {
            return Err(f.to_string());
        }
        let answer_sha256 = sha256_hex(answer);
        let effects_sha256 = sha256_hex(canonical(&Value::Array(effects.to_vec())).as_bytes());
        let n = u64::try_from(effects.len()).unwrap_or(u64::MAX);
        self.exchange
            .with(|x| x.complete(call, &answer_sha256, &effects_sha256, n))
            .map_err(|error| self.fail(GuestFault::Complete { call, error }))
    }
}

/// The deadlines of a guest world: boot is the slot's; these bound `hello` and every other call.
#[derive(Debug, Clone, Copy)]
pub struct GuestDeadlines {
    /// One call.
    pub call: Duration,
    /// `hello`.
    pub init: Duration,
}

impl Default for GuestDeadlines {
    fn default() -> Self {
        GuestDeadlines {
            call: Duration::from_millis(lim::CALL_MS),
            init: Duration::from_millis(lim::INIT_MS),
        }
    }
}

/// Poisons a [`GuestWorld`] from another task; the first fault is kept.
#[derive(Clone)]
pub struct Poisoner {
    fault: Arc<Mutex<Option<GuestFault>>>,
    stream: Arc<UnixStream>,
}

impl Poisoner {
    /// Record `fault` and shut the world stream down both ways, so a call waiting on its answer
    /// wakes at once. The call in flight returns the fault with nothing released (the hook's
    /// `complete` and the world's return both re-check), and every later call refuses with it.
    pub fn poison(&self, fault: GuestFault) {
        if let Ok(mut f) = self.fault.lock() {
            f.get_or_insert(fault);
        }
        let _ = self.stream.shutdown(std::net::Shutdown::Both);
    }
}

/// A world in a guest. See the crate docs.
pub struct GuestWorld {
    inner: LineWorld<StreamCarrier>,
    exchange: SharedExchange,
    seq: Arc<AtomicU64>,
    fault: Arc<Mutex<Option<GuestFault>>>,
    stream: Arc<UnixStream>,
    pinned: Option<String>,
}

impl GuestWorld {
    /// A guest world over `slot`'s stream, every call acknowledged through `exchange`, with the
    /// default deadlines.
    pub fn accept(
        slot: GuestSlot,
        exchange: Box<dyn WitnessExchange>,
    ) -> Result<GuestWorld, GuestError> {
        Self::accept_shared(slot, SharedExchange::new(exchange), GuestDeadlines::default())
    }

    /// [`GuestWorld::accept`] over an exchange the event sink shares, with explicit deadlines.
    pub fn accept_shared(
        slot: GuestSlot,
        exchange: SharedExchange,
        deadlines: GuestDeadlines,
    ) -> Result<GuestWorld, GuestError> {
        Self::accept_with_cursor(slot, exchange, deadlines, Arc::new(AtomicU64::new(0)))
    }

    /// [`GuestWorld::accept_shared`] with the input-seq cursor the composition's input sink sets
    /// from each checked journal ack (`begin` names it; 0 until the first input).
    pub fn accept_with_cursor(
        slot: GuestSlot,
        exchange: SharedExchange,
        deadlines: GuestDeadlines,
        seq: Arc<AtomicU64>,
    ) -> Result<GuestWorld, GuestError> {
        let fault = Arc::new(Mutex::new(None));
        let hook = Hook { exchange: exchange.clone(), seq: seq.clone(), fault: fault.clone() };
        let stream = Arc::new(slot.stream.try_clone().map_err(GuestError::Stream)?);
        let inner = LineWorld::over_stream(slot.stream, deadlines.call, deadlines.init)
            .map_err(GuestError::Stream)?
            .with_hook(Box::new(hook));
        Ok(GuestWorld { inner, exchange, seq, fault, stream, pinned: None })
    }

    /// Attach optional process-local live RPC timings. Install before `hello` to cover all calls.
    ///
    /// The observer's bounded queue cannot refuse Witness operations or release effects. Its
    /// `Validated` outcome covers only the inner RPC: this wrapper can still reject the result
    /// after an independent poison. Stream closure during cancellation is recorded without
    /// guessing its cause. No native configuration or A14 serialization is enabled here.
    pub fn with_rpc_observer(mut self, observer: RpcObserver) -> Self {
        self.inner = self.inner.with_rpc_observer(observer);
        self
    }

    /// Require `hello`'s config to be `config` (the pinned expanded engine config), compared as
    /// canonical JSON. A different config is a [`GuestFault::Hello`] before anything is sent.
    pub fn pinned_config(mut self, config: &Map<String, Value>) -> Self {
        self.pinned = Some(canonical(&Value::Object(config.clone())));
        self
    }

    /// A handle that poisons this world from elsewhere (the [`SlotWatch`] task): every later call
    /// fails with `fault` before anything is sent.
    pub fn poisoner(&self) -> Poisoner {
        Poisoner { fault: self.fault.clone(), stream: self.stream.clone() }
    }

    /// A handle that ends the live carrier once the run's last exchange (the seal) is done; see
    /// [`SharedExchange::seal_and_end`].
    pub fn shutdown_handle(&self) -> ShutdownHandle {
        ShutdownHandle { stream: self.stream.clone() }
    }

    /// The shared exchange, for the event sink (`event`, `seal`).
    pub fn exchange(&self) -> SharedExchange {
        self.exchange.clone()
    }

    /// The input `seq` the next calls belong to (the input sink sets it before applying an input).
    pub fn seq_cursor(&self) -> Arc<AtomicU64> {
        self.seq.clone()
    }

    /// `r`, unless the world was poisoned meanwhile: then the fault, and nothing of `r`.
    fn released<T>(&mut self, r: WorldResult<T>) -> WorldResult<T> {
        let poisoned = self.fault.lock().ok().and_then(|f| f.as_ref().map(ToString::to_string));
        match poisoned {
            Some(why) => {
                self.inner.stop(&why);
                Err(WorldError(why))
            }
            None => r,
        }
    }

    /// Why the world stopped, typed, if it did.
    pub fn fault(&self) -> Option<GuestFault> {
        if let Ok(f) = self.fault.lock() &&
            let Some(f) = f.as_ref()
        {
            return Some(f.clone());
        }
        self.inner.stopped().map(|why| GuestFault::Protocol(why.to_string()))
    }
}

impl World for GuestWorld {
    fn hello(&mut self, config: &Map<String, Value>) -> WorldResult<WorldInfo> {
        if let Some(pinned) = &self.pinned &&
            canonical(&Value::Object(config.clone())) != *pinned
        {
            let fault = GuestFault::Hello("hello config is not the pinned config");
            let why = fault.to_string();
            if let Ok(mut f) = self.fault.lock() {
                f.get_or_insert(fault);
            }
            // Stop the world too: no later call may pass as call 1.
            self.inner.stop(&why);
            return Err(WorldError(why));
        }
        let r = self.inner.hello(config);
        self.released(r)
    }

    fn setup(&mut self) -> WorldResult<Vec<Effect>> {
        let r = self.inner.setup();
        self.released(r)
    }

    fn on_open(&mut self, t: i64) -> WorldResult<Vec<Effect>> {
        let r = self.inner.on_open(t);
        self.released(r)
    }

    fn act(
        &mut self,
        t: i64,
        agent: &str,
        action: &str,
        body: &Map<String, Value>,
    ) -> WorldResult<(ActOutcome, Vec<Effect>)> {
        let r = self.inner.act(t, agent, action, body);
        self.released(r)
    }

    fn on_timer(&mut self, t: i64, kind: &str, payload: &Value) -> WorldResult<Vec<Effect>> {
        let r = self.inner.on_timer(t, kind, payload);
        self.released(r)
    }

    fn view(&mut self, t: i64, agent: &str) -> WorldResult<Map<String, Value>> {
        let r = self.inner.view(t, agent);
        self.released(r)
    }

    fn scores(&mut self) -> WorldResult<BTreeMap<String, i64>> {
        let r = self.inner.scores();
        self.released(r)
    }

    fn settle(&mut self, t: i64) -> WorldResult<Vec<Effect>> {
        let r = self.inner.settle(t);
        self.released(r)
    }

    fn close(&mut self, t: i64) -> WorldResult<Vec<Effect>> {
        let r = self.inner.close(t);
        self.released(r)
    }

    fn final_state(&mut self) -> WorldResult<Value> {
        let r = self.inner.final_state();
        self.released(r)
    }

    // the state is one more call through the Witness (begin and complete), like `final`; the diff
    // rode on the `act` answer the Witness already acknowledged
    fn state(&mut self, max_bytes: usize) -> WorldResult<StateAnswer> {
        let r = self.inner.state(max_bytes);
        self.released(r)
    }

    fn take_diff(&mut self) -> StateAnswer {
        self.inner.take_diff()
    }

    fn stub(
        &mut self,
        t: i64,
        agent: &str,
        view: &Map<String, Value>,
        policy: &str,
    ) -> WorldResult<Option<Value>> {
        let r = self.inner.stub(t, agent, view, policy);
        self.released(r)
    }
}
