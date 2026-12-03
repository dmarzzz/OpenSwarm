//! Private native-helper diagnostics, outside receipts and lifecycle authority.
//!
//! One caller-owned thread serializes and publishes immutable v1 JSON files under timings/.
//! Producers only offer fixed records to bounded queues. Live checkpoints describe a prefix,
//! not producer shutdown; an exported cohort can be complete before the helper stops. A final
//! checkpoint is attempted only after the caller drops its runtime. Process death, an unbounded
//! kernel write, or storage failure can prevent publication; absence is never success.
//!
//! Each incarnation attempts at most 4096 observation files, 8 preparation files, 256 live
//! checkpoints and one final checkpoint, each at most 16 KiB. Failed publication is not retried
//! under another name. Temporary files are staged outside timings/. No guest data, paths, error
//! text, environment, commands or provider credentials are serialized. The private
//! startup-staging/ directory is separate from receipt staging, so diagnostic write failures
//! cannot create apparent interrupted receipt commits. This is not PERF_DATA.
//!
//! Factory preparation uses its own one-slot channel and at most two additional factory-v1
//! files (summary and publication checkpoint). Its counters never change the startup-v1 budget
//! or delivery claims. Both namespaces share this caller-owned writer and immutable sink.

use super::{factory, Counters, Kind, Observation, Observations, Observer, Stage};
use crate::{config::Config, fs::Directory};
use anyhow::{bail, Result};
use openswarm_sandbox::startup::{Interval, Stage as ProviderStage};
use serde_json::{json, Value};
use std::{
    fs::File,
    io::{Read, Write},
    sync::{
        atomic::{AtomicU64, AtomicU8, Ordering},
        mpsc::{self, Receiver, SyncSender},
        Arc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const QUEUE: usize = 256;
const PREPARATIONS: usize = 8;
const RECORDS: u64 = 4096;
const CHECKPOINTS: u64 = 256;
const FILE_BYTES: usize = 16 * 1024;
const POLL: Duration = Duration::from_millis(25);

/// Owned only by the synchronous helper entrypoint, never by an executor task. Its Drop joins
/// the writer, including on unwind, after that caller's runtime has dropped all its producers.
pub(crate) struct Session {
    pub(crate) control: Control,
    writer: Option<JoinHandle<bool>>,
}

impl Session {
    pub(crate) fn start(config: &Config, origin: Instant) -> (Self, Observer) {
        let (observer, observations) = Observer::channel(QUEUE).expect("fixed valid capacity");
        let (sender, preparations) = mpsc::sync_channel(PREPARATIONS);
        let (factory, factories) = factory::channel();
        let state = Arc::new(State { stop: AtomicU8::new(0), preparation_lost: AtomicU64::new(0) });
        let control = Control { sender, factory, state: state.clone(), origin };
        let binding = config.digest().map(|digest| Binding {
            run: config.run.clone(),
            config: digest.as_str().to_owned(),
            incarnation: String::new(),
            process: Value::Null,
        });
        let evidence = config.evidence_dir.clone();
        let group = config.witness_gid;
        // Opening, identity reads, serialization, fsync and publication all belong to this
        // retained thread. Failure disables diagnostics only, never native lifecycle work.
        let writer = thread::Builder::new().name("lifecycle-startup".into()).spawn(move || {
            let Ok(mut binding) = binding else { return false };
            let Ok(incarnation) = incarnation() else { return false };
            binding.incarnation = incarnation;
            binding.process = process_identity().unwrap_or(Value::Null);
            let sink = DiskSink::open(&evidence, group);
            let mut writer =
                Writer::new(binding, observations, preparations, factories, state, sink, origin);
            writer.run()
        });
        let writer = match writer {
            Ok(writer) => Some(writer),
            Err(_) => {
                warning("startup diagnostic writer unavailable");
                None
            }
        };
        (Self { control, writer }, observer)
    }

    pub(crate) fn finish(mut self, success: bool) {
        self.stop(if success { 1 } else { 2 });
    }

    fn stop(&mut self, reason: u8) {
        self.control.state.stop.store(reason, Ordering::Release);
        if let Some(writer) = self.writer.take() {
            writer.thread().unpark();
            if !writer.join().unwrap_or(false) {
                // Fixed text only: a filesystem error can contain a privileged path.
                warning("startup diagnostic retention incomplete");
            }
        }
    }
}

fn warning(message: &'static str) {
    // Broken stderr must not turn a diagnostic failure into a lifecycle panic.
    let _written = writeln!(std::io::stderr().lock(), "openswarm-lifecycle-helper: {message}");
}

impl Drop for Session {
    fn drop(&mut self) {
        if self.writer.is_some() {
            self.stop(3);
        }
    }
}

struct State {
    stop: AtomicU8,
    preparation_lost: AtomicU64,
}

#[derive(Clone)]
pub(crate) struct Control {
    sender: SyncSender<Preparation>,
    factory: factory::Sender,
    state: Arc<State>,
    origin: Instant,
}

impl Control {
    pub(crate) fn factory(&self) -> factory::Profile {
        self.factory.profile(self.origin)
    }

    pub(crate) fn begin(&self, stage: PreparationStage) -> Preparing {
        Preparing { control: self.clone(), stage, start: Instant::now(), complete: false }
    }

    pub(crate) fn configured(&self, elapsed: Duration) {
        self.offer(Preparation {
            stage: PreparationStage::ConfigurationLoad,
            interval: Interval { offset: Duration::ZERO, elapsed, complete: true },
        });
    }

    fn offer(&self, record: Preparation) {
        if self.sender.try_send(record).is_err() {
            let _old = self.state.preparation_lost.fetch_update(
                Ordering::Relaxed,
                Ordering::Relaxed,
                |n| Some(n.saturating_add(1)),
            );
        }
    }
}

/// Fixed preparation stages use the synchronous entrypoint's origin, separate from every
/// START registration origin. A dropped future retains an incomplete interval when possible.
#[derive(Clone, Copy, Debug)]
pub(crate) enum PreparationStage {
    ConfigurationLoad,
    StoreOpen,
    OwnershipReadback,
    NativeFactoryLoad,
    Templates,
    ServiceAdmission,
}

pub(crate) struct Preparing {
    control: Control,
    stage: PreparationStage,
    start: Instant,
    complete: bool,
}

impl Preparing {
    pub(crate) fn complete(mut self) {
        self.complete = true;
    }

    pub(crate) fn finish(mut self, complete: bool) {
        self.complete = complete;
    }
}

impl Drop for Preparing {
    fn drop(&mut self) {
        self.control.offer(Preparation {
            stage: self.stage,
            interval: Interval {
                offset: self.start.duration_since(self.control.origin),
                elapsed: self.start.elapsed(),
                complete: self.complete,
            },
        });
    }
}

struct Preparation {
    stage: PreparationStage,
    interval: Interval,
}

struct Binding {
    run: String,
    config: String,
    incarnation: String,
    process: Value,
}

trait Sink {
    fn publish(&mut self, name: &str, bytes: &[u8]) -> Result<()>;
}

struct DiskSink {
    timings: Directory,
    staging: Directory,
    group: u32,
}

impl DiskSink {
    fn open(path: &std::path::Path, group: u32) -> Result<Self> {
        let parent = Directory::root(path)?;
        let timings = parent.child("timings", 0o750, group)?;
        let staging = parent.child("startup-staging", 0o700, 0)?;
        Ok(Self { timings, staging, group })
    }
}

impl Sink for Result<DiskSink> {
    fn publish(&mut self, name: &str, bytes: &[u8]) -> Result<()> {
        let sink =
            self.as_ref().map_err(|_| anyhow::anyhow!("diagnostic directory unavailable"))?;
        sink.timings.publish_from(&sink.staging, name, bytes, sink.group)
    }
}

#[derive(Default, Clone, PartialEq, Eq)]
struct Retention {
    received: [u64; 2],
    retained: [u64; 2],
    capped: [u64; 2],
    failed: [u64; 2],
    preparations_received: u64,
    preparations_retained: u64,
    preparations_failed: u64,
    checkpoints_attempted: u64,
    checkpoints_retained: u64,
    publication_failures: u64,
}

struct Writer<S> {
    binding: Binding,
    observations: Observations,
    preparations: Receiver<Preparation>,
    factories: factory::Records,
    factory_retention: FactoryRetention,
    state: Arc<State>,
    sink: S,
    origin: Instant,
    retention: Retention,
    record_limit: u64,
    checkpoint_limit: u64,
    source_closed: bool,
}

impl<S: Sink> Writer<S> {
    fn new(
        binding: Binding,
        observations: Observations,
        preparations: Receiver<Preparation>,
        factories: factory::Records,
        state: Arc<State>,
        sink: S,
        origin: Instant,
    ) -> Self {
        Self {
            binding,
            observations,
            preparations,
            factories,
            factory_retention: FactoryRetention::default(),
            state,
            sink,
            origin,
            retention: Retention::default(),
            record_limit: RECORDS,
            checkpoint_limit: CHECKPOINTS,
            source_closed: false,
        }
    }

    fn run(&mut self) -> bool {
        let mut previous = None;
        loop {
            self.drain();
            let stopping = self.state.stop.load(Ordering::Acquire);
            if stopping != 0 {
                // The synchronous owner dropped its runtime before setting stop. An unexpectedly
                // retained producer is reported, never treated as a final reconciliation barrier.
                self.drain();
                let delivery_complete = self.source_closed &&
                    [Kind::Start, Kind::Ready].into_iter().all(|kind| {
                        self.observations.counters(kind).offered ==
                            self.retention.retained[kind as usize]
                    }) &&
                    self.retention.preparations_received == self.retention.preparations_retained &&
                    self.state.preparation_lost.load(Ordering::Relaxed) == 0;
                let result = self.publish("final", json!({
                    "type": "final", "producers_closed": self.source_closed,
                    "delivery_complete": delivery_complete,
                    "daemon": match stopping { 1 => "returned", 2 => "failed", _ => "abandoned" },
                }));
                return result &&
                    self.retention.publication_failures == 0 &&
                    delivery_complete &&
                    self.binding.process != Value::Null &&
                    self.factory_retention.failed == 0 &&
                    self.factory_retention.capped == 0 &&
                    (!self.factory_retention.checkpoint_attempted ||
                        self.factory_retention.checkpoint_retained) &&
                    self.factories.counters().offered == self.factory_retention.retained;
            }
            let current = (
                self.observations.counters(Kind::Start),
                self.observations.counters(Kind::Ready),
                self.retention.received,
                self.retention.preparations_received,
                self.state.preparation_lost.load(Ordering::Relaxed),
            );
            if previous.as_ref() != Some(&current) {
                self.checkpoint();
                previous = Some(current);
            }
            thread::park_timeout(POLL);
        }
    }

    fn checkpoint(&mut self) {
        if self.retention.checkpoints_attempted >= self.checkpoint_limit {
            return;
        }
        self.retention.checkpoints_attempted += 1;
        let name = format!("checkpoint-{:04}", self.retention.checkpoints_attempted);
        if self.publish(&name, json!({"type": "checkpoint", "producers_closed": false})) {
            self.retention.checkpoints_retained += 1;
        }
    }

    fn drain(&mut self) {
        for _ in 0..PREPARATIONS {
            let Ok(record) = self.preparations.try_recv() else { break };
            self.retention.preparations_received += 1;
            if self.retention.preparations_received > PREPARATIONS as u64 {
                self.retention.preparations_failed += 1;
                continue;
            }
            let name = format!("preparation-{:02}", self.retention.preparations_received);
            if self.publish(
                &name,
                json!({
                    "type": "preparation", "origin": "helper_entry",
                    "stage": format!("{:?}", record.stage), "interval": interval(record.interval),
                }),
            ) {
                self.retention.preparations_retained += 1;
            } else {
                self.retention.preparations_failed += 1;
            }
        }
        self.drain_factory();
        for _ in 0..QUEUE {
            let record = match self.observations.try_recv() {
                Ok(record) => record,
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.source_closed = true;
                    break
                }
            };
            let index = record.kind as usize;
            self.retention.received[index] += 1;
            let sequence = self.retention.received.iter().sum::<u64>();
            if sequence > self.record_limit {
                self.retention.capped[index] += 1;
                continue;
            }
            // Counters in a record describe publications completed before this file. A following
            // live checkpoint includes this record only after every durability call succeeds.
            if self.publish(&format!("observation-{sequence:04}"), observation(record, self.origin))
            {
                self.retention.retained[index] += 1;
            } else {
                self.retention.failed[index] += 1;
            }
        }
    }

    fn drain_factory(&mut self) {
        let Ok(summary) = self.factories.try_recv() else { return };
        self.factory_retention.received = self.factory_retention.received.saturating_add(1);
        if self.factory_retention.received > 1 {
            self.factory_retention.capped = self.factory_retention.capped.saturating_add(1);
            return;
        }
        if self.publish_factory("summary", factory_summary(summary)) {
            self.factory_retention.retained = 1;
        } else {
            self.factory_retention.failed = 1;
        }
        // A following immutable file reports whether summary publication completed. This is a
        // live prefix, not a claim that producers have shut down. Failure is never retried.
        self.factory_retention.checkpoint_attempted = true;
        self.factory_retention.checkpoint_retained = self.publish_factory(
            "checkpoint",
            json!({"type": "checkpoint", "producers_closed": false}),
        );
    }

    fn publish_factory(&mut self, suffix: &str, record: Value) -> bool {
        let document = json!({
            "schema": "openswarm.lifecycle.factory-profile.v1",
            "run": self.binding.run, "config": self.binding.config,
            "incarnation": self.binding.incarnation, "process": self.binding.process,
            "identity_available": self.binding.process != Value::Null,
            "clock": "process_local_instant", "checkpoint_offset_ns": ns(self.origin.elapsed()),
            "limits": {"queue": 1, "summaries": 1, "checkpoints": 1, "file_bytes": FILE_BYTES},
            "queue": counters(self.factories.counters()),
            "writer": {
                "summaries_received": self.factory_retention.received,
                "summaries_retained": self.factory_retention.retained,
                "summaries_failed": self.factory_retention.failed,
                "summaries_capped": self.factory_retention.capped,
                "checkpoint_attempted": self.factory_retention.checkpoint_attempted,
                "checkpoint_retained_before_this_file": self.factory_retention.checkpoint_retained,
            },
            "record": record,
        });
        serde_json::to_vec(&document).is_ok_and(|bytes| {
            bytes.len() <= FILE_BYTES &&
                self.sink
                    .publish(
                        &format!("factory-v1-{}-{suffix}.json", self.binding.incarnation),
                        &bytes,
                    )
                    .is_ok()
        })
    }

    fn publish(&mut self, suffix: &str, record: Value) -> bool {
        let document = json!({
            "schema": "openswarm.lifecycle.startup-profile.v1",
            "run": self.binding.run, "config": self.binding.config,
            "incarnation": self.binding.incarnation, "process": self.binding.process,
            "identity_available": self.binding.process != Value::Null,
            "clock": "process_local_instant", "checkpoint_offset_ns": ns(self.origin.elapsed()),
            "limits": {"queue": QUEUE, "observations": self.record_limit,
                "preparations": PREPARATIONS, "checkpoints": self.checkpoint_limit,
                "file_bytes": FILE_BYTES},
            "queue": {"Start": counters(self.observations.counters(Kind::Start)),
                "Ready": counters(self.observations.counters(Kind::Ready))},
            "writer": {
                "kind_order": ["Start", "Ready"],
                "received": self.retention.received, "retained": self.retention.retained,
                "capped": self.retention.capped, "failed": self.retention.failed,
                "preparations_received": self.retention.preparations_received,
                "preparations_retained": self.retention.preparations_retained,
                "preparations_failed": self.retention.preparations_failed,
                "preparations_queue_lost": self.state.preparation_lost.load(Ordering::Relaxed),
                "checkpoints_attempted": self.retention.checkpoints_attempted,
                "checkpoints_retained_before_this_file": self.retention.checkpoints_retained,
                "checkpoint_limit_reached": self.retention.checkpoints_attempted >= self.checkpoint_limit,
                "publication_failures": self.retention.publication_failures,
            },
            "record": record,
        });
        let bytes = serde_json::to_vec(&document);
        let retained = bytes.is_ok_and(|bytes| {
            bytes.len() <= FILE_BYTES &&
                self.sink
                    .publish(
                        &format!("startup-v1-{}-{suffix}.json", self.binding.incarnation),
                        &bytes,
                    )
                    .is_ok()
        });
        if !retained {
            self.retention.publication_failures += 1;
        }
        retained
    }
}

#[derive(Default)]
struct FactoryRetention {
    received: u64,
    retained: u64,
    failed: u64,
    capped: u64,
    checkpoint_attempted: bool,
    checkpoint_retained: bool,
}

fn factory_summary(summary: factory::Summary) -> Value {
    let classes: serde_json::Map<_, _> = factory::CLASSES
        .into_iter()
        .map(|class| {
            let modes: serde_json::Map<_, _> = factory::MODES
                .into_iter()
                .map(|mode| {
                    let aggregate = summary.classes[class as usize][mode as usize];
                    let operations: serde_json::Map<_, _> = factory::OPERATIONS
                        .into_iter()
                        .map(|operation| {
                            let total = aggregate.operations[operation as usize];
                            (
                                format!("{operation:?}"),
                                json!({
                                    "calls": total.calls, "completed": total.completed,
                                    "elapsed_ns": total.elapsed_ns,
                                }),
                            )
                        })
                        .collect();
                    (
                        format!("{mode:?}"),
                        json!({
                            "attempted": aggregate.attempted, "completed": aggregate.completed,
                            "bytes": aggregate.bytes, "elapsed_ns": aggregate.elapsed_ns,
                            "operations": operations,
                        }),
                    )
                })
                .collect();
            (format!("{class:?}"), Value::Object(modes))
        })
        .collect();
    json!({
        "type": "summary", "origin": "helper_entry",
        "intervals": {
            "dispatch": summary.dispatch.map(interval), "worker": summary.worker.map(interval),
            "return_to_async": summary.return_to_async.map(interval),
            "enclosing": summary.enclosing.map(interval),
        },
        "worker_success": summary.worker_success, "returned": summary.returned,
        "overflow": summary.overflow, "classes": classes,
    })
}

fn ns(duration: Duration) -> u64 {
    // Saturation only beyond 584 years; no wrap or floating-point precision loss.
    u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX)
}

