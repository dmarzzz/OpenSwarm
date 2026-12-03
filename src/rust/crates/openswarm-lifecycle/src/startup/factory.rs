//! Private factory preparation diagnostics. No paths, digests, errors or guest data enter records.
//!
//! One fixed-size aggregate travels with the blocking worker and is offered once, including on
//! drop. The caller-owned retention writer receives it through a separate one-slot queue. Missing
//! return or publication is not success. Disabled callers construct no profile and read no clock.

use super::{increment, Counters, Counts};
use openswarm_sandbox::startup::Interval;
use std::{
    sync::{
        atomic::Ordering,
        mpsc::{self, Receiver, SyncSender, TryRecvError, TrySendError},
        Arc,
    },
    time::{Duration, Instant},
};

pub(crate) const CLASSES: [Class; 4] = [Class::Tool, Class::Kernel, Class::Rootfs, Class::Bundle];
pub(crate) const MODES: [Mode; 2] = [Mode::Fresh, Mode::Reused];
pub(crate) const OPERATIONS: [Operation; 6] = [
    Operation::Copy,
    Operation::SyncBeforeMode,
    Operation::SetMode,
    Operation::SyncAfterMode,
    Operation::Verify,
    Operation::DirectorySync,
];

#[derive(Clone, Copy, Debug)]
#[repr(usize)]
pub(crate) enum Class {
    Tool,
    Kernel,
    Rootfs,
    Bundle,
}

#[derive(Clone, Copy, Debug)]
#[repr(usize)]
pub(crate) enum Mode {
    Fresh,
    Reused,
}

#[derive(Clone, Copy, Debug)]
#[repr(usize)]
pub(crate) enum Operation {
    Copy,
    SyncBeforeMode,
    SetMode,
    SyncAfterMode,
    Verify,
    DirectorySync,
}

#[derive(Clone)]
pub(crate) struct Sender {
    sender: SyncSender<Summary>,
    counts: Arc<Counts>,
}

pub(crate) struct Records {
    receiver: Receiver<Summary>,
    counts: Arc<Counts>,
}

pub(crate) fn channel() -> (Sender, Records) {
    let (sender, receiver) = mpsc::sync_channel(1);
    let counts = Arc::new(Counts::default());
    (Sender { sender, counts: counts.clone() }, Records { receiver, counts })
}

impl Sender {
    pub(crate) fn profile(&self, origin: Instant) -> Profile {
        Profile::new(self.clone(), origin, Instant::now())
    }

    fn offer(&self, summary: Summary) {
        increment(&self.counts.offered);
        // Publish the accepted count before the queue makes this record visible. Roll it back
        // on refusal; the sole writer can snapshot counters immediately after receiving.
        increment(&self.counts.queued);
        match self.sender.try_send(summary) {
            Ok(()) => {}
            Err(error) => {
                self.counts.queued.fetch_sub(1, Ordering::Relaxed);
                match error {
                    TrySendError::Full(_) => increment(&self.counts.full),
                    TrySendError::Disconnected(_) => increment(&self.counts.disconnected),
                }
            }
        }
    }
}

impl Records {
    pub(crate) fn try_recv(&self) -> Result<Summary, TryRecvError> {
        self.receiver.try_recv()
    }

    pub(crate) fn counters(&self) -> Counters {
        self.counts.snapshot()
    }
}

/// Local ownership avoids locks or a queue operation around each filesystem call. An unwinding
/// worker offers incomplete coverage; an aborted process may offer nothing. Returning this value
/// through the JoinHandle also distinguishes a worker result from the async caller receiving it.
pub(crate) struct Profile {
    sender: Sender,
    origin: Instant,
    queued: Instant,
    entered: Option<Instant>,
    finished: Option<Instant>,
    end: Option<Instant>,
    summary: Summary,
}

impl Profile {
    fn new(sender: Sender, origin: Instant, queued: Instant) -> Self {
        Self {
            sender,
            origin,
            queued,
            entered: None,
            finished: None,
            end: None,
            summary: Summary::default(),
        }
    }

    pub(crate) fn enter(&mut self) {
        self.enter_at(Instant::now());
    }

    fn enter_at(&mut self, now: Instant) {
        self.entered = Some(now);
        self.summary.dispatch = Some(self.interval(self.queued, now, true));
    }

    pub(crate) fn finish(&mut self, success: bool) {
        self.finish_at(Instant::now(), success);
    }

    fn finish_at(&mut self, now: Instant, success: bool) {
        self.finished = Some(now);
        self.summary.worker_success = Some(success);
        self.summary.worker = self.entered.map(|start| self.interval(start, now, success));
    }

    pub(crate) fn returned(&mut self) {
        self.returned_at(Instant::now());
    }

    fn returned_at(&mut self, now: Instant) {
        self.end = Some(now);
        self.summary.returned = true;
        self.summary.return_to_async = self.finished.map(|start| self.interval(start, now, true));
    }

    fn interval(&self, start: Instant, end: Instant, complete: bool) -> Interval {
        Interval {
            offset: start.saturating_duration_since(self.origin),
            elapsed: end.saturating_duration_since(start),
            complete,
        }
    }

