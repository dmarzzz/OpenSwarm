//! Optional trusted Echo observations at the gateway's actual request/reply boundary.
//!
//! This is a typed in-memory handoff, not an A14 schema, diagnostic file or acceptance verdict.
//! Ordinary [`crate::Gateway::open`] does not enable it. A caller supplies independently pinned
//! model/namespace/cohort/descriptor settings and owns the receiver on a blocking worker. No
//! callback, filesystem write, response decode or blocking send runs on a gateway request task.
//! One reserved slot covers the in-flight raw reply, queued job and off-executor decode. A full
//! or disconnected channel loses observations explicitly; it never changes request behavior.
//!
//! This observes the gateway boundary, not guest receipt, episode completion or network billing.
//! Enablement, descriptor/binary provenance, joined consumer shutdown and durable diagnostic
//! retention remain caller-owned integration work. No CLI/config/native adapter enables it yet.
//! A post-policy match cannot prove the guest originally requested a setting the gateway rewrote.

use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    mpsc::{self, Receiver, SyncSender, TryRecvError},
    Arc,
};

use openswarm_proto::{
    benchmark_decision::{
        self, EchoProfileObservation, Error, Input, Observed, Pins, ProfileVerdict,
    },
    benchmark_recipe,
};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::usage::Api;

/// Maximum capture slots. Each can retain at most one 1 MiB raw response.
pub const MAX_SLOTS: usize = 64;

/// Invalid caller settings; contains no supplied strings or body data.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum CaptureError {
    #[error("capture capacity outside 1..=64")]
    Capacity,
    #[error("capture model, namespace, cohort or descriptor pin invalid")]
    Pin,
}

/// Identity extracted from canonical request metadata only after authenticated agent matching.
/// This remains a claim in the request, not proof of an episode or work completion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Coordinates {
    pub agent: u32,
    pub episode: u32,
    pub decision: u32,
    pub retry: u32,
}

/// Complete post-policy request comparison. A match says nothing about pre-policy guest bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestObservation {
    Unavailable,
    Mismatch,
    Match(Coordinates),
}

/// The actual pre-dispatch gateway boundary that refused an authenticated request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefusalStage {
    Body,
    Capacity,
    Prepare,
    Model,
    Policy,
    Media,
    Admission,
}

/// Terminal source outcome, independent of ledger settlement and profile agreement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Refused(RefusalStage),
    ConnectFailure,
    HeadFailure,
    HeadTimeout,
    Cancelled,
    Mock,
    Response { complete: bool, sse: bool, overflow: bool },
}

/// Bounded terminal observation. No prompt, response text, provider key or arbitrary error
/// survives. The authenticated names have the gateway's 128-byte bound. No timestamp/domain is
/// invented.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Observation {
    pub agent: String,
    pub request: String,
    pub route: Api,
    /// The actual ledger admission observed by this task. None is not proof of no admission
    /// if cancellation interrupted the admission acknowledgment.
    pub call: Option<u64>,
    pub status: Option<u16>,
    pub request_comparison: RequestObservation,
    /// Agreement of the actual post-policy model field with the independent requested pin.
    pub requested_model_matches: Observed<bool>,
    pub outcome: Outcome,
    /// The actual settlement acknowledgment, not independent ledger reconciliation or guest
    /// delivery. Missing stays unknown if the request task ended before that acknowledgment.
    pub settlement_journaled: Option<bool>,
    pub profile: EchoProfileObservation,
}

/// Cumulative counters are independently acquired, not an atomic coverage interval. Saturation
/// at `u64::MAX`, any loss, or a nonempty pipeline makes completeness unavailable to the consumer.
/// Zero occupied slots is not quiescence while producers can begin. Final reconciliation requires
/// the caller to stop and join all gateway producers before draining and reading these counters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Counters {
    pub offered: u64,
    pub reserved: u64,
    pub queued: u64,
    pub decoded: u64,
    pub capacity_lost: u64,
    pub disconnected_lost: u64,
    /// Reserved jobs dropped before decode, including queued jobs on receiver drop. This can
    /// overlap disconnected_lost; counters are stages, not disjoint loss categories.
    pub abandoned_jobs: u64,
    pub receiver_closed: bool,
    pub occupied_slots: usize,
}

#[derive(Default)]
struct Counts {
    offered: AtomicU64,
    reserved: AtomicU64,
    queued: AtomicU64,
    decoded: AtomicU64,
    capacity_lost: AtomicU64,
    disconnected_lost: AtomicU64,
    abandoned_jobs: AtomicU64,
    receiver_closed: AtomicBool,
}

