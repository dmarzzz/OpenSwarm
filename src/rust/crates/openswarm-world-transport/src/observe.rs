//! Optional process-local timings for the live stream RPC path.
//!
//! The caller owns and drains a bounded queue; no worker, callback, file or serializer is
//! installed. Full/disconnected queues lose diagnostics without changing the RPC. Records carry no
//! bodies, arbitrary error strings, agent names or absolute timestamps. `Instant` durations cannot
//! be aligned with guest clocks or serialized as A14 CLOCK_MONOTONIC observations.

use std::{
    fmt,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, Receiver, SyncSender, TryRecvError, TrySendError},
        Arc,
    },
    time::{Duration, Instant},
};

/// Optional observer consumed by one live [`crate::LineWorld`] or `GuestWorld`.
///
/// Installing it creates no thread and grants no authority. A queue belongs to one world
/// incarnation; the caller retains that binding. Replacing an observer starts a different queue.
pub struct RpcObserver {
    sender: SyncSender<Observation>,
    counts: Arc<Counts>,
}

impl RpcObserver {
    /// Allocate a queue of `capacity` fixed-size records, from 1 through 4096 inclusive.
    ///
    /// Only live stream worlds accept this observer: a process carrier merely queues its write,
    /// whereas the stream's send stage waits for write/flush acknowledgment.
    pub fn channel(capacity: usize) -> Result<(Self, Observations), CapacityError> {
        if !(1..=4096).contains(&capacity) {
            return Err(CapacityError);
        }
        let (sender, receiver) = mpsc::sync_channel(capacity);
        let counts = Arc::new(Counts::default());
        Ok((Self { sender, counts: counts.clone() }, Observations { receiver, counts }))
    }

    pub(crate) fn call(&self, op: &str) -> CallTiming {
        if self.counts.disabled.load(Ordering::Acquire) {
            return CallTiming::default();
        }
        let now = Instant::now();
        CallTiming(Some(Active {
            sender: self.sender.clone(),
            counts: self.counts.clone(),
            started: now,
            stage_started: now,
            stage: Stage::Prepare,
            record: Observation {
                call: None,
                operation: Operation::from_wire(op),
                outcome: Outcome::Unwound,
                stages: [None; 9],
                elapsed: Duration::ZERO,
            },
        }))
    }
}

/// Queue capacity was outside 1 through 4096; no queue was allocated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CapacityError;

impl fmt::Display for CapacityError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("world RPC observation capacity must be 1..=4096")
    }
}

impl std::error::Error for CapacityError {}

/// Caller-owned queue and loss accounting. Receiving/retaining records is the caller's work.
pub struct Observations {
    receiver: Receiver<Observation>,
    counts: Arc<Counts>,
}

impl Observations {
    /// Stop observing new calls without changing the world or discarding queued records.
    ///
    /// A call already observing may still publish after this returns. The caller must reach a
    /// known between-call boundary or join its producer before treating counters as final. This
    /// is permanent for this queue; disabled calls make no offer and read no timing clock.
    pub fn disable(&self) {
        self.counts.disabled.store(true, Ordering::Release);
    }

    /// Receive one record without waiting. An empty queue is not proof of RPC completion.
    pub fn try_recv(&self) -> Result<Observation, TryRecvError> {
        self.receiver.try_recv()
    }

    /// Live counters can be between updates; quiesce the world before comparing their totals.
    /// Values saturate at `u64::MAX`. Queue acceptance is not downstream receipt or retention.
    pub fn counters(&self) -> Counters {
        self.counts.snapshot()
    }

    /// Retain accounting independently of this queue, including after dropping its receiver.
    pub fn accounting(&self) -> Accounting {
        Accounting(self.counts.clone())
    }
}

/// Loss counters retained independently of the queue; no samples or authority are retained here.
#[derive(Clone)]
pub struct Accounting(Arc<Counts>);

impl Accounting {
    /// Snapshot with the same quiescence and saturation rules as [`Observations::counters`].
    pub fn counters(&self) -> Counters {
        self.0.snapshot()
    }
}

/// Terminal offers and their disposition. In-flight calls and process death are not counted.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Counters {
    /// Terminal records offered, including unwinding when Rust destructors run.
    pub offered: u64,
    /// Accepted into the queue; not necessarily read or retained by its receiver.
    pub queued: u64,
    /// Records lost because the bounded queue was full.
    pub full: u64,
    /// Records lost because the receiver had been dropped.
    pub disconnected: u64,
}

/// Fixed protocol operation; unknown future operations never copy arbitrary text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Operation {
    /// Initialize the world.
    Hello,
    /// Set up the world.
    Setup,
    /// Open the game.
    Open,
    /// Apply an action.
    Act,
    /// Handle a timer.
    Timer,
    /// Read an agent view.
    View,
    /// Read scores.
    Scores,
    /// Settle the game.
    Settle,
    /// Close the game.
    Close,
    /// Read final state.
    Final,
    /// Ask for a stub move.
    Stub,
    /// Read the world's state for the record.
    State,
    /// An operation not in this version's fixed vocabulary.
    Other,
}

impl Operation {
    fn from_wire(op: &str) -> Self {
        match op {
            "hello" => Self::Hello,
            "setup" => Self::Setup,
            "open" => Self::Open,
            "act" => Self::Act,
            "timer" => Self::Timer,
            "view" => Self::View,
            "scores" => Self::Scores,
            "settle" => Self::Settle,
            "close" => Self::Close,
            "final" => Self::Final,
            "stub" => Self::Stub,
            "state" => Self::State,
            _ => Self::Other,
        }
    }
}