    fn snapshot(&self, now: Instant) -> Summary {
        let mut summary = self.summary;
        if summary.dispatch.is_none() {
            summary.dispatch = Some(self.interval(self.queued, now, false));
        }
        if summary.worker.is_none() {
            summary.worker = self.entered.map(|start| self.interval(start, now, false));
        }
        summary.enclosing = Some(self.interval(
            self.queued,
            now,
            summary.worker_success == Some(true) && summary.returned,
        ));
        summary
    }
}

impl Drop for Profile {
    fn drop(&mut self) {
        self.sender.offer(self.snapshot(self.end.unwrap_or_else(Instant::now)));
    }
}

#[derive(Clone, Copy, Default)]
pub(crate) struct Summary {
    pub(crate) dispatch: Option<Interval>,
    pub(crate) worker: Option<Interval>,
    pub(crate) return_to_async: Option<Interval>,
    pub(crate) enclosing: Option<Interval>,
    pub(crate) worker_success: Option<bool>,
    pub(crate) returned: bool,
    pub(crate) overflow: bool,
    pub(crate) classes: [[Aggregate; 2]; 4],
}

#[derive(Clone, Copy, Default)]
pub(crate) struct Aggregate {
    pub(crate) attempted: u64,
    pub(crate) completed: u64,
    /// Existing copy result, or length from the existing retained-file metadata check. Bytes
    /// observed before a later failure remain counted; only completed proves stage success.
    pub(crate) bytes: u64,
    pub(crate) elapsed_ns: u64,
    pub(crate) operations: [Total; 6],
}

#[derive(Clone, Copy, Default)]
pub(crate) struct Total {
    pub(crate) calls: u64,
    pub(crate) completed: u64,
    pub(crate) elapsed_ns: u64,
}

/// Scope begins after source validation and the existing sealed-cache existence lookup. Its
/// elapsed time contains its operation totals, target open/checks and diagnostic overhead.
/// Worker time also contains source validation, cache lookup, provider setup and admission.
pub(crate) struct Artifact<'a> {
    observed: Option<ObservedArtifact<'a>>,
}

struct ObservedArtifact<'a> {
    aggregate: &'a mut Aggregate,
    overflow: &'a mut bool,
    start: Instant,
    complete: bool,
}

impl<'a> Artifact<'a> {
    pub(crate) fn new(profile: Option<&'a mut Profile>, class: Class, mode: Mode) -> Self {
        let observed = profile.map(|profile| {
            let aggregate = &mut profile.summary.classes[class as usize][mode as usize];
            add(&mut aggregate.attempted, 1, &mut profile.summary.overflow);
            ObservedArtifact {
                aggregate,
                overflow: &mut profile.summary.overflow,
                start: Instant::now(),
                complete: false,
            }
        });
        Self { observed }
    }

    pub(crate) fn bytes(&mut self, bytes: u64) {
        if let Some(observed) = &mut self.observed {
            add(&mut observed.aggregate.bytes, bytes, observed.overflow);
        }
    }

    pub(crate) fn operation(&mut self, operation: Operation) -> Option<Timing<'_>> {
        self.observed.as_mut().map(|observed| {
            let total = &mut observed.aggregate.operations[operation as usize];
            add(&mut total.calls, 1, observed.overflow);
            Timing { total, overflow: observed.overflow, start: Instant::now(), complete: false }
        })
    }

    pub(crate) fn complete(&mut self) {
        if let Some(observed) = &mut self.observed {
            observed.complete = true;
        }
    }
}

impl Drop for Artifact<'_> {
    fn drop(&mut self) {
        if let Some(observed) = &mut self.observed {
            elapsed(
                &mut observed.aggregate.elapsed_ns,
                observed.start.elapsed(),
                observed.overflow,
            );
            if observed.complete {
                add(&mut observed.aggregate.completed, 1, observed.overflow);
            }
        }
    }
}

pub(crate) struct Timing<'a> {
    total: &'a mut Total,
    overflow: &'a mut bool,
    start: Instant,
    complete: bool,
}

/// Consume the entire optional guard before the next mutable borrow, including its None case.
pub(crate) fn complete_operation(timing: Option<Timing<'_>>) {
    if let Some(timing) = timing {
        timing.complete();
    }
}

impl Timing<'_> {
    pub(crate) fn complete(mut self) {
        self.complete = true;
    }
}

impl Drop for Timing<'_> {
    fn drop(&mut self) {
        elapsed(&mut self.total.elapsed_ns, self.start.elapsed(), self.overflow);
        if self.complete {
            add(&mut self.total.completed, 1, self.overflow);
        }
    }
}

fn elapsed(total: &mut u64, duration: Duration, overflow: &mut bool) {
    let value = u64::try_from(duration.as_nanos()).unwrap_or_else(|_| {
        *overflow = true;
        u64::MAX
    });
    add(total, value, overflow);
}

fn add(total: &mut u64, value: u64, overflow: &mut bool) {
    *total = total.checked_add(value).unwrap_or_else(|| {
        *overflow = true;
        u64::MAX
    });
}

#[cfg(test)]
mod tests;
