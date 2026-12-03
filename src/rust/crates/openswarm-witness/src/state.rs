//! The Witness's state machine: `recording → sealed → replaying → replayed{match} → accepted |
//! failed{why}`, `poisoned` from any refusal of a mutating verb. One request at a time; every
//! verb goes through [`Witness::handle`], which checks the caller's route, the ordering counters
//! and the state before touching the [`Journal`]; read verbs (`status`, `verdict`, `head`,
//! `page`) never mutate and never poison.

use std::{os::unix::fs::FileExt as _, path::PathBuf};

use openswarm_proto::canonical;
use openswarm_record::{
    files, format::RecordFormat, publish, replay::FirstMismatch, safe, RecordError,
};
use serde_json::Value;
use tokio::sync::watch;

use crate::{
    proto::{typed_event, typed_input, FrozenHead, Reply, Request, Stream, PAGE_BYTES},
    replay::ReplayOutcome,
    sha256_hex, Caller, Evidence, EvidenceFacts, GuestFacts, GuestIdentity, Journal, PinnedConfig,
    Registration, State, Status, TranscriptEntry, Verdict, WitnessError,
};

/// How long `begin` call 1 (the live world) and the replay (the replay world) wait for the
/// guest's `ready` receipt when its handle is already in the chain but the ready receipt is not
/// yet published (the guest's stream can reach the Witness before the helper persists the
/// receipt mirroring its ready fact; measured at 164 ms). This bounds only the ready wait: the
/// 5 s protocol [`crate::DEADLINE`] starts before the lock wait and the parse, so the 2 s does
/// not by itself guarantee the whole call ends within the caller's deadline; the first world
/// call and the replay are each serialized one-shot paths, which keeps practical contention low.
/// The wait runs before any side effect (no journal write, no ack, no guest dispatch): a
/// verified Ready is followed by at most one dispatch of this call; a refusal dispatches nothing
/// (the caller stays free to retry). It holds the Witness lock (`Witness::handle` runs under
/// it, off the executor): nothing else is pending on these paths,
/// and `status`, `head` and `page` are answered from the snapshot without the lock.
pub const READY_WAIT: std::time::Duration = std::time::Duration::from_secs(2);
/// The re-check interval within [`READY_WAIT`].
pub const READY_POLL: std::time::Duration = std::time::Duration::from_millis(50);

/// A guest that already shows retained terminal evidence: exactly `done`, `survivors` (any
/// value), `stop_complete` or `host_fault`. The same set for the live and the replay world.
/// `GuestFacts` keeps no last lifecycle state, so a Failed or Stopped guest with none of these
/// set is not detected here (follow-up: project the last receipt's state into `GuestFacts`).
fn terminal(g: &GuestFacts) -> bool {
    g.done || g.survivors.is_some() || g.stop_complete || g.host_fault
}

/// Why the verified-ready barrier ended without facts.
enum ReadyEnd {
    /// The chain did not verify: refused at once, never retried.
    Evidence(WitnessError),
    /// The guest was still waitable when [`READY_WAIT`] passed (the elapsed wait).
    Timeout(std::time::Duration),
}

/// A world call acknowledged at `begin` and not yet completed.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Pending {
    call: u64,
    seq: u64,
    op: String,
    request_sha256: String,
}

/// What the read verbs need, published after every change so `status`, `verdict`, `head` and
/// `page` can be answered while the state machine is held (a replay in progress).
#[derive(Debug, Clone)]
pub struct Snapshot {
    /// The state and counters.
    pub status: Status,
    /// The published verdict, once accepted.
    pub verdict: Option<Verdict>,
    /// The last completed barrier and its head digest.
    pub barrier: Option<(FrozenHead, String)>,
    /// The run directory (the observer's pages are read from its committed logs).
    pub run_dir: PathBuf,
}

impl Snapshot {
    /// Answer a read verb (`status`, `verdict`, `head`, `page`) from the snapshot; `None` for a
    /// mutating verb. `verdict` is `pending` until the state machine has published it.
    pub fn read(&self, request: &Request) -> Option<Reply> {
        Some(match request {
            Request::Status {} => Reply::Status(self.status.clone()),
            Request::Verdict {} => match (&self.verdict, &self.status.state) {
                (Some(v), _) => Reply::Verdict(Box::new(v.clone())),
                (None, State::Failed { why } | State::Poisoned { why }) => {
                    Reply::refused(why.clone())
                }
                (None, other) => Reply::Pending { state: other.name().into() },
            },
            Request::Head {} => match &self.barrier {
                Some((head, _)) => Reply::Head(Box::new(head.clone())),
                None => Reply::refused("no completed barrier"),
            },
            Request::Page { stream, offset, max_bytes } => {
                match self.page(*stream, *offset, *max_bytes) {
                    Ok(r) => r,
                    Err(e) => Reply::refused(e.to_string()),
                }
            }
            _ => return None,
        })
    }