fn interval(value: Interval) -> Value {
    json!({"offset_ns": ns(value.offset), "elapsed_ns": ns(value.elapsed), "complete": value.complete})
}

fn counters(value: Counters) -> Value {
    json!({"offered": value.offered, "queued": value.queued,
        "full": value.full, "disconnected": value.disconnected})
}

fn observation(record: Observation, helper_origin: Instant) -> Value {
    const HELPER: [Stage; 12] = [
        Stage::Ownership,
        Stage::PermitWait,
        Stage::Starting,
        Stage::MachineStart,
        Stage::Running,
        Stage::TimingWrite,
        Stage::Cleanup,
        Stage::NativeSetup,
        Stage::NativeReadback,
        Stage::NativeFacts,
        Stage::ReadyValidation,
        Stage::ReadyRetention,
    ];
    const PROVIDER: [ProviderStage; 11] = [
        ProviderStage::Preflight,
        ProviderStage::PermitWait,
        ProviderStage::Claim,
        ProviderStage::Namespace,
        ProviderStage::Assets,
        ProviderStage::ConfigRelay,
        ProviderStage::PitAcquire,
        ProviderStage::Spawn,
        ProviderStage::Verify,
        ProviderStage::Restore,
        ProviderStage::Cleanup,
    ];
    let helper: serde_json::Map<_, _> = HELPER
        .into_iter()
        .filter_map(|stage| {
            record.interval(stage).map(|value| (format!("{stage:?}"), interval(value)))
        })
        .collect();
    let provider: serde_json::Map<_, _> = PROVIDER
        .into_iter()
        .filter_map(|stage| {
            record.provider.interval(stage).map(|value| (format!("{stage:?}"), interval(value)))
        })
        .collect();
    json!({
        "type": "observation", "origin": "handle_registration",
        "registration_offset_ns": ns(record.registered_at.saturating_duration_since(helper_origin)),
        "handle": hex::encode(record.identity.handle), "role": record.identity.role,
        "warm": record.identity.warm, "kind": format!("{:?}", record.kind),
        "outcome": format!("{:?}", record.outcome),
        "cancellation_requested": record.cancellation_requested,
        "end_offset_ns": ns(record.end_offset), "helper": helper,
        "cleanup": format!("{:?}", record.cleanup), "cleanup_retained": record.cleanup_retained,
        "provider": {"coverage": record.provider.coverage.map(|v| format!("{v:?}")),
            "cleanup": format!("{:?}", record.provider.cleanup), "stages": provider},
    })
}

