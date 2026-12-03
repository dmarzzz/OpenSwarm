//! Bounded line handoff to one owned blocking writer. This module defines no wire schema.
//!
//! Producers reserve capacity before constructing a line, never wait for queue space or I/O,
//! and never acquire a writer-owned lock. Counters are cumulative: concurrent snapshots do not
//! claim an atomic cut or a localized loss interval. The caller owns payload validation, file
//! opening/permissions, protocol numbering and header/drop/close generation.

use std::{
    io::{self, Write},
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        mpsc::{self, Receiver, SyncSender, TrySendError},
        Arc, Mutex,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use crate::Clock;

const CLOSED: u64 = 1 << 63;
const ACTIVE: u64 = CLOSED - 1;
const POLL: Duration = Duration::from_millis(2);

/// Mechanical limits, including in-progress reservations and the line being written.
/// Data and control output allowances are separate; their sums bound the entire output.
/// These are not an A14 header or an accepted trial configuration.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub queue_records: usize,
    pub queue_bytes: usize,
    pub line_bytes: usize,
    pub data_records: u64,
    pub data_bytes: u64,
    pub control_records: u64,
    pub control_bytes: u64,
}

impl Limits {
    fn validate(self) -> io::Result<Self> {
        if self.queue_records == 0 ||
            self.queue_records > 4096 ||
            self.queue_bytes == 0 ||
            self.queue_bytes > 4 * 1024 * 1024 ||
            self.line_bytes < 2 ||
            self.line_bytes > 4096 ||
            self.line_bytes > self.queue_bytes ||
            self.data_records == 0 ||
            self.data_records > 4_000_000 ||
            self.data_bytes == 0 ||
            self.data_bytes > 256 * 1024 * 1024 ||
            self.control_records == 0 ||
            self.control_records > 32768 ||
            self.control_bytes == 0 ||
            self.control_bytes > 65536
        {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "diagnostic writer limits"));
        }
        Ok(self)
    }
}

/// Fixed accounting labels; the eventual serializer owns their protocol meaning.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(usize)]
pub enum Kind {
    Header,
    Sample,
    Span,
    Entity,
    Observation,
    Counts,
    Clock,
    Drop,
    Close,
}

pub const KINDS: usize = 9;

/// Control capacity is explicit and bounded. Callers must restrict which records may use it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Class {
    Data,
    Control,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(usize)]
pub enum Loss {
    QueueRecords,
    QueueBytes,
    InvalidLine,
    Abandoned,
    DataRecords,
    DataBytes,
    ControlRecords,
    ControlBytes,
    WriteFailure,
    WriterStopped,
}

pub const LOSSES: usize = 10;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// Admission closed before this offer entered the segment; not a segment loss.
    Closed,
    Lost(Loss),
    /// Exact accounting is unavailable. Counters never wrap to zero.
    CounterOverflow,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Failure {
    Write(io::ErrorKind),
    Flush(io::ErrorKind),
    Panicked,
}

/// Cumulative counters, not a wire record. A non-quiescent snapshot can observe fields at
/// different instants; differences of each cell remain valid, but reconciliation waits for drain.
#[derive(Debug, Clone)]
pub struct Snapshot {
    pub offered: [u64; KINDS],
    pub written: [u64; KINDS],
    pub losses: [[u64; LOSSES]; KINDS],
    /// Bytes accepted by Write, including a partial failed line. No durability claim.
    pub output_bytes: u64,
    pub outstanding: u64,
    pub reserved_records: usize,
    pub reserved_bytes: usize,
    pub counter_overflow: bool,
    pub first_failure: Option<Failure>,
    pub quiescent: bool,
    /// Pure handoff completion, not a protocol close or a performance acceptance result.
    pub drained: bool,
    pub clock: Clock,
    /// No minimum is reset independently of a counter. Loss localization stays unknown.
    pub loss_from_ns: Option<u64>,
}

struct Shared {
    limits: Limits,
    clock: Clock,
    // One atomic gate makes closing and active-offer ownership linearizable. An offer either
    // enters before close (and pins drain), or is refused outside this segment's counters.
    gate: AtomicU64,
    records: AtomicUsize,
    bytes: AtomicUsize,
    offered: [AtomicU64; KINDS],
    written: [AtomicU64; KINDS],
    losses: [[AtomicU64; LOSSES]; KINDS],
    output_bytes: AtomicU64,
    overflow: AtomicBool,
    done: AtomicBool,
    failure: Mutex<Option<Failure>>,
}

