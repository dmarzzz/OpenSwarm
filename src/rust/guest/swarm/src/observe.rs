//! Optional caller-local Echo timings. No native enablement, wire format, file or worker.
//!
//! Every record is fixed-size and contains no prompt, response body or arbitrary error string.
//! `Instant` offsets share only this individual call's origin; they are not A14 CLOCK_MONOTONIC
//! timestamps or evidence of host phase. The caller must bind a queue to a real guest/episode
//! incarnation externally. Guest coordinates and response echoes do not authenticate identity.

use crate::http::{self, Progress};
use openswarm_proto::benchmark_decision::EchoProfileError;
use std::{
    fmt,
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc::{self, Receiver, SyncSender, TryRecvError, TrySendError},
        Arc,
    },
    time::{Duration, Instant},
};

pub use crate::http::{Mark, Phase, Timing};

/// One bounded terminal queue; clones can observe the concurrent wait and action callers.
/// No thread, callback, socket or additional body buffer is installed.
#[derive(Clone)]
pub struct CallerObserver {
    sender: SyncSender<Observation>,
    counts: Arc<Counts>,
}

impl CallerObserver {
    /// Allocate 1..=4096 fixed-size queued records. In-flight observations are fixed-size stack
    /// values on the already-running callers, not queue reservations or new tasks.
    pub fn channel(capacity: usize) -> Result<(Self, Observations), CapacityError> {
        if !(1..=4096).contains(&capacity) {
            return Err(CapacityError);
        }
        let (sender, receiver) = mpsc::sync_channel(capacity);
        let counts = Arc::new(Counts::default());
        Ok((Self { sender, counts: counts.clone() }, Observations { receiver, counts }))
    }

    pub(crate) fn begin(&self, coordinates: Coordinates, operation: Operation) -> CallTiming {
        let started = Instant::now();
        CallTiming(Some(Active {
            sender: self.sender.clone(),
            counts: self.counts.clone(),
            started,
            progress: Progress::new(started),
            record: Observation {
                coordinates,
                operation,
                request: RequestEcho::Unavailable,
                status: None,
                http: Timing::default(),
                validation_completed: None,
                elapsed: Duration::ZERO,
                outcome: Outcome::Abandoned,
            },
        }))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CapacityError;

impl fmt::Display for CapacityError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("caller observation capacity must be 1..=4096")
    }
}

impl std::error::Error for CapacityError {}

/// Caller-owned receiver. Queue acceptance does not prove receipt, retention or complete capture.
pub struct Observations {
    receiver: Receiver<Observation>,
    counts: Arc<Counts>,
}

impl Observations {
    pub fn try_recv(&self) -> Result<Observation, TryRecvError> {
        self.receiver.try_recv()
    }

    /// Counters saturate. Stop and join producers before reconciling separate atomic cells.
    pub fn counters(&self) -> Counters {
        self.counts.snapshot()
    }

    /// Keep loss accounting even after the receiver is dropped.
    pub fn accounting(&self) -> Accounting {
        Accounting(self.counts.clone())
    }
}

#[derive(Clone)]
pub struct Accounting(Arc<Counts>);

impl Accounting {
    pub fn counters(&self) -> Counters {
        self.0.snapshot()
    }
}

/// Terminal offers only. Stuck calls, abort, SIGKILL and process death have no terminal offer.
/// An empty receiver never proves that every initiated request was observed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Counters {
    pub offered: u64,
    pub queued: u64,
    pub full: u64,
    pub disconnected: u64,
    /// Function left without a classification (including unwinding). Subset of offered, not loss.
    pub abandoned: u64,
}

/// Workload labels, not authenticated identity or proof of work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Coordinates {
    pub agent: u32,
    pub episode: u32,
    pub decision: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Operation {
    Model { retry: u32 },
    Ping { item: u32 },
    Message,
    View,
    Wait,
}

/// Exact canonical benchmark request echo represented without arbitrary retained text.
/// `agent-{agent}-{ordinal}` is the existing edge spelling. Namespace is deliberately absent;
/// joining to a host requires the separately trusted VM/participant binding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestEcho {
    Unavailable,
    Canonical { agent: u32, ordinal: u64 },
}