/// Sequential, non-overlapping intervals inside the synchronous RPC.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(usize)]
pub enum Stage {
    /// Stopped check, ID allocation and request object construction.
    Prepare,
    /// Authoritative begin hook, including hashing/locking/ACK checks; absent without a hook.
    Begin,
    /// JSON encoding and carrier deadline construction, after begin acknowledgment.
    Encode,
    /// Stream write/flush acknowledgment, not guest receipt.
    Send,
    /// Waiting for the bounded reader's line, including guest compute and transit.
    Receive,
    /// JSON/envelope/ID checks and effect validation; excludes later World-method result checks.
    Validate,
    /// Authoritative complete hook, including hashing/locking/ACK checks; absent without a hook.
    Complete,
    /// Copy the validated result and return to the World method; excludes that method's checks.
    Return,
    /// Failure-triggered carrier shutdown/join; not VM teardown or independent cleanup proof.
    Cleanup,
}

/// RPC terminal disposition, separate from World result checks and Witness/replay acceptance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// The RPC envelope/effects and any installed hooks passed. The operation's result can still
    /// be rejected by the World method or an independently poisoned GuestWorld after this point.
    Validated,
    /// A bounded classification of the first RPC failure.
    Failed(Failure),
    /// Rust unwound through the call. Abort, SIGKILL and a stuck call cannot emit this record.
    Unwound,
}

/// Failure categories contain no remote strings or request/answer values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Failure {
    /// Already stopped before allocating a new call ID.
    Stopped,
    /// The authoritative begin hook rejected the request.
    Begin,
    /// Write failed or the stream was closed, possibly by external cancellation.
    SendClosed,
    /// Write acknowledgment missed the existing carrier deadline.
    SendTimeout,
    /// Read ended or the stream was closed, possibly by external cancellation. Cause is unknown.
    ReceiveClosed,
    /// No answer before the existing carrier deadline.
    ReceiveTimeout,
    /// The bounded reader rejected an oversized answer.
    AnswerTooLarge,
    /// Malformed JSON/object/ok field.
    Envelope,
    /// Answer call ID did not match.
    WrongId,
    /// A well-formed envelope said `ok: false`; its reason is never captured.
    RemoteRefusal,
    /// Invalid or disallowed effects.
    Effects,
    /// The authoritative complete hook rejected the answer/effects.
    Complete,
}

/// One fixed-size terminal record. Missing stage durations mean the stage was not entered.
/// The failing stage includes its partial duration; failure cleanup is measured separately.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Observation {
    /// Per-world call ID, absent only when already stopped before ID allocation.
    pub call: Option<u64>,
    /// Fixed operation identity.
    pub operation: Operation,
    /// RPC outcome, not an authoritative run verdict.
    pub outcome: Outcome,
    /// Sum of entered stage intervals, excluding queue publication and later World result checks.
    pub elapsed: Duration,
    stages: [Option<Duration>; 9],
}

impl Observation {
    /// Elapsed duration of an entered stage, including a partial failing stage.
    pub fn duration(&self, stage: Stage) -> Option<Duration> {
        self.stages[stage as usize]
    }
}

#[derive(Default)]
struct Counts {
    disabled: AtomicBool,
    offered: AtomicU64,
    queued: AtomicU64,
    full: AtomicU64,
    disconnected: AtomicU64,
}

impl Counts {
    fn snapshot(&self) -> Counters {
        Counters {
            offered: self.offered.load(Ordering::Relaxed),
            queued: self.queued.load(Ordering::Relaxed),
            full: self.full.load(Ordering::Relaxed),
            disconnected: self.disconnected.load(Ordering::Relaxed),
        }
    }
}

fn increment(counter: &AtomicU64) {
    let _ =
        counter.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| Some(n.saturating_add(1)));
}

#[derive(Default)]
pub(crate) struct CallTiming(Option<Active>);

struct Active {
    sender: SyncSender<Observation>,
    counts: Arc<Counts>,
    started: Instant,
    stage_started: Instant,
    stage: Stage,
    record: Observation,
}

impl CallTiming {
    pub(crate) fn id(&mut self, id: u64) {
        if let Some(a) = &mut self.0 {
            a.record.call = Some(id);
        }
    }

    pub(crate) fn enter(&mut self, stage: Stage) {
        if let Some(a) = &mut self.0 {
            let now = Instant::now();
            a.record.stages[a.stage as usize] = Some(now.duration_since(a.stage_started));
            a.stage_started = now;
            a.stage = stage;
        }
    }

    pub(crate) fn outcome(&mut self, outcome: Outcome) {
        if let Some(a) = &mut self.0 {
            a.record.outcome = outcome;
        }
    }
}

impl Drop for CallTiming {
    fn drop(&mut self) {
        let Some(mut a) = self.0.take() else { return };
        let now = Instant::now();
        a.record.stages[a.stage as usize] = Some(now.duration_since(a.stage_started));
        a.record.elapsed = now.duration_since(a.started);
        if std::thread::panicking() {
            a.record.outcome = Outcome::Unwound;
        }
        increment(&a.counts.offered);
        let counter = match a.sender.try_send(a.record) {
            Ok(()) => &a.counts.queued,
            Err(TrySendError::Full(_)) => &a.counts.full,
            Err(TrySendError::Disconnected(_)) => &a.counts.disconnected,
        };
        increment(counter);
    }
}
