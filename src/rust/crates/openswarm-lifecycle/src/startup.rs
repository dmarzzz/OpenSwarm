//! Optional helper START and first-Ready diagnostics with caller-owned bounded delivery.
//!
//! The observer installs no task, file, serializer or callback. Existing helper tasks own
//! producers; the caller owns queue draining and retention. The native helper's private opt-in
//! uses [`crate::daemon::run_retained`] for bounded files. Queue acceptance is not durability.
//! Counters are consistent only after producers have joined. Drop can report abandonment,
//! but process death or a stuck task can emit nothing. Neither implies VM cleanup.
//!
//! Intervals use private, process-local `Instant` offsets from handle registration, after
//! factory allocation. They exclude incoming START transport/pre-handle refusal. MachineStart
//! encloses native/provider stages: nested intervals must not be summed. Ready is observed on
//! the host, can precede Running, and is not guest emission time or API usability. Template
//! building before service admission is outside this observer. No A14 clock/schema claim follows.

use crate::protocol::{Handle, Role};
use openswarm_sandbox::startup::{Cleanup, Interval, Progress, Snapshot};
use std::{
    fmt,
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc::{self, Receiver, SyncSender, TryRecvError, TrySendError},
        Arc,
    },
    time::{Duration, Instant},
};

pub(crate) mod factory;
pub(crate) mod retention;

/// Optional observer for one helper incarnation. The caller retains its run/host binding.
#[derive(Clone)]
pub struct Observer {
    sender: SyncSender<Observation>,
    counts: Arc<[Counts; 2]>,
}

impl Observer {
    /// Allocate 1..=1024 fixed-size records. Full/disconnected delivery never fails lifecycle work.
    pub fn channel(capacity: usize) -> Result<(Self, Observations), CapacityError> {
        if !(1..=1024).contains(&capacity) {
            return Err(CapacityError);
        }
        let (sender, receiver) = mpsc::sync_channel(capacity);
        let counts = Arc::new([Counts::default(), Counts::default()]);
        Ok((Self { sender, counts: counts.clone() }, Observations { receiver, counts }))
    }

    /// Accounting survives receiver loss. A snapshot is not a producer shutdown barrier.
    pub fn accounting(&self) -> Accounting {
        Accounting(self.counts.clone())
    }
}

/// Invalid capacity; no queue was allocated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CapacityError;
impl fmt::Display for CapacityError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("startup observation capacity must be 1..=1024")
    }
}
impl std::error::Error for CapacityError {}

/// Caller-owned receiver. Dropping it loses diagnostics only.
pub struct Observations {
    receiver: Receiver<Observation>,
    counts: Arc<[Counts; 2]>,
}
impl Observations {
    /// Read without waiting; the caller chooses its draining/retention policy.
    pub fn try_recv(&self) -> Result<Observation, TryRecvError> {
        self.receiver.try_recv()
    }
    /// Separate START and first-Ready delivery counters.
    pub fn counters(&self, kind: Kind) -> Counters {
        self.counts[kind as usize].snapshot()
    }
}

/// Independent counters that remain available after the receiver disappears.
#[derive(Clone)]
pub struct Accounting(Arc<[Counts; 2]>);
impl Accounting {
    /// Saturating totals; final reconciliation requires all existing producer tasks joined.
    pub fn counters(&self, kind: Kind) -> Counters {
        self.0[kind as usize].snapshot()
    }
}

/// Separate attempts, with no assumed Ready-after-Running order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(usize)]
pub enum Kind {
    /// One newly registered START. Idempotent retries create no new observation.
    Start,
    /// First Ready dequeued for that handle. Missing Ready creates no synthetic record.
    Ready,
}