impl RequestEcho {
    fn from_response(value: Option<&str>, expected_agent: u32) -> Self {
        let Some(value) = value.filter(|value| value.len() <= 30) else {
            return Self::Unavailable;
        };
        let Some((agent, ordinal)) = value.strip_prefix("agent-").and_then(|s| s.split_once('-'))
        else {
            return Self::Unavailable;
        };
        let canonical =
            |s: &str| !s.is_empty() && !s.starts_with('0') && s.bytes().all(|b| b.is_ascii_digit());
        if !canonical(agent) || !canonical(ordinal) {
            return Self::Unavailable;
        }
        let (Ok(agent), Ok(ordinal)) = (agent.parse::<u32>(), ordinal.parse::<u64>()) else {
            return Self::Unavailable;
        };
        if !(1..=100).contains(&agent) || agent != expected_agent {
            return Self::Unavailable;
        }
        Self::Canonical { agent, ordinal }
    }
}

/// Caller semantic result, separate from authoritative host work/replay acceptance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Validated,
    Transport,
    Model(EchoProfileError),
    WorldRefused(u16),
    WorldJson,
    WorldAcknowledgment,
    /// Unwind or a caller path that did not reach a semantic classification.
    Abandoned,
}

/// Private call-local elapsed observations. This does not include stdout consumption by another
/// process. Message pacing before its request is outside that call. A concurrent wait's interval
/// can include the fixed action lead, action execution and main-thread join before validation.
/// Delayed socket EOF is inside the interval. `http.at(Mark::Returned)` separates HTTP result
/// availability from `validation_completed`; that gap is caller consumption, not server time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Observation {
    pub coordinates: Coordinates,
    pub operation: Operation,
    pub request: RequestEcho,
    pub status: Option<u16>,
    pub http: Timing,
    /// After model decoding or the world operation's semantic checks, including rejection.
    /// Missing for transport failure or abandonment.
    pub validation_completed: Option<Duration>,
    pub elapsed: Duration,
    pub outcome: Outcome,
}

#[derive(Default)]
struct Counts {
    offered: AtomicU64,
    queued: AtomicU64,
    full: AtomicU64,
    disconnected: AtomicU64,
    abandoned: AtomicU64,
}