fn increment(counter: &AtomicU64) {
    let _ =
        counter.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| Some(n.saturating_add(1)));
}

struct Pinned {
    model: String,
    namespace: String,
    agents: u32,
}

/// Cloneable request-side producer. Clone does not create a receiver or worker.
#[derive(Clone)]
pub struct Capture {
    pins: Arc<Pinned>,
    tx: SyncSender<Job>,
    slots: Arc<Semaphore>,
    capacity: usize,
    counts: Arc<Counts>,
}

/// Caller-owned consumer. `try_next` performs bounded raw parsing and must run off request/async
/// executor threads. Drop disconnects and releases queued buffers; active request slots remain
/// owned by their guards until completion/cancellation. No worker thread is silently detached.
pub struct CaptureReceiver {
    rx: Receiver<Job>,
    counts: Arc<Counts>,
}

impl Drop for CaptureReceiver {
    fn drop(&mut self) {
        self.counts.receiver_closed.store(true, Ordering::Release);
    }
}

impl Capture {
    /// Pin SHA-256 of `serde_json::to_vec(benchmark_recipe::descriptor())`: canonical JSON
    /// without the newline printed by `swarm benchmark --describe`. Its raw stdout file hash is
    /// therefore different. The caller
    /// still must bind this descriptor to the deployed guest binary/argv and registered cohort.
    /// Capacity bounds retained raw buffers to `capacity * MAX_RESPONSE_BYTES`. Metadata, the
    /// bounded expected request construction and bounded decoder JSON working set are additional.
    pub fn channel(
        model: &str,
        namespace: &str,
        agents: u32,
        descriptor_sha256: [u8; 32],
        capacity: usize,
    ) -> Result<(Self, CaptureReceiver), CaptureError> {
        if !(1..=MAX_SLOTS).contains(&capacity) {
            return Err(CaptureError::Capacity);
        }
        let descriptor = serde_json::to_vec(&benchmark_recipe::descriptor()).expect("JSON value");
        if model.is_empty() ||
            model.len() > 128 ||
            model.chars().any(char::is_control) ||
            namespace.is_empty() ||
            namespace.len() > 64 ||
            !namespace.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)) ||
            !(2..=100).contains(&agents) ||
            descriptor_sha256 != <[u8; 32]>::from(Sha256::digest(descriptor))
        {
            return Err(CaptureError::Pin);
        }
        let (tx, rx) = mpsc::sync_channel(capacity);
        let counts = Arc::new(Counts::default());
        Ok((
            Self {
                pins: Arc::new(Pinned { model: model.into(), namespace: namespace.into(), agents }),
                tx,
                slots: Arc::new(Semaphore::new(capacity)),
                capacity,
                counts: counts.clone(),
            },
            CaptureReceiver { rx, counts },
        ))
    }

    pub fn counters(&self) -> Counters {
        let c = &self.counts;
        Counters {
            offered: c.offered.load(Ordering::Relaxed),
            reserved: c.reserved.load(Ordering::Relaxed),
            queued: c.queued.load(Ordering::Relaxed),
            decoded: c.decoded.load(Ordering::Relaxed),
            capacity_lost: c.capacity_lost.load(Ordering::Relaxed),
            disconnected_lost: c.disconnected_lost.load(Ordering::Relaxed),
            abandoned_jobs: c.abandoned_jobs.load(Ordering::Relaxed),
            receiver_closed: c.receiver_closed.load(Ordering::Acquire),
            occupied_slots: self.capacity - self.slots.available_permits(),
        }
    }

    pub(crate) fn begin(&self, agent: &str, request: &str, route: Api) -> Option<Guard> {
        increment(&self.counts.offered);
        if self.counts.receiver_closed.load(Ordering::Acquire) {
            increment(&self.counts.disconnected_lost);
            return None;
        }
        let Ok(slot) = self.slots.clone().try_acquire_owned() else {
            increment(&self.counts.capacity_lost);
            return None;
        };
        increment(&self.counts.reserved);
        Some(Guard {
            producer: self.clone(),
            job: Some(Job {
                pins: self.pins.clone(),
                counts: self.counts.clone(),
                decoded: false,
                _slot: slot,
                observation: Observation {
                    agent: agent.into(),
                    request: request.into(),
                    route,
                    call: None,
                    status: None,
                    request_comparison: RequestObservation::Unavailable,
                    requested_model_matches: Observed::Unavailable,
                    outcome: Outcome::Cancelled,
                    settlement_journaled: None,
                    profile: unavailable(Error::Transport),
                },
                bytes: Vec::new(),
                overflow: false,
                sse: false,
            }),
        })
    }
}