    /// Committed bytes of the barrier's prefix, cut at a frame boundary, at most C13's page cap.
    pub fn page(&self, stream: Stream, offset: u64, max_bytes: u64) -> Result<Reply, WitnessError> {
        let Some((head, head_sha256)) = &self.barrier else {
            return Err(WitnessError::refused("page", "no completed barrier"));
        };
        let (extent, name) = match stream {
            Stream::Inputs => (&head.head.inputs, files::INPUTS),
            Stream::Events => (&head.head.events, files::EVENTS),
        };
        if offset > extent.bytes {
            return Err(WitnessError::refused("page", "offset is past the barrier"));
        }
        let end = extent.bytes.min(offset.saturating_add(max_bytes.min(PAGE_BYTES as u64)));
        let mut buf = vec![0u8; (end - offset) as usize];
        if !buf.is_empty() {
            let path = self.run_dir.join(name);
            let file = safe::open(&path, safe::MAX_EVIDENCE_BYTES)?;
            file.read_exact_at(&mut buf, offset).map_err(|source| {
                WitnessError::Storage(RecordError::Durability { path, op: "read", source })
            })?;
        }
        match buf.iter().rposition(|b| *b == b'\n') {
            Some(i) => buf.truncate(i + 1),
            None if end < extent.bytes => {
                return Err(WitnessError::refused("page", "max_bytes is below the next frame"));
            }
            None => {}
        }
        let data = String::from_utf8(buf)
            .map_err(|_| WitnessError::refused("page", "a record frame is not UTF-8"))?;
        Ok(Reply::Page {
            stream,
            head_sha256: head_sha256.clone(),
            offset,
            next: offset + data.len() as u64,
            data,
        })
    }
}

/// The Witness of one run.
pub struct Witness {
    config: PinnedConfig,
    registration: Registration,
    journal: Box<dyn Journal>,
    evidence: Box<dyn Evidence>,
    state: State,
    facts: EvidenceFacts,
    pending: Option<Pending>,
    sealed: Option<crate::Sealed>,
    barrier: Option<(FrozenHead, String)>,
    mismatch: Option<FirstMismatch>,
    verdict: Option<Verdict>,
    /// The `seq` of the last acknowledged event: events are non-decreasing in `seq`.
    last_event_seq: u64,
    snapshot: watch::Sender<Snapshot>,
}

fn role_name(role: openswarm_lifecycle::protocol::Role) -> &'static str {
    match role {
        openswarm_lifecycle::protocol::Role::LiveWorld => "live_world",
        openswarm_lifecycle::protocol::Role::ReplayWorld => "replay_world",
        openswarm_lifecycle::protocol::Role::Agent => "agent",
        openswarm_lifecycle::protocol::Role::Template => "template",
    }
}