/// Fixed root-generated identity. No participant name, path, payload or error text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Identity {
    /// The 16 bytes whose canonical hex spelling is the lifecycle Handle.
    pub handle: [u8; 16],
    /// Registered role.
    pub role: Role,
    /// START requested warm restore; no cold fallback is implied.
    pub warm: bool,
}
impl Identity {
    pub(crate) fn new(handle: &Handle, role: Role, warm: bool) -> Self {
        // Handle constructors/deserialization enforce exactly 32 lowercase hexadecimal bytes.
        let nibble = |b: u8| if b <= b'9' { b - b'0' } else { b - b'a' + 10 };
        let mut bytes = [0; 16];
        for (out, pair) in bytes.iter_mut().zip(handle.as_str().as_bytes().chunks_exact(2)) {
            *out = nibble(pair[0]) * 16 + nibble(pair[1]);
        }
        Self { handle: bytes, role, warm }
    }
}

/// Helper intervals. Missing means unentered, never zero duration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(usize)]
pub enum Stage {
    /// Initial ownership/status retention.
    Ownership,
    /// Exact helper semaphore wait, excluding Starting retention.
    PermitWait,
    /// Persist Starting.
    Starting,
    /// Whole Machine::start call, including nested native/provider stages and provider cleanup.
    MachineStart,
    /// Validate current state and persist the Running startup receipt.
    Running,
    /// Existing best-effort legacy start timing write; not receipt durability or Running time.
    TimingWrite,
    /// Failure-triggered helper cleanup and failure retention.
    Cleanup,
    /// Native setup before the provider API; includes optional restore verification.
    NativeSetup,
    /// Retain sandbox ownership and validate returned admission/startup readback.
    NativeReadback,
    /// Attach facts and retain their existing reader task.
    NativeFacts,
    /// First Ready validation, including locks/limits before retention.
    ReadyValidation,
    /// Durable retention of the first Ready, excluding its legacy timing-file write.
    ReadyRetention,
}

/// First startup/Ready disposition. Cleanup failures do not overwrite the original failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// Running receipt returned successfully; says nothing about Ready or terminal cleanup.
    Running,
    /// First Ready was validated and retained.
    ReadyRetained,
    /// A helper stage returned failure.
    Failed(Stage),
    /// The helper wait ended without a permit, or cancellation was observed before the machine.
    InterruptedBeforeStart,
    /// First Ready failed existing validation/limits or was ignored after a prior fact fault.
    ReadyRejected,
    /// Future dropped/unwound without a terminal result. Abort/death may produce no record.
    Abandoned,
}

/// Fixed record sharing a registration origin with other records for the same handle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Observation {
    /// Root-generated identity.
    pub identity: Identity,
    /// Same-process registration origin; never an epoch or cross-process clock domain.
    pub registered_at: Instant,
    /// START or first Ready.
    pub kind: Kind,
    /// First terminal result, independent of cleanup.
    pub outcome: Outcome,
    /// Last host-observed cancellation flag (not a cause inferred from I/O failure).
    pub cancellation_requested: bool,
    /// Offset of this record's completion/drop from registration.
    pub end_offset: Duration,
    /// Helper failure-cleanup result. Normal STOP after startup is outside this record.
    pub cleanup: Cleanup,
    /// Whether the failure/cleanup status append returned successfully; not VM reclamation.
    pub cleanup_retained: Option<bool>,
    /// Nested provider stages, with the same registration origin.
    pub provider: Snapshot,
    stages: [Option<Interval>; 12],
}
impl Observation {
    /// Entered helper interval; MachineStart encloses native/provider intervals.
    pub fn interval(&self, stage: Stage) -> Option<Interval> {
        self.stages[stage as usize]
    }
}

/// Delivery counters. `queued` means accepted by the queue, not received or retained.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Counters {
    /// Terminal/drop records offered.
    pub offered: u64,
    /// Accepted by the bounded queue.
    pub queued: u64,
    /// Rejected because the queue was full.
    pub full: u64,
    /// Rejected because the caller dropped the receiver.
    pub disconnected: u64,
}
#[derive(Default)]
struct Counts {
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
fn increment(n: &AtomicU64) {
    let _ = n.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| Some(n.saturating_add(1)));
}