impl CaptureReceiver {
    /// Decode one queued terminal job on the caller's owned blocking worker. The slot stays held
    /// until all parsing is done. Empty/disconnected is explicit; no hidden wait or spawned task.
    pub fn try_next(&self) -> Result<Observation, TryRecvError> {
        let mut job = self.rx.try_recv()?;
        job.observation.profile = match job.observation.outcome {
            Outcome::Mock => unavailable(Error::Configuration),
            Outcome::Refused(_) => unavailable(Error::NoBody),
            _ if job.observation.requested_model_matches == Observed::Value(false) => {
                unavailable(Error::Model)
            }
            Outcome::Response { complete: false, .. } => unavailable(Error::Transport),
            Outcome::Response { .. }
                if !job.observation.status.is_some_and(|status| (200..300).contains(&status)) =>
            {
                unavailable(Error::Refused)
            }
            Outcome::Response { overflow: true, .. } => unavailable(Error::Size),
            Outcome::Response { sse: true, .. } => unavailable(Error::Configuration),
            Outcome::Response { complete: true, .. } if job.observation.route == Api::Responses => {
                benchmark_decision::observe_echo_profile(
                    Input::Complete {
                        status: job.observation.status.expect("response has a status"),
                        body: &job.bytes,
                    },
                    &job.pins.model,
                    &Pins {
                        requested_model: &job.pins.model,
                        served_model: &job.pins.model,
                        max_decision_bytes: benchmark_decision::MAX_DECISION_BYTES,
                    },
                )
            }
            Outcome::Response { .. } => unavailable(Error::Configuration),
            _ => unavailable(Error::Transport),
        };
        job.decoded = true;
        increment(&self.counts.decoded);
        Ok(job.observation.clone())
    }
}

fn unavailable(error: Error) -> EchoProfileObservation {
    EchoProfileObservation {
        verdict: ProfileVerdict::Unavailable(error),
        served_tier: Observed::Unavailable,
        reasoning_tokens: Observed::Unavailable,
        effort_echo: Observed::Unavailable,
    }
}

// No Debug: a pending job contains raw upstream content. It is never serialized.
struct Job {
    pins: Arc<Pinned>,
    counts: Arc<Counts>,
    decoded: bool,
    _slot: OwnedSemaphorePermit,
    observation: Observation,
    bytes: Vec<u8>,
    overflow: bool,
    sse: bool,
}

impl Drop for Job {
    fn drop(&mut self) {
        if !self.decoded {
            increment(&self.counts.abandoned_jobs);
        }
    }
}

pub(crate) struct Guard {
    producer: Capture,
    job: Option<Job>,
}

impl Guard {
    fn job(&mut self) -> &mut Job {
        self.job.as_mut().expect("guard owns its terminal job")
    }

    pub(crate) fn compare(&mut self, body: &Map<String, Value>) {
        let job = self.job();
        job.observation.requested_model_matches =
            Observed::Value(body.get("model").and_then(Value::as_str) == Some(&job.pins.model));
        job.observation.request_comparison =
            compare(&job.pins, &job.observation.agent, job.observation.route, body);
    }
    pub(crate) fn refused(&mut self, stage: RefusalStage, status: u16) {
        self.job().observation.outcome = Outcome::Refused(stage);
        self.job().observation.status = Some(status);
    }
    pub(crate) fn admitted(&mut self, call: u64) {
        self.job().observation.call = Some(call);
    }
    pub(crate) fn ended(&mut self, outcome: Outcome, status: u16) {
        self.job().observation.outcome = outcome;
        self.job().observation.status = Some(status);
    }
    pub(crate) fn head(&mut self, status: u16, sse: bool) {
        self.job().observation.status = Some(status);
        self.job().sse = sse;
    }
    pub(crate) fn feed(&mut self, bytes: &[u8]) {
        let job = self.job();
        if job.overflow {
            return;
        }
        if bytes.len() > benchmark_decision::MAX_RESPONSE_BYTES - job.bytes.len() {
            job.overflow = true;
            job.bytes.clear();
            return;
        }
        if job.bytes.capacity() == 0 && !bytes.is_empty() {
            // A slot was reserved before any raw buffer allocation; exact fixed capacity avoids
            // Vec growth overshooting the documented per-slot byte bound.
            job.bytes = Vec::with_capacity(benchmark_decision::MAX_RESPONSE_BYTES);
        }
        job.bytes.extend_from_slice(bytes);
    }
    pub(crate) fn response_end(&mut self, complete: bool) {
        let job = self.job();
        job.observation.outcome =
            Outcome::Response { complete, sse: job.sse, overflow: job.overflow };
    }
    pub(crate) fn settled(&mut self, journaled: bool) {
        self.job().observation.settlement_journaled = Some(journaled);
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        let Some(job) = self.job.take() else {
            return;
        };
        if self.producer.tx.try_send(job).is_ok() {
            increment(&self.producer.counts.queued);
        } else {
            // A full queue is impossible while every job owns one of its capacity slots;
            // both failures are conservatively a lost terminal, never success.
            increment(&self.producer.counts.disconnected_lost);
        }
    }
}