fn hex64(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

impl Witness {
    /// A Witness in `recording`, over its journal and evidence reader.
    pub fn new(
        config: PinnedConfig,
        registration: Registration,
        journal: Box<dyn Journal>,
        evidence: Box<dyn Evidence>,
    ) -> Self {
        let counts = journal.counts();
        let snapshot = Snapshot {
            status: Status {
                state: State::Recording,
                inputs: counts.inputs,
                events: counts.events,
                calls: counts.calls,
            },
            verdict: None,
            barrier: None,
            run_dir: journal.run_dir().to_path_buf(),
        };
        Self {
            config,
            registration,
            journal,
            evidence,
            state: State::Recording,
            facts: EvidenceFacts::default(),
            pending: None,
            sealed: None,
            barrier: None,
            mismatch: None,
            verdict: None,
            last_event_seq: 0,
            snapshot: watch::channel(snapshot).0,
        }
    }

    /// A receiver of the read-verb snapshot, updated after every change; the service answers
    /// `status`, `verdict`, `head` and `page` from it while the state machine is busy.
    pub fn watch(&self) -> watch::Receiver<Snapshot> {
        self.snapshot.subscribe()
    }

    /// The current snapshot.
    pub fn snapshot(&self) -> Snapshot {
        self.snapshot.borrow().clone()
    }

    fn publish_snapshot(&self) {
        let snapshot = Snapshot {
            status: self.status(),
            verdict: self.verdict.clone(),
            barrier: self.barrier.clone(),
            run_dir: self.journal.run_dir().to_path_buf(),
        };
        self.snapshot.send_replace(snapshot);
    }

    /// The state.
    pub fn state(&self) -> &State {
        &self.state
    }

    /// `status`.
    pub fn status(&self) -> Status {
        let c = self.journal.counts();
        Status { state: self.state.clone(), inputs: c.inputs, events: c.events, calls: c.calls }
    }

    /// The pinned config.
    pub fn config(&self) -> &PinnedConfig {
        &self.config
    }

    /// The registration.
    pub fn registration(&self) -> &Registration {
        &self.registration
    }

    /// The run directory.
    pub fn run_dir(&self) -> &std::path::Path {
        self.journal.run_dir()
    }

    /// The published verdict, once accepted.
    pub fn verdict(&self) -> Option<&Verdict> {
        self.verdict.as_ref()
    }

    /// Serve one request from an authenticated `caller`. Never panics; a refusal of a mutating
    /// verb poisons the Witness and is answered `refused`.
    pub fn handle(&mut self, caller: Caller, request: &Request) -> Reply {
        // a route refusal is a transport-level fault, not a protocol violation: never poisons
        if !request.allowed(caller) {
            return Reply::refused(format!("{caller:?} may not {}", request.verb()));
        }
        let reply = match request {
            Request::Verdict {} => self.verdict_reply(),
            Request::Status {} | Request::Head {} | Request::Page { .. } => {
                self.snapshot().read(request).unwrap_or_else(|| Reply::refused("not a read verb"))
            }
            mutating => match self.mutate(mutating) {
                Ok(reply) => reply,
                Err(e) => self.poison(request.verb(), e.to_string()),
            },
        };
        self.publish_snapshot();
        reply
    }

    fn recording(&self, verb: &'static str) -> Result<(), WitnessError> {
        match &self.state {
            State::Recording => Ok(()),
            State::Poisoned { why } => Err(WitnessError::refused(verb, format!("poisoned: {why}"))),
            other => Err(WitnessError::refused(
                verb,
                format!("the Witness is {}, not recording", other.name()),
            )),
        }
    }

    fn mutate(&mut self, request: &Request) -> Result<Reply, WitnessError> {
        if let State::Poisoned { why } = &self.state {
            return Err(WitnessError::refused(request.verb(), format!("poisoned: {why}")));
        }
        match request {
            Request::Input { seq, input, epoch_ms } => {
                self.recording("input")?;
                let input = typed_input(input)?;
                let expected = self.journal.counts().inputs + 1;
                if *seq != expected || input.seq != *seq {
                    return Err(WitnessError::OutOfOrder {
                        kind: "seq",
                        expected,
                        got: input.seq.max(*seq),
                    });
                }
                if epoch_ms.is_some() && *seq != 1 {
                    return Err(WitnessError::refused(
                        "input",
                        "epoch_ms travels with the first input only",
                    ));
                }
                if self.pending.is_some() {
                    return Err(WitnessError::refused("input", "a world call is pending"));
                }
                let ack = self.journal.append_input(&input)?;
                Ok(Reply::InputAck { seq: ack.seq, digest: ack.digest })
            }
            Request::Begin { call, seq, op, request_sha256, request } => {
                self.recording("begin")?;
                if self.pending.is_some() {
                    return Err(WitnessError::refused("begin", "a world call is already pending"));
                }
                let counts = self.journal.counts();
                let expected = counts.calls + 1;
                if *call != expected {
                    return Err(WitnessError::OutOfOrder { kind: "call", expected, got: *call });
                }
                if *seq > counts.inputs {
                    return Err(WitnessError::refused(
                        "begin",
                        format!("seq {seq} is not a recorded input"),
                    ));
                }
                let digest = sha256_hex(canonical(request).as_bytes());
                if *request_sha256 != digest {
                    return Err(WitnessError::refused(
                        "begin",
                        "request_sha256 is not the canonical request's digest",
                    ));
                }
                if request.get("op").and_then(Value::as_str) != Some(op.as_str()) {
                    return Err(WitnessError::refused("begin", "op differs from request.op"));
                }
                if *call == 1 {
                    if op != "hello" {
                        return Err(WitnessError::refused("begin", "call 1 is hello"));
                    }
                    self.live_ready_within("begin", READY_WAIT)?;
                    let Some(cfg) = request.get("config") else {
                        return Err(WitnessError::refused("begin", "hello carries config"));
                    };
                    if canonical(cfg) != self.config.hello_config_canonical()? {
                        return Err(WitnessError::refused(
                            "begin",
                            "hello config differs from the pinned config",
                        ));
                    }
                } else if op == "hello" {
                    return Err(WitnessError::refused("begin", "a second hello"));
                }
                self.pending = Some(Pending {
                    call: *call,
                    seq: *seq,
                    op: op.clone(),
                    request_sha256: request_sha256.clone(),
                });
                Ok(Reply::BeginAck { call: *call, request_sha256: request_sha256.clone() })
            }
            Request::Complete { call, answer_sha256, effects_sha256, effects } => {
                self.recording("complete")?;
                let Some(p) = self.pending.clone() else {
                    return Err(WitnessError::refused("complete", "no call is pending"));
                };
                if p.call != *call {
                    return Err(WitnessError::OutOfOrder {
                        kind: "call",
                        expected: p.call,
                        got: *call,
                    });
                }
                if !hex64(answer_sha256) || !hex64(effects_sha256) {
                    return Err(WitnessError::refused(
                        "complete",
                        "digests are 64 lowercase hex characters",
                    ));
                }
                if *effects > openswarm_world_transport::MAX_EFFECTS as u64 {
                    return Err(WitnessError::refused(
                        "complete",
                        "more effects than a world answer may carry",
                    ));
                }
                self.journal.append_transcript(&TranscriptEntry {
                    call: p.call,
                    seq: p.seq,
                    op: p.op,
                    request_sha256: p.request_sha256,
                    answer_sha256: answer_sha256.clone(),
                    effects_sha256: effects_sha256.clone(),
                    effects: *effects,
                })?;
                self.pending = None;
                Ok(Reply::CompleteAck {
                    call: *call,
                    answer_sha256: answer_sha256.clone(),
                    effects_sha256: effects_sha256.clone(),
                })
            }
            Request::Event { n, seq, event } => {
                self.recording("event")?;
                let event = typed_event(event)?;
                let counts = self.journal.counts();
                let expected = counts.events + 1;
                if *n != expected || event.n != *n {
                    return Err(WitnessError::OutOfOrder {
                        kind: "n",
                        expected,
                        got: event.n.max(*n),
                    });
                }
                if event.seq != *seq || *seq > counts.inputs || *seq < self.last_event_seq {
                    return Err(WitnessError::refused(
                        "event",
                        format!("seq {seq} is not the event's recorded input"),
                    ));
                }
                let ack = self.journal.append_event(&event)?;
                self.last_event_seq = *seq;
                Ok(Reply::EventAck(ack))
            }
            Request::Events { events } => {
                self.recording("events")?;
                if events.is_empty() || events.len() > crate::proto::MAX_EVENTS {
                    return Err(WitnessError::refused(
                        "events",
                        format!("1 to {} events in one request", crate::proto::MAX_EVENTS),
                    ));
                }
                // every event checked as `event` checks it, before any is written
                let counts = self.journal.counts();
                let mut typed = Vec::with_capacity(events.len());
                let mut last_seq = self.last_event_seq;
                for (i, v) in events.iter().enumerate() {
                    let event = typed_event(v)?;
                    let expected = counts.events + 1 + i as u64;
                    if event.n != expected {
                        return Err(WitnessError::OutOfOrder { kind: "n", expected, got: event.n });
                    }
                    if event.seq > counts.inputs || event.seq < last_seq {
                        return Err(WitnessError::refused(
                            "events",
                            format!("seq {} is not the event's recorded input", event.seq),
                        ));
                    }
                    last_seq = event.seq;
                    typed.push(event);
                }
                let ack = self.journal.append_events(&typed)?;
                self.last_event_seq = last_seq;
                Ok(Reply::EventsAck(ack))
            }
            Request::CheckpointComplete { frozen } => {
                if !matches!(self.state, State::Recording | State::Sealed) {
                    return Err(WitnessError::refused(
                        "checkpoint_complete",
                        "the record is beyond sealing",
                    ));
                }
                if self.pending.is_some() {
                    return Err(WitnessError::refused(
                        "checkpoint_complete",
                        "a world call is pending",
                    ));
                }
                // the same completed barrier again is idempotent: acknowledged, never rewritten
                if let Some((prev, digest)) = &self.barrier &&
                    prev == frozen.as_ref()
                {
                    return Ok(Reply::BarrierAck {
                        through_t: prev.head.through_t,
                        inputs: prev.head.inputs.count,
                        events: prev.head.events.count,
                        head_sha256: digest.clone(),
                    });
                }
                let head_sha256 = self.check_barrier(frozen)?;
                self.journal.append_barrier(frozen)?;
                self.barrier = Some(((**frozen).clone(), head_sha256.clone()));
                Ok(Reply::BarrierAck {
                    through_t: frozen.head.through_t,
                    inputs: frozen.head.inputs.count,
                    events: frozen.head.events.count,
                    head_sha256,
                })
            }
            Request::Seal { final_document, close_reason } => {
                self.recording("seal")?;
                if self.pending.is_some() {
                    return Err(WitnessError::refused("seal", "a world call is pending"));
                }
                let counts = self.journal.counts();
                if final_document.get("inputs").and_then(Value::as_u64) != Some(counts.inputs) ||
                    final_document.get("events").and_then(Value::as_u64) != Some(counts.events)
                {
                    return Err(WitnessError::refused(
                        "seal",
                        "final does not count the recorded inputs and events",
                    ));
                }
                self.live_ready("seal")?;
                let sealed = self.journal.seal(final_document, close_reason)?;
                self.sealed = Some(sealed.clone());
                self.state = State::Sealed;
                Ok(Reply::Sealed(sealed))
            }
            read => Err(WitnessError::refused(read.verb(), "not a mutating verb")),
        }
    }

    /// Re-read root's receipts and require the live world guest `ready` with no retained host
    /// fault (before call 1 and before `seal`); the facts are kept for the verdict.
    fn live_ready(&mut self, verb: &'static str) -> Result<(), WitnessError> {
        let facts = self.evidence.verify_receipts(&self.registration).map_err(|e| {
            WitnessError::refused(verb, format!("live world not ready in evidence: {e}"))
        })?;
        if !facts.ready(openswarm_lifecycle::protocol::Role::LiveWorld) || !facts.no_host_fault() {
            return Err(WitnessError::refused(verb, "live world not ready in evidence"));
        }
        self.facts = facts;
        Ok(())
    }

    /// The bounded verified-ready barrier shared by `begin` call 1 (the live world) and the replay
    /// (the replay world): verify the chain, and while the `role` guest is present, not ready, not
    /// terminal and with no host fault anywhere, re-verify every [`READY_POLL`] for at most
    /// `wait`. Every pass is the full strict verification (the chain only grows). Answers the
    /// last verified facts as soon as waiting cannot help (ready, or absent, terminal or
    /// faulted: the caller's own checks then decide, unchanged), a verification refusal at once,
    /// and [`ReadyEnd::Timeout`] when the bound passed, checked after every verification and
    /// before any facts are answered, so a slow final pass never succeeds past the bound. It only
    /// re-reads root's receipts: no state is touched, no guest bytes are sent, nothing is
    /// reconnected or retried.
    fn verified_ready(
        &mut self,
        role: openswarm_lifecycle::protocol::Role,
        wait: std::time::Duration,
    ) -> Result<EvidenceFacts, ReadyEnd> {
        let started = std::time::Instant::now();
        loop {
            let facts =
                self.evidence.verify_receipts(&self.registration).map_err(ReadyEnd::Evidence)?;
            let elapsed = started.elapsed();
            if elapsed > wait {
                return Err(ReadyEnd::Timeout(elapsed));
            }
            let guest = match role {
                openswarm_lifecycle::protocol::Role::LiveWorld => facts.live.as_ref(),
                _ => facts.replay.as_ref(),
            };
            let waitable = facts.no_host_fault() && guest.is_some_and(|g| !g.ready && !terminal(g));
            if !waitable || elapsed + READY_POLL > wait {
                if waitable {
                    return Err(ReadyEnd::Timeout(elapsed));
                }
                return Ok(facts);
            }
            std::thread::sleep(READY_POLL);
        }
    }

    /// [`Witness::live_ready`] behind the [`Witness::verified_ready`] barrier (`begin` call 1).
    /// A live guest that is ready but already [`terminal`] is refused too (the covered set is
    /// that function's, identical for the replay world).
    fn live_ready_within(
        &mut self,
        verb: &'static str,
        wait: std::time::Duration,
    ) -> Result<(), WitnessError> {
        let facts = match self.verified_ready(openswarm_lifecycle::protocol::Role::LiveWorld, wait)
        {
            Ok(facts) => facts,
            Err(ReadyEnd::Evidence(e)) => {
                return Err(WitnessError::refused(
                    verb,
                    format!("live world not ready in evidence: {e}"),
                ));
            }
            Err(ReadyEnd::Timeout(waited)) => {
                return Err(WitnessError::refused(
                    verb,
                    format!(
                        "live world not ready in evidence (waited {} ms for its ready receipt)",
                        waited.as_millis()
                    ),
                ));
            }
        };
        if !facts.ready(openswarm_lifecycle::protocol::Role::LiveWorld) ||
            !facts.no_host_fault() ||
            facts.live.as_ref().is_some_and(terminal)
        {
            return Err(WitnessError::refused(verb, "live world not ready in evidence"));
        }
        self.facts = facts;
        Ok(())
    }

    /// Compare a declared barrier with the journals and pins; answer the head digest.
    fn check_barrier(&self, frozen: &FrozenHead) -> Result<String, WitnessError> {
        let r = |why: &str| WitnessError::refused("checkpoint_complete", why);
        let h = &frozen.head;
        if h.schema != "openswarm.replica-head.v1" || h.record_format != RecordFormat::current() {
            return Err(r("schema or record format"));
        }
        if h.spec_sha256 != self.config.spec_sha256 ||
            h.config_sha256 != self.config.config_sha256() ||
            h.world_sha256 != self.registration.world_sha256
        {
            return Err(r("pins differ from the registration"));
        }
        let counts = self.journal.counts();
        if h.inputs.count != counts.inputs || h.events.count != counts.events {
            return Err(r("declared counts differ from the journals"));
        }
        let inputs = self.journal.committed(true, 0, usize::MAX)?;
        let events = self.journal.committed(false, 0, usize::MAX)?;
        if h.inputs.bytes != inputs.len() as u64 || h.inputs.sha256 != sha256_hex(&inputs) {
            return Err(r("declared input bytes or digest differ from the journal"));
        }
        if h.events.bytes != events.len() as u64 || h.events.sha256 != sha256_hex(&events) {
            return Err(r("declared event bytes or digest differ from the journal"));
        }
        if h.through_t < 0 {
            return Err(r("through_t is negative"));
        }
        let p = &frozen.materialized;
        if p.seq != counts.inputs || p.cursor != counts.events {
            return Err(r("projection counters differ from the journals"));
        }
        let closed = p.state == "closed";
        if closed != self.sealed.is_some() || closed != p.final_document.is_some() {
            return Err(r("a closed projection needs the sealed final and only then"));
        }
        if let (Some(fin), Some(sealed)) = (&p.final_document, &self.sealed) {
            let mut line = canonical(fin).into_bytes();
            line.push(b'\n');
            if crate::sha256_prefixed(&line) != sealed.final_sha256 {
                return Err(r("projection final differs from the sealed final"));
            }
        }
        let projection = serde_json::to_value(p).map_err(|e| r(&e.to_string()))?;
        if h.materialized_sha256 != sha256_hex(canonical(&projection).as_bytes()) {
            return Err(r("materialized_sha256 is not the projection's digest"));
        }
        // a different barrier must move forward in time (an identical one was answered above)
        if let Some((prev, _)) = &self.barrier &&
            prev.head.through_t >= h.through_t
        {
            return Err(WitnessError::OutOfOrder {
                kind: "barrier",
                expected: prev.head.through_t.saturating_add(1).max(0) as u64,
                got: h.through_t.max(0) as u64,
            });
        }
        let head = serde_json::to_value(h).map_err(|e| r(&e.to_string()))?;
        Ok(sha256_hex(canonical(&head).as_bytes()))
    }

    fn poison(&mut self, verb: &'static str, why: impl Into<String>) -> Reply {
        let why = why.into();
        if !matches!(self.state, State::Poisoned { .. } | State::Failed { .. } | State::Accepted) {
            self.state = State::Poisoned { why: format!("{verb}: {why}") };
        }
        Reply::refused(why)
    }

    fn fail(&mut self, why: impl Into<String>) {
        let why = why.into();
        if !matches!(self.state, State::Failed { .. } | State::Poisoned { .. }) {
            self.state = State::Failed { why };
        }
    }

    /// Re-read the evidence and refuse unless both guests are registered, distinct and verified.
    fn gate(&mut self, facts: EvidenceFacts) -> Result<(), WitnessError> {
        let r = |why: &str| WitnessError::evidence(why);
        if !facts.live_and_replay_handles_distinct() {
            return Err(r("live and replay guests are not two distinct registered roles"));
        }
        if !facts.no_host_fault() {
            return Err(r("a root host fault is retained in the receipt chain"));
        }
        if !facts.startup_verified() {
            return Err(r("a startup receipt did not verify"));
        }
        for g in [&facts.live, &facts.replay] {
            let g: &GuestFacts = g.as_ref().ok_or_else(|| r("missing guest"))?;
            let expected = match g.role {
                openswarm_lifecycle::protocol::Role::LiveWorld => &self.registration.live_recipe,
                _ => &self.registration.replay_recipe,
            };
            if &g.recipe != expected {
                return Err(r("a guest runs an unregistered recipe"));
            }
            let Some(w) = &g.world else { return Err(r("no world fact for a guest")) };
            let bundle_ok = match &self.registration.bundle_sha256 {
                Some(b) => &w.bundle_sha256 == b,
                None => w.bundle_sha256.is_empty(),
            };
            if !bundle_ok ||
                w.sdk_sha256 != self.registration.sdk_sha256 ||
                w.python != self.registration.python_sha256
            {
                return Err(r("a guest's world fact differs from the registration"));
            }
        }
        self.facts = facts;
        Ok(())
    }

    /// The replay guest's stream was accepted on the slot: gate on evidence (the replay guest
    /// `ready`, both guests registered and distinct), replay, record the outcome. Blocking; call
    /// off the executor. On `Err` the state is `failed`.
    pub fn run_replay(
        &mut self,
        world: Box<dyn openswarm_engine::World>,
    ) -> Result<(), WitnessError> {
        let r = self.run_replay_inner(world);
        self.publish_snapshot();
        r
    }

    fn run_replay_inner(
        &mut self,
        world: Box<dyn openswarm_engine::World>,
    ) -> Result<(), WitnessError> {
        if self.state != State::Sealed {
            let why = format!("the Witness is {}, not sealed", self.state.name());
            return Err(WitnessError::refused("replay", why));
        }
        let facts = match self
            .verified_ready(openswarm_lifecycle::protocol::Role::ReplayWorld, READY_WAIT)
        {
            Ok(facts) => facts,
            Err(ReadyEnd::Evidence(e)) => {
                self.fail(e.to_string());
                return Err(e);
            }
            Err(ReadyEnd::Timeout(waited)) => {
                let e = WitnessError::evidence(format!(
                    "the replay guest is not ready (waited {} ms for its ready receipt)",
                    waited.as_millis()
                ));
                self.fail(e.to_string());
                return Err(e);
            }
        };
        if let Err(e) = self.gate(facts) {
            self.fail(e.to_string());
            return Err(e);
        }
        if !self.facts.ready(openswarm_lifecycle::protocol::Role::ReplayWorld) {
            let e = WitnessError::evidence("the replay guest is not ready");
            self.fail(e.to_string());
            return Err(e);
        }
        // a ready replay target that is already terminal is refused before any dispatch
        if self.facts.replay.as_ref().is_some_and(terminal) {
            let e = WitnessError::evidence("the replay guest is already terminal");
            self.fail(e.to_string());
            return Err(e);
        }
        self.state = State::Replaying;
        self.publish_snapshot();
        match crate::replay::verify(&self.config, self.journal.run_dir(), world) {
            Ok(ReplayOutcome::Matched { .. }) => {
                self.state = State::Replayed { matched: true };
                Ok(())
            }
            Ok(ReplayOutcome::Mismatch(m)) => {
                let verdict = openswarm_record::replay::Verdict {
                    matched: false,
                    events: 0,
                    inputs: 0,
                    first_mismatch: Some(m.clone()),
                    error: None,
                    refused: None,
                    world: Vec::new(),
                    record_format: None,
                };
                let why = RecordError::Mismatch {
                    index: m.index,
                    what: if m.what == "final" { "final" } else { "event" },
                    expected: None,
                    got: None,
                }
                .to_string();
                // a storage fault while reporting the mismatch must still leave the Witness
                // terminal: `failed`, carrying the first mismatch, never `replaying`
                let published = self.publish_replay_json(&verdict);
                self.mismatch = Some(m);
                self.state = State::Replayed { matched: false };
                match published {
                    Ok(()) => {
                        self.fail(why.clone());
                        Err(WitnessError::Replay(RecordError::Incomplete { what: "replay", why }))
                    }
                    Err(e) => {
                        self.fail(format!("{why}; replay.json not published: {e}"));
                        Err(e)
                    }
                }
            }
            Err(e) => {
                if let WitnessError::Replay(re) = &e {
                    let _ = self.publish_replay_json(&openswarm_record::replay::Verdict::refused(
                        re,
                        Vec::new(),
                    ));
                }
                self.fail(e.to_string());
                Err(e)
            }
        }
    }

    fn publish_replay_json(
        &self,
        v: &openswarm_record::replay::Verdict,
    ) -> Result<(), WitnessError> {
        let mut text =
            serde_json::to_vec_pretty(v).map_err(|e| WitnessError::frame(e.to_string()))?;
        text.push(b'\n');
        publish::publish(&self.journal.run_dir().join(openswarm_record::files::REPLAY), &text)?;
        Ok(())
    }

    /// `verdict`: publish once both stop receipts verify; re-reads evidence only.
    fn verdict_reply(&mut self) -> Reply {
        if let Some(v) = &self.verdict {
            return Reply::Verdict(Box::new(v.clone()));
        }
        match &self.state {
            State::Replayed { matched: true } => {}
            State::Failed { why } | State::Poisoned { why } => return Reply::refused(why.clone()),
            other => return Reply::Pending { state: other.name().into() },
        }
        let gated =
            self.evidence.verify_receipts(&self.registration).and_then(|facts| self.gate(facts));
        if let Err(e) = gated {
            self.fail(e.to_string());
            return Reply::refused(e.to_string());
        }
        if !self.facts.survivors_zero() || !self.facts.stop_complete() {
            // terminal per guest once its chain is complete (its stop receipt is present): a
            // stopped guest without a survivors fact, or with survivors, can never be accepted;
            // a chain still in progress stays `pending`
            let terminal = [&self.facts.live, &self.facts.replay]
                .into_iter()
                .flatten()
                .filter(|g| g.stop_complete)
                .find_map(|g| match g.survivors {
                    None => Some(
                        "guest facts incomplete: stopped before its survivors fact".to_string(),
                    ),
                    Some(0) => None,
                    Some(n) => Some(format!("survivors {n} for {}", role_name(g.role))),
                });
            if let Some(why) = terminal {
                self.fail(why.clone());
                return Reply::refused(why);
            }
            return Reply::Pending { state: "replayed".into() };
        }
        let (Some(sealed), Some(live), Some(replay)) =
            (&self.sealed, &self.facts.live, &self.facts.replay)
        else {
            return Reply::refused("not sealed or no guest facts");
        };
        let identity = |g: &GuestFacts| GuestIdentity {
            handle: g.handle.clone(),
            recipe: g.recipe.clone(),
            survivors: g.survivors.unwrap_or(u64::MAX),
            stop_receipt_sha256: g.stop_receipt_sha256.clone().unwrap_or_default(),
        };
        let verdict = Verdict {
            schema: crate::VERDICT_SCHEMA.into(),
            matched: true,
            inputs_sha256: sealed.inputs_sha256.clone(),
            events_sha256: sealed.events_sha256.clone(),
            final_sha256: sealed.final_sha256.clone(),
            world_sha256: self.registration.world_sha256.clone(),
            spec_sha256: self.config.spec_sha256.clone(),
            live: identity(live),
            replay: identity(replay),
            first_mismatch: None,
        };
        let replay_json = openswarm_record::replay::Verdict {
            matched: true,
            events: sealed.events as usize,
            inputs: sealed.inputs as usize,
            first_mismatch: None,
            error: None,
            refused: None,
            world: vec![format!("guest:{}", self.registration.world_sha256)],
            record_format: Some(RecordFormat::current()),
        };
        match self.journal.publish_verdict(&verdict, &replay_json) {
            Ok(()) => {
                self.verdict = Some(verdict.clone());
                self.state = State::Accepted;
                Reply::Verdict(Box::new(verdict))
            }
            Err(e) => {
                self.fail(e.to_string());
                Reply::refused(e.to_string())
            }
        }
    }
}