impl Shared {
    fn count(&self, counter: &AtomicU64, amount: u64) {
        if counter
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |v| v.checked_add(amount))
            .is_err()
        {
            self.overflow.store(true, Ordering::SeqCst);
        }
    }

    fn fail(&self, failure: Failure) {
        self.gate.fetch_or(CLOSED, Ordering::SeqCst);
        self.failure.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert(failure);
    }

    fn snapshot(&self) -> Snapshot {
        // Read quiescence first. Reading it after the counters could falsely label an old,
        // inconsistent collection as final when the last offer completes during this snapshot.
        let quiescent =
            self.gate.load(Ordering::SeqCst) == CLOSED && self.done.load(Ordering::SeqCst);
        let offered = std::array::from_fn(|k| self.offered[k].load(Ordering::SeqCst));
        let written = std::array::from_fn(|k| self.written[k].load(Ordering::SeqCst));
        let losses = std::array::from_fn(|k| {
            std::array::from_fn(|r| self.losses[k][r].load(Ordering::SeqCst))
        });
        let gate = self.gate.load(Ordering::SeqCst);
        let first_failure = *self.failure.lock().unwrap_or_else(|e| e.into_inner());
        let counter_overflow = self.overflow.load(Ordering::SeqCst);
        Snapshot {
            offered,
            written,
            losses,
            output_bytes: self.output_bytes.load(Ordering::SeqCst),
            outstanding: gate & ACTIVE,
            reserved_records: self.records.load(Ordering::SeqCst),
            reserved_bytes: self.bytes.load(Ordering::SeqCst),
            counter_overflow,
            first_failure,
            quiescent,
            drained: quiescent && first_failure.is_none() && !counter_overflow,
            clock: self.clock.clone(),
            loss_from_ns: None,
        }
    }
}

/// Cloneable producer. Reserve is nonwaiting, but standard bounded-channel internals are not
/// promised lock-free or real-time. Payload validation is bounded by line_bytes; no I/O occurs.
#[derive(Clone)]
pub struct Producer {
    tx: SyncSender<Pending>,
    shared: Arc<Shared>,
}

impl Producer {
    pub fn reserve(
        &self,
        kind: Kind,
        class: Class,
        bytes: usize,
    ) -> std::result::Result<Reservation, Refusal> {
        match self.shared.gate.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |v| {
            if v & CLOSED == 0 && v < ACTIVE {
                Some(v + 1)
            } else {
                None
            }
        }) {
            Ok(_) => {}
            Err(v) if v & CLOSED != 0 => return Err(Refusal::Closed),
            Err(_) => {
                self.shared.overflow.store(true, Ordering::SeqCst);
                return Err(Refusal::CounterOverflow);
            }
        }
        self.shared.count(&self.shared.offered[kind as usize], 1);
        let mut permit = Permit {
            shared: self.shared.clone(),
            kind,
            bytes: 0,
            record: false,
            loss: Some(Loss::Abandoned),
        };
        let refusal = if bytes < 2 || bytes > self.shared.limits.line_bytes {
            Some(Loss::InvalidLine)
        } else if !take(&self.shared.records, 1, self.shared.limits.queue_records) {
            Some(Loss::QueueRecords)
        } else {
            permit.record = true;
            if take(&self.shared.bytes, bytes, self.shared.limits.queue_bytes) {
                permit.bytes = bytes;
                None
            } else {
                Some(Loss::QueueBytes)
            }
        };
        if let Some(reason) = refusal {
            permit.loss = Some(reason);
            return Err(Refusal::Lost(reason));
        }
        Ok(Reservation { tx: self.tx.clone(), class, permit })
    }

    /// Convenience for already encoded bounded records. Reserve first when construction costs
    /// matter.
    pub fn offer(&self, kind: Kind, class: Class, line: &[u8]) -> std::result::Result<(), Refusal> {
        self.reserve(kind, class, line.len())?.commit(line)
    }

    /// Owner/observer operation, not a producer hot-path operation. It takes the short failure
    /// state lock, never held across I/O, and performs no clock or filesystem reads.
    pub fn snapshot(&self) -> Snapshot {
        self.shared.snapshot()
    }
}

/// Capacity retained before payload construction. Abandonment is one counted loss.
/// Commit may finish after shutdown closes admission; this reservation still pins drain.
#[must_use]
pub struct Reservation {
    tx: SyncSender<Pending>,
    class: Class,
    permit: Permit,
}