fn compare(
    pins: &Pinned,
    agent: &str,
    route: Api,
    body: &Map<String, Value>,
) -> RequestObservation {
    let mismatch = RequestObservation::Mismatch;
    if route != Api::Responses {
        return mismatch;
    }
    let Some(short) = agent.strip_prefix(&format!("{}/agent-", pins.namespace)) else {
        return mismatch;
    };
    let Some(a) = number(short, 1, pins.agents) else {
        return mismatch;
    };
    let Some(metadata) = body.get("metadata").and_then(Value::as_object) else {
        return mismatch;
    };
    let field =
        |key, min, max| metadata.get(key).and_then(Value::as_str).and_then(|s| number(s, min, max));
    let (Some(episode), Some(decision), Some(retry)) =
        (field("episode", 1, 3), field("index", 1, 10), field("retry", 0, 11))
    else {
        return mismatch;
    };
    let expected = benchmark_recipe::request(&pins.model, a, episode, decision, retry);
    if expected.as_object() != Some(body) {
        return mismatch;
    }
    RequestObservation::Match(Coordinates { agent: a, episode, decision, retry })
}

fn number(value: &str, min: u32, max: u32) -> Option<u32> {
    value.parse::<u32>().ok().filter(|n| (min..=max).contains(n) && n.to_string() == value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn complete_http_refusal_precedes_overflow_and_received_jobs_release_permits() {
        let pin =
            Sha256::digest(serde_json::to_vec(&benchmark_recipe::descriptor()).unwrap()).into();
        let (capture, receiver) = Capture::channel("model", "local", 2, pin, 1).unwrap();
        let mut guard = capture.begin("local/agent-1", "request", Api::Responses).unwrap();
        let expected = benchmark_recipe::request("model", 1, 1, 1, 0);
        guard.compare(expected.as_object().unwrap());
        guard.head(400, false);
        guard.feed(&vec![b' '; benchmark_decision::MAX_RESPONSE_BYTES + 1]);
        guard.response_end(true);
        drop(guard);
        let observed = receiver.try_next().unwrap();
        assert_eq!(observed.profile.verdict, ProfileVerdict::Unavailable(Error::Refused));
        assert_eq!(
            observed.outcome,
            Outcome::Response { complete: true, sse: false, overflow: true }
        );
        assert_eq!(capture.counters().occupied_slots, 0);
        assert_eq!(capture.counters().abandoned_jobs, 0);
    }
    #[test]
    fn receiver_loss_while_guards_are_owned_releases_all_reserved_jobs() {
        let pin =
            Sha256::digest(serde_json::to_vec(&benchmark_recipe::descriptor()).unwrap()).into();
        let (capture, receiver) = Capture::channel("model", "local", 2, pin, 4).unwrap();
        let ready = Arc::new(std::sync::Barrier::new(5));
        let finish = Arc::new(std::sync::Barrier::new(5));
        std::thread::scope(|scope| {
            for _ in 0..4 {
                let (capture, ready, finish) = (capture.clone(), ready.clone(), finish.clone());
                scope.spawn(move || {
                    let guard = capture.begin("local/agent-1", "request", Api::Responses).unwrap();
                    ready.wait();
                    finish.wait();
                    drop(guard);
                });
            }
            ready.wait();
            assert_eq!(capture.counters().occupied_slots, 4);
            drop(receiver);
            assert_eq!(capture.counters().occupied_slots, 4, "in-flight guards retain their slots");
            finish.wait();
        });
        let counts = capture.counters();
        assert_eq!(
            (counts.offered, counts.reserved, counts.abandoned_jobs, counts.disconnected_lost),
            (4, 4, 4, 4)
        );
        assert_eq!((counts.occupied_slots, counts.queued, counts.decoded), (0, 0, 0));
    }
}