#[derive(Default)]
pub(crate) struct Attempt(Option<Active>);
struct Active {
    observer: Observer,
    origin: Instant,
    record: Observation,
    active: [Option<Instant>; 12],
    provider: Progress,
}
impl Attempt {
    pub(crate) fn new(
        observer: Option<&Observer>,
        identity: Identity,
        origin: Instant,
        kind: Kind,
    ) -> Self {
        Self(observer.map(|observer| {
            let provider = Progress::new(origin);
            Active {
                observer: observer.clone(),
                origin,
                active: [None; 12],
                record: Observation {
                    identity,
                    registered_at: origin,
                    kind,
                    outcome: Outcome::Abandoned,
                    cancellation_requested: false,
                    end_offset: Duration::ZERO,
                    cleanup: Cleanup::NotEntered,
                    cleanup_retained: None,
                    provider: provider.snapshot(),
                    stages: [None; 12],
                },
                provider,
            }
        }))
    }
    pub(crate) fn begin(&mut self, stage: Stage) {
        if let Some(a) = &mut self.0 {
            a.active[stage as usize] = Some(Instant::now());
        }
    }
    pub(crate) fn end(&mut self, stage: Stage, complete: bool) {
        if let Some(a) = &mut self.0 &&
            let Some(start) = a.active[stage as usize].take()
        {
            a.record.stages[stage as usize] = Some(Interval {
                offset: start.duration_since(a.origin),
                elapsed: start.elapsed(),
                complete,
            });
        }
    }
    pub(crate) fn machine_done(&mut self, complete: bool) {
        // An interrupted nested stage must end no later than its enclosing machine call.
        for stage in [Stage::NativeSetup, Stage::NativeReadback, Stage::NativeFacts] {
            self.end(stage, false);
        }
        self.end(Stage::MachineStart, complete);
    }
    pub(crate) fn provider(&mut self) -> Option<&mut Progress> {
        self.0.as_mut().map(|a| &mut a.provider)
    }
    pub(crate) fn outcome(&mut self, outcome: Outcome) {
        if let Some(a) = &mut self.0 {
            a.record.outcome = outcome;
        }
    }
    pub(crate) fn cancel(&mut self, cancelled: bool) {
        if let Some(a) = &mut self.0 {
            a.record.cancellation_requested |= cancelled;
        }
    }
    pub(crate) fn cleanup_retained(&mut self, retained: bool) {
        if let Some(a) = &mut self.0 {
            a.record.cleanup_retained = Some(retained);
        }
    }
    pub(crate) fn cleanup(&mut self, result: Cleanup) {
        if let Some(a) = &mut self.0 {
            a.record.cleanup = result;
        }
    }
}
impl Drop for Attempt {
    fn drop(&mut self) {
        let Some(mut a) = self.0.take() else { return };
        // Snapshot child intervals first, so every child endpoint is within end_offset.
        a.record.provider = a.provider.snapshot();
        let now = Instant::now();
        for (i, start) in a.active.into_iter().enumerate() {
            if let Some(start) = start {
                a.record.stages[i] = Some(Interval {
                    offset: start.duration_since(a.origin),
                    elapsed: now.duration_since(start),
                    complete: false,
                });
            }
        }
        a.record.end_offset = now.duration_since(a.origin);
        // Keep an already observed first result even if later diagnostic/cleanup work panics.
        // Before any result, the initial Abandoned disposition already describes unwinding.
        let counts = &a.observer.counts[a.record.kind as usize];
        increment(&counts.offered);
        let counter = match a.observer.sender.try_send(a.record) {
            Ok(()) => &counts.queued,
            Err(TrySendError::Full(_)) => &counts.full,
            Err(TrySendError::Disconnected(_)) => &counts.disconnected,
        };
        increment(counter);
    }
}