impl Reservation {
    /// Copies exactly the reserved bytes; caller Vec capacity cannot hide retained memory.
    /// Framing only: one nonempty UTF-8 line, final LF, no embedded LF, CR or NUL.
    /// JSON fields, redaction, sequence and clock-domain validation remain caller-owned.
    pub fn commit(mut self, line: &[u8]) -> std::result::Result<(), Refusal> {
        if line.len() != self.permit.bytes ||
            line.last() != Some(&b'\n') ||
            line[..line.len().saturating_sub(1)].iter().any(|b| [b'\n', b'\r', 0].contains(b)) ||
            std::str::from_utf8(line).is_err()
        {
            self.permit.loss = Some(Loss::InvalidLine);
            return Err(Refusal::Lost(Loss::InvalidLine));
        }
        self.permit.loss = Some(Loss::WriterStopped);
        let pending = Pending { line: Box::from(line), class: self.class, permit: self.permit };
        match self.tx.try_send(pending) {
            Ok(()) => Ok(()),
            Err(TrySendError::Full(mut pending)) => {
                pending.permit.loss = Some(Loss::QueueRecords);
                Err(Refusal::Lost(Loss::QueueRecords))
            }
            Err(TrySendError::Disconnected(_)) => Err(Refusal::Lost(Loss::WriterStopped)),
        }
    }
}

struct Permit {
    shared: Arc<Shared>,
    kind: Kind,
    bytes: usize,
    record: bool,
    loss: Option<Loss>,
}

impl Drop for Permit {
    fn drop(&mut self) {
        if let Some(loss) = self.loss {
            self.shared.count(&self.shared.losses[self.kind as usize][loss as usize], 1);
        }
        if self.bytes != 0 {
            self.shared.bytes.fetch_sub(self.bytes, Ordering::SeqCst);
        }
        if self.record {
            self.shared.records.fetch_sub(1, Ordering::SeqCst);
        }
        // Publish all accounting and resource releases before the last active offer disappears.
        self.shared.gate.fetch_sub(1, Ordering::SeqCst);
    }
}

struct Pending {
    line: Box<[u8]>,
    class: Class,
    permit: Permit,
}

fn take(counter: &AtomicUsize, amount: usize, limit: usize) -> bool {
    counter
        .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |v| {
            v.checked_add(amount).filter(|n| *n <= limit)
        })
        .is_ok()
}

/// Owner of the only writer thread. Drop closes admission and **joins without a deadline**.
/// Keep this owner off request and async executor paths. A blocked filesystem cannot be cancelled
/// by a Rust thread: safe service integration needs the external process/deadline owner too.
#[must_use]
pub struct Writer {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

/// A timed-out wait retains the worker and every queued/reserved permit. Drop has Writer's
/// potentially blocking join contract; it is never a detached background thread.
#[must_use]
pub struct PendingShutdown {
    writer: Writer,
}

impl Writer {
    /// The supplied sink is already opened and exclusively owned. No fsync is added.
    /// Limits are validated before spawning; no fallible construction follows thread creation.
    pub fn start<W: Write + Send + 'static>(
        sink: W,
        limits: Limits,
        clock: Clock,
    ) -> io::Result<(Producer, Self)> {
        let limits = limits.validate()?;
        let (tx, rx) = mpsc::sync_channel(limits.queue_records);
        let shared = Arc::new(Shared {
            limits,
            clock,
            gate: AtomicU64::new(0),
            records: AtomicUsize::new(0),
            bytes: AtomicUsize::new(0),
            offered: std::array::from_fn(|_| AtomicU64::new(0)),
            written: std::array::from_fn(|_| AtomicU64::new(0)),
            losses: std::array::from_fn(|_| std::array::from_fn(|_| AtomicU64::new(0))),
            output_bytes: AtomicU64::new(0),
            overflow: AtomicBool::new(false),
            done: AtomicBool::new(false),
            failure: Mutex::new(None),
        });
        let state = shared.clone();
        let thread = thread::Builder::new().name("diagnostic-writer".into()).spawn(move || {
            drain(sink, rx, &state);
            state.done.store(true, Ordering::SeqCst);
        })?;
        Ok((Producer { tx, shared: shared.clone() }, Self { shared, thread: Some(thread) }))
    }