impl Counts {
    fn snapshot(&self) -> Counters {
        Counters {
            offered: self.offered.load(Ordering::Relaxed),
            queued: self.queued.load(Ordering::Relaxed),
            full: self.full.load(Ordering::Relaxed),
            disconnected: self.disconnected.load(Ordering::Relaxed),
            abandoned: self.abandoned.load(Ordering::Relaxed),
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
    progress: Progress,
    record: Observation,
}

impl CallTiming {
    pub(crate) fn progress(&mut self) -> Option<&mut Progress> {
        self.0.as_mut().map(|a| &mut a.progress)
    }

    pub(crate) fn response(&mut self, response: &http::Resp) {
        if let Some(a) = &mut self.0 {
            a.record.status = Some(response.status);
            a.record.request =
                RequestEcho::from_response(response.req.as_deref(), a.record.coordinates.agent);
        }
    }

    pub(crate) fn finish(&mut self, outcome: Outcome) {
        if let Some(a) = &mut self.0 {
            a.record.elapsed = a.started.elapsed();
            if outcome != Outcome::Transport {
                a.record.validation_completed = Some(a.record.elapsed);
            }
            a.record.outcome = outcome;
        }
    }
}

impl Drop for CallTiming {
    fn drop(&mut self) {
        let Some(mut a) = self.0.take() else { return };
        a.record.http = a.progress.record;
        if std::thread::panicking() || a.record.outcome == Outcome::Abandoned {
            a.record.outcome = Outcome::Abandoned;
            a.record.validation_completed = None;
            a.record.elapsed = a.started.elapsed();
            increment(&a.counts.abandoned);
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        panic::{catch_unwind, AssertUnwindSafe},
        thread,
    };

    const COORDINATES: Coordinates = Coordinates { agent: 1, episode: 3, decision: 10 };

    #[test]
    fn canonical_request_projection_never_retains_arbitrary_echo_text() {
        for (value, agent, expected) in [
            (Some("agent-1-1"), 1, RequestEcho::Canonical { agent: 1, ordinal: 1 }),
            (
                Some("agent-100-18446744073709551615"),
                100,
                RequestEcho::Canonical { agent: 100, ordinal: u64::MAX },
            ),
            (None, 1, RequestEcho::Unavailable),
            (Some("agent-1-0"), 1, RequestEcho::Unavailable),
            (Some("agent-01-2"), 1, RequestEcho::Unavailable),
            (Some("agent-1-02"), 1, RequestEcho::Unavailable),
            (Some("agent-1-18446744073709551616"), 1, RequestEcho::Unavailable),
            (Some("agent-101-1"), 101, RequestEcho::Unavailable),
            (Some("agent-2-1"), 1, RequestEcho::Unavailable),
            (Some("local/agent-1-1"), 1, RequestEcho::Unavailable),
            (Some("agent-1-1\nsecret"), 1, RequestEcho::Unavailable),
            (Some("agent-1-1-other"), 1, RequestEcho::Unavailable),
        ] {
            assert_eq!(RequestEcho::from_response(value, agent), expected);
            if let RequestEcho::Canonical { agent, ordinal } = expected {
                assert_eq!(value, Some(format!("agent-{agent}-{ordinal}").as_str()));
            }
        }
    }

    #[test]
    fn full_and_disconnected_queues_account_for_every_terminal_without_waiting() {
        assert!(matches!(CallerObserver::channel(0), Err(CapacityError)));
        assert!(matches!(CallerObserver::channel(4097), Err(CapacityError)));
        let (observer, receiver) = CallerObserver::channel(1).unwrap();
        let accounting = receiver.accounting();
        thread::scope(|scope| {
            for _ in 0..8 {
                let observer = &observer;
                scope.spawn(move || {
                    for _ in 0..100 {
                        let mut timing = observer.begin(COORDINATES, Operation::View);
                        timing.finish(Outcome::Validated);
                    }
                });
            }
        });
        assert_eq!(
            receiver.counters(),
            Counters { offered: 800, queued: 1, full: 799, ..Counters::default() }
        );
        assert_eq!(receiver.try_recv().unwrap().outcome, Outcome::Validated);
        drop(receiver);
        let mut timing = observer.begin(COORDINATES, Operation::Wait);
        timing.finish(Outcome::Transport);
        drop(timing);
        assert_eq!(
            accounting.counters(),
            Counters { offered: 801, queued: 1, full: 799, disconnected: 1, abandoned: 0 }
        );
    }

    #[test]
    fn unfinished_and_unwound_calls_are_abandoned_not_completed() {
        let (observer, receiver) = CallerObserver::channel(2).unwrap();
        drop(observer.begin(COORDINATES, Operation::View));
        assert!(catch_unwind(AssertUnwindSafe(|| {
            let mut timing = observer.begin(COORDINATES, Operation::Ping { item: 1 });
            timing.finish(Outcome::Validated);
            panic!("fixture unwind");
        }))
        .is_err());
        for _ in 0..2 {
            let record = receiver.try_recv().unwrap();
            assert_eq!(record.outcome, Outcome::Abandoned);
            assert_eq!(record.validation_completed, None);
        }
        assert_eq!(
            receiver.counters(),
            Counters { offered: 2, queued: 2, abandoned: 2, ..Counters::default() }
        );
    }

    #[test]
    fn counters_saturate_without_wrapping_into_plausible_complete_counts() {
        let counts = Counts::default();
        counts.offered.store(u64::MAX, Ordering::Relaxed);
        increment(&counts.offered);
        assert_eq!(counts.snapshot().offered, u64::MAX);
    }

    #[test]
    fn response_projection_leaves_arbitrary_body_and_id_out_of_record() {
        let (observer, receiver) = CallerObserver::channel(1).unwrap();
        let mut timing = observer.begin(COORDINATES, Operation::Model { retry: 2 });
        timing.response(&http::Resp {
            status: 200,
            body: b"secret-prompt-response".to_vec(),
            req: Some("untrusted-id-secret".into()),
        });
        timing.finish(Outcome::Validated);
        drop(timing);
        let record = receiver.try_recv().unwrap();
        assert_eq!(record.request, RequestEcho::Unavailable);
        assert_eq!(record.status, Some(200));
        assert_eq!(record.validation_completed, Some(record.elapsed));
        assert!(!format!("{record:?}").contains("secret"));
        assert!(std::mem::size_of::<Observation>() <= 512, "fixed-size terminal record");
    }
}