fn bounded_read(path: &str, limit: u64) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    File::open(path)?.take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        bail!("process identity exceeds bound");
    }
    Ok(bytes)
}

fn incarnation() -> Result<String> {
    // Entropy failure disables this diagnostic writer; it cannot panic on the lifecycle path.
    let mut bytes = [0u8; 16];
    File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(hex::encode(bytes))
}

fn process_identity() -> Result<Value> {
    // Only fixed kernel files for this process; parse before retaining. No cmdline, argv,
    // environment or proc comm field is serialized. This is a binding, not resource sampling.
    let boot = || -> Result<String> {
        let bytes = bounded_read("/proc/sys/kernel/random/boot_id", 64)?;
        Ok(openswarm_diagnostics::parse::boot_id(std::str::from_utf8(&bytes)?)?)
    };
    let before = boot()?;
    let stat =
        openswarm_diagnostics::parse::process_stat_bytes(&bounded_read("/proc/self/stat", 8192)?)?;
    if stat.pid != std::process::id() || boot()? != before {
        bail!("process identity changed");
    }
    let after =
        openswarm_diagnostics::parse::process_stat_bytes(&bounded_read("/proc/self/stat", 8192)?)?;
    if stat.start_ticks != after.start_ticks || stat.pid != after.pid {
        bail!("process identity changed");
    }
    Ok(json!({"boot_id": before, "pid": stat.pid, "start_ticks": stat.start_ticks}))
}

#[cfg(test)]
mod tests;