    /// Bound only this caller's wait. Timeout does not cancel Write or transfer ownership away.
    pub fn shutdown_until(
        mut self,
        deadline: Instant,
    ) -> std::result::Result<Snapshot, PendingShutdown> {
        self.shared.gate.fetch_or(CLOSED, Ordering::SeqCst);
        while !self.thread.as_ref().expect("owned writer").is_finished() {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return Err(PendingShutdown { writer: self });
            };
            thread::sleep(remaining.min(POLL));
        }
        self.join();
        Ok(self.shared.snapshot())
    }

    fn join(&mut self) {
        if let Some(thread) = self.thread.take() {
            if thread.join().is_err() {
                self.shared.fail(Failure::Panicked);
            }
            self.shared.done.store(true, Ordering::SeqCst);
        }
    }
}

impl Drop for Writer {
    fn drop(&mut self) {
        self.shared.gate.fetch_or(CLOSED, Ordering::SeqCst);
        self.join();
    }
}

impl PendingShutdown {
    pub fn snapshot(&self) -> Snapshot {
        self.writer.shared.snapshot()
    }
    pub fn wait_until(self, deadline: Instant) -> std::result::Result<Snapshot, Self> {
        self.writer.shutdown_until(deadline)
    }
}

fn drain<W: Write>(mut sink: W, rx: Receiver<Pending>, shared: &Shared) {
    let mut records = [0_u64; 2];
    let mut bytes = [0_u64; 2];
    let mut capped = [None; 2];
    loop {
        match rx.recv_timeout(POLL) {
            Ok(mut pending) => {
                let (i, max_records, max_bytes, cap_records, cap_bytes) = match pending.class {
                    Class::Data => (
                        0,
                        shared.limits.data_records,
                        shared.limits.data_bytes,
                        Loss::DataRecords,
                        Loss::DataBytes,
                    ),
                    Class::Control => (
                        1,
                        shared.limits.control_records,
                        shared.limits.control_bytes,
                        Loss::ControlRecords,
                        Loss::ControlBytes,
                    ),
                };
                let reason = capped[i].or_else(|| {
                    if records[i] >= max_records {
                        Some(cap_records)
                    } else if bytes[i] + pending.line.len() as u64 > max_bytes {
                        Some(cap_bytes)
                    } else {
                        None
                    }
                });
                if let Some(reason) = reason {
                    capped[i] = Some(reason);
                    pending.permit.loss = Some(reason);
                    continue;
                }
                let mut offset = 0;
                while offset < pending.line.len() {
                    match sink.write(&pending.line[offset..]) {
                        Ok(n) if n > 0 && n <= pending.line.len() - offset => {
                            offset += n;
                            bytes[i] += n as u64;
                            shared.count(&shared.output_bytes, n as u64);
                        }
                        result => {
                            let kind = match result {
                                Ok(0) => io::ErrorKind::WriteZero,
                                Ok(_) => io::ErrorKind::InvalidData,
                                Err(e) => e.kind(),
                            };
                            pending.permit.loss = Some(Loss::WriteFailure);
                            shared.fail(Failure::Write(kind));
                            // Dropping the receiver discards queued records as WriterStopped;
                            // reservations still held by callers keep explicit ownership/counts.
                            return;
                        }
                    }
                }
                records[i] += 1;
                shared.count(&shared.written[pending.permit.kind as usize], 1);
                pending.permit.loss = None;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if shared.gate.load(Ordering::SeqCst) == CLOSED {
                    break;
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                shared.gate.fetch_or(CLOSED, Ordering::SeqCst);
                break;
            }
        }
    }
    if let Err(error) = sink.flush() {
        shared.fail(Failure::Flush(error.kind()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counter_overflow_is_explicit_and_never_wraps_to_zero() {
        let limits = Limits {
            queue_records: 1,
            queue_bytes: 32,
            line_bytes: 32,
            data_records: 1,
            data_bytes: 32,
            control_records: 1,
            control_bytes: 32,
        };
        let (producer, writer) = Writer::start(io::sink(), limits, Clock::new()).unwrap();
        producer.shared.offered[Kind::Sample as usize].store(u64::MAX, Ordering::SeqCst);
        assert!(matches!(
            producer.reserve(Kind::Sample, Class::Data, 0),
            Err(Refusal::Lost(Loss::InvalidLine))
        ));
        let result = match writer.shutdown_until(Instant::now() + Duration::from_secs(2)) {
            Ok(result) => result,
            Err(_) => panic!("unblocked writer failed to join"),
        };
        assert!(result.counter_overflow && result.quiescent && !result.drained);
        assert_eq!(result.offered[Kind::Sample as usize], u64::MAX);
        assert_eq!(result.losses[Kind::Sample as usize][Loss::InvalidLine as usize], 1);
    }
}
