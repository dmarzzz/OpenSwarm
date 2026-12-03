//! Optional helper self-sampling, with explicit ownership outside the async daemon.
//!
//! [`prepare`] does no kernel reads and spawns no thread. Its [`Task`] must run on a
//! caller-owned blocking thread; retain that thread's handle outside the daemon future
//! and join it outside Tokio. [`Control`] and the daemon guard only signal activation
//! or stop. A stalled kernel read cannot be cancelled by this module: a deadline
//! bounds new work, not an in-progress read. Pending shutdown retains the caller's
//! thread handle and needs an external process deadline. Never detach it or report a
//! stop request as proof of a completed read or joined worker.
//!
//! Results are bounded typed values, not an A14 envelope or a durable record. Production
//! sampling uses only the existing identity-checked Linux Reader. Scheduling Instants
//! never become measurement timestamps. No installed service, config or CLI enables
//! this API; native composition, public file ownership and serialization remain separate.

use std::{
    fs::File,
    io::Read,
    path::{Component, Path, PathBuf},
    sync::{
        atomic::{AtomicU8, Ordering},
        mpsc::{self, Receiver, SyncSender, TryRecvError, TrySendError},
        Arc, OnceLock,
    },
    thread,
    time::{Duration, Instant},
};

use openswarm_diagnostics::{
    interval::{self, CpuRate},
    read::{Reader, Roots},
    CgroupIdentity, CgroupSample, Error as ReadError, KernelUnits, ProcessIdentity, ProcessSample,
};

const DAY: Duration = Duration::from_secs(24 * 3600);
const MAX_ATTEMPTS: u64 = 1_000_000;
const MAX_QUEUE: usize = 4;
const MEMBERSHIP_BYTES: usize = 16 * 1024;

/// Explicit mechanical bounds and the root-registered helper identity. These are
/// sampling bounds, not workload budgets. There are no operational defaults.
#[derive(Debug, Clone)]
pub struct Options {
    pub run: String,
    /// Must name this process; arbitrary process discovery is not supported.
    pub pid: u32,
    pub roots: Roots,
    /// Verified by the caller on this machine, not assumed 100 Hz/4096 bytes.
    pub units: KernelUnits,
    /// Actual self membership relative to the selected cgroup mount; empty is its root.
    pub cgroup: PathBuf,
    pub cadence: Duration,
    pub duration: Duration,
    pub attempts: u64,
    /// At most four complete samples. Each sample is structurally bounded by Reader.
    pub queue_samples: usize,
    /// A task that is never activated exits instead of waiting indefinitely.
    pub activation_timeout: Duration,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    Options(&'static str),
    Read(ReadError),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}

impl std::error::Error for Error {}

/// Stop causes do not assert clean lifecycle, final resource coverage or a joined thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum End {
    DaemonReturned,
    DaemonFailed,
    Cancelled,
    ActivationRejected,
    NeverActivated,
    Attempts,
    Duration,
    ReceiverClosed,
    Unavailable(Error),
    /// The caller invoked Task::run within a Tokio runtime instead of an owned thread.
    WrongExecutor,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActivationError {
    Binding,
    AlreadyActivatedOrStopped,
    TaskGone,
}

/// Observed process birth and cgroup incarnation. No inferred unit name or ancestry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Binding {
    pub run: String,
    pub process: ProcessIdentity,
    pub cgroup: CgroupIdentity,
}

/// One acquisition attempt. Each field retains Reader's actual window/error. CPU rates
/// compare adjacent successful samples only; the first sample and gaps have no rate.
/// Process and cgroup measurements overlap in ownership and must never be added.
#[derive(Debug, Clone)]
pub struct Sample {
    pub attempt: u64,
    pub scheduled_tick: u64,
    pub missed_ticks: u64,
    pub process: Result<ProcessSample, ReadError>,
    pub cgroup: Result<CgroupSample, ReadError>,
    pub process_cpu: Option<Result<CpuRate, ReadError>>,
    pub cgroup_cpu: Option<Result<CpuRate, ReadError>>,
}

/// Returned by the blocking task, not sent through the potentially full sample queue.
/// Only obtaining this report through the caller's joined thread proves task completion.
#[derive(Debug, Clone)]
pub struct Report {
    pub end: End,
    pub binding: Option<Binding>,
    pub attempts: u64,
    /// Accepted into the queue, not proof that the receiver read or retained the sample.
    pub delivered: u64,
    pub queue_full: u64,
    pub receiver_closed: u64,
    pub missed_ticks: u64,
    /// Whole-target acquisition failures, separate from queue delivery loss.
    pub process_errors: u64,
    pub cgroup_errors: u64,
    /// Unavailable individual Reader fields inside otherwise successful targets.
    pub field_errors: u64,
}

impl Report {
    fn new(end: End) -> Self {
        Self {
            end,
            binding: None,
            attempts: 0,
            delivered: 0,
            queue_full: 0,
            receiver_closed: 0,
            missed_ticks: 0,
            process_errors: 0,
            cgroup_errors: 0,
            field_errors: 0,
        }
    }
}

struct Shared {
    // 0=dormant, 1=activation admitted, 2=stop requested. No unbounded mailbox.
    phase: AtomicU8,
    // First stop request wins. Codes are local control state, never wire records.
    stop: AtomicU8,
    worker: OnceLock<thread::Thread>,
}

impl Shared {
    fn stop(&self, code: u8) {
        let _ = self.stop.compare_exchange(0, code, Ordering::AcqRel, Ordering::Acquire);
        self.phase.store(2, Ordering::Release);
        self.wake();
    }

    fn wake(&self) {
        if let Some(worker) = self.worker.get() {
            worker.unpark();
        }
    }

    fn ended(&self) -> Option<End> {
        match self.stop.load(Ordering::Acquire) {
            0 => None,
            1 => Some(End::DaemonReturned),
            2 => Some(End::DaemonFailed),
            3 => Some(End::Cancelled),
            _ => Some(End::ActivationRejected),
        }
    }
}

/// Cheap activation/cancellation handle. Dropping a clone alone does not stop another
/// owner; daemon guards and explicit [`Self::cancel`] do. No method reads kernel files.
#[derive(Clone)]
pub struct Control {
    run: Arc<str>,
    pid: u32,
    activate: SyncSender<()>,
    shared: Arc<Shared>,
}

impl Control {
    /// Explicit caller cancellation. It cannot interrupt an in-progress Reader operation.
    pub fn cancel(&self) {
        self.shared.stop(3);
    }

    fn activate(&self, run: &str) -> Result<(), ActivationError> {
        if run != self.run.as_ref() || self.pid != std::process::id() {
            self.shared.stop(4);
            return Err(ActivationError::Binding);
        }
        if self.shared.phase.compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire).is_err() {
            self.shared.stop(4);
            return Err(ActivationError::AlreadyActivatedOrStopped);
        }
        if self.activate.try_send(()).is_err() {
            self.shared.stop(4);
            return Err(ActivationError::TaskGone);
        }
        self.shared.wake();
        Ok(())
    }

    pub(crate) fn guard(self) -> Guard {
        Guard { control: self, finished: false }
    }
}

/// A daemon-future guard, containing no thread handle and never joining in Drop.
pub(crate) struct Guard {
    control: Control,
    finished: bool,
}

impl Guard {
    pub(crate) fn activate(&self, run: &str) {
        // Rejection is latched in the task report. Diagnostic failure must not make
        // normal helper startup depend on sampling availability.
        let _ = self.control.activate(run);
    }

    pub(crate) fn finished(&mut self, ok: bool) {
        self.control.shared.stop(if ok { 1 } else { 2 });
        self.finished = true;
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        if !self.finished {
            self.control.cancel();
        }
    }
}

type Factory = Box<dyn FnOnce(&Options) -> Result<Box<dyn Source>, Error> + Send>;

/// Blocking work, not a spawned task. The caller owns the thread running it and its
/// JoinHandle. There is no hidden detach, destructor join or Tokio spawn_blocking handle.
#[must_use]
pub struct Task {
    options: Options,
    activation: Receiver<()>,
    output: SyncSender<Sample>,
    shared: Arc<Shared>,
    factory: Factory,
}

/// Validate bounds and construct channels only. Reader and clock construction happen
/// later on Task::run's thread. The caller must retain the bounded receiver or sampling
/// ends at its first delivery; a full receiver records loss without waiting.
pub fn prepare(options: Options) -> Result<(Control, Task, Receiver<Sample>), Error> {
    prepare_with(options, Box::new(|options| Ok(Box::new(KernelSource::new(options)?))))
}

fn prepare_with(
    options: Options,
    factory: Factory,
) -> Result<(Control, Task, Receiver<Sample>), Error> {
    validate(&options)?;
    let shared = Arc::new(Shared {
        phase: AtomicU8::new(0),
        stop: AtomicU8::new(0),
        worker: OnceLock::new(),
    });
    let (activate, activation) = mpsc::sync_channel(1);
    let (output, samples) = mpsc::sync_channel(options.queue_samples);
    let control = Control {
        run: Arc::from(options.run.as_str()),
        pid: options.pid,
        activate,
        shared: shared.clone(),
    };
    Ok((control, Task { options, activation, output, shared, factory }, samples))
}

fn validate(options: &Options) -> Result<(), Error> {
    if options.run.is_empty() ||
        options.run.len() > 64 ||
        !options.run.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(Error::Options("run identity"));
    }
    if options.pid != std::process::id() {
        return Err(Error::Options("self PID"));
    }
    for path in [&options.roots.proc, &options.roots.cgroup, &options.roots.sys_class_net] {
        if !path.is_absolute() || path.as_os_str().len() > 4096 {
            return Err(Error::Options("trusted absolute roots"));
        }
    }
    if options.cgroup.to_str().is_none() ||
        options.cgroup.as_os_str().len() > 4096 ||
        options.cgroup.components().any(|part| !matches!(part, Component::Normal(_)))
    {
        return Err(Error::Options("relative self cgroup"));
    }
    if options.cadence < Duration::from_millis(1) ||
        options.cadence > DAY ||
        options.duration.is_zero() ||
        options.duration > DAY ||
        options.activation_timeout.is_zero() ||
        options.activation_timeout > DAY ||
        options.attempts == 0 ||
        options.attempts > MAX_ATTEMPTS ||
        options.queue_samples == 0 ||
        options.queue_samples > MAX_QUEUE
    {
        return Err(Error::Options("finite cadence/count/queue/deadline bounds"));
    }
    Ok(())
}

impl Task {
    fn await_activation(&self, deadline: Instant) -> Result<(), End> {
        loop {
            if let Some(end) = self.shared.ended() {
                return Err(end);
            }
            let Some(left) =
                deadline.checked_duration_since(Instant::now()).filter(|d| !d.is_zero())
            else {
                return Err(End::NeverActivated);
            };
            match self.activation.try_recv() {
                Ok(()) => {
                    // A queued token is not permission to initialize after a delayed wake.
                    return if Instant::now() < deadline {
                        Ok(())
                    } else {
                        Err(End::NeverActivated)
                    };
                }
                Err(TryRecvError::Disconnected) => return Err(End::NeverActivated),
                Err(TryRecvError::Empty) => {}
            }
            thread::park_timeout(left);
        }
    }

    /// Run on an owned ordinary blocking thread. Instants below schedule work only;
    /// every resource window comes from Reader's verified Linux clock.
    pub fn run(self) -> Report {
        if tokio::runtime::Handle::try_current().is_ok() {
            return Report::new(End::WrongExecutor);
        }
        let _ = self.shared.worker.set(thread::current());
        let waiting_until = Instant::now() + self.options.activation_timeout;
        if let Err(end) = self.await_activation(waiting_until) {
            return Report::new(end);
        }
        let started = Instant::now();
        let deadline = started + self.options.duration;
        let mut report = Report::new(End::Duration);
        if let Some(end) = self.shared.ended() {
            report.end = end;
            return report;
        }
        let mut source = match (self.factory)(&self.options) {
            Ok(source) => source,
            Err(error) => {
                report.end = self.shared.ended().unwrap_or(End::Unavailable(error));
                return report;
            }
        };
        let mut tick = 0_u64;
        let mut previous_process = None;
        let mut previous_cgroup = None;
        loop {
            if let Some(end) = self.shared.ended() {
                report.end = end;
                return report;
            }
            let now = Instant::now();
            if now >= deadline {
                return report;
            }
            let Some(due) = u32::try_from(tick)
                .ok()
                .and_then(|tick| self.options.cadence.checked_mul(tick))
                .and_then(|elapsed| started.checked_add(elapsed))
            else {
                report.end = End::Unavailable(Error::Options("schedule overflow"));
                return report;
            };
            if now < due {
                thread::park_timeout(due.min(deadline) - now);
                continue;
            }
            // Skip missed slots; a slow acquisition must not create a catch-up burst.
            let missed =
                (now.duration_since(due).as_nanos() / self.options.cadence.as_nanos()) as u64;
            tick += missed;
            report.missed_ticks += missed;
            report.attempts += 1;
            let acquisition = source.sample();
            report.process_errors += u64::from(acquisition.process.is_err());
            report.cgroup_errors += u64::from(acquisition.cgroup.is_err());
            report.field_errors += acquisition.field_errors();
            if report.binding.is_none() &&
                let (Ok(process), Ok(cgroup)) = (&acquisition.process, &acquisition.cgroup)
            {
                report.binding = Some(Binding {
                    run: self.options.run.clone(),
                    process: process.identity.clone(),
                    cgroup: cgroup.identity.clone(),
                });
            }
            let process_cpu = previous_process
                .as_ref()
                .zip(acquisition.process.as_ref().ok())
                .map(|(before, after)| interval::process_cpu(before, after));
            let cgroup_cpu = previous_cgroup
                .as_ref()
                .zip(acquisition.cgroup.as_ref().ok())
                .map(|(before, after)| interval::cgroup_cpu(before, after));
            previous_process = acquisition.process.as_ref().ok().cloned();
            previous_cgroup = acquisition.cgroup.as_ref().ok().cloned();
            let sample = Sample {
                attempt: report.attempts,
                scheduled_tick: tick,
                missed_ticks: missed,
                process: acquisition.process,
                cgroup: acquisition.cgroup,
                process_cpu,
                cgroup_cpu,
            };
            match self.output.try_send(sample) {
                Ok(()) => report.delivered += 1,
                Err(TrySendError::Full(_)) => report.queue_full += 1,
                Err(TrySendError::Disconnected(_)) => {
                    report.receiver_closed += 1;
                    report.end = self.shared.ended().unwrap_or(End::ReceiverClosed);
                    return report;
                }
            }
            if let Some(end) = self.shared.ended() {
                report.end = end;
                return report;
            }
            if let Some(error) = acquisition.fatal {
                report.end = End::Unavailable(error);
                return report;
            }
            if report.attempts == self.options.attempts {
                report.end = End::Attempts;
                return report;
            }
            tick += 1;
        }
    }
}

struct Acquisition {
    process: Result<ProcessSample, ReadError>,
    cgroup: Result<CgroupSample, ReadError>,
    fatal: Option<Error>,
}

impl Acquisition {
    fn field_errors(&self) -> u64 {
        let process = self.process.as_ref().map_or(0, |sample| u64::from(sample.io.is_err()));
        let cgroup = self.cgroup.as_ref().map_or(0, |sample| {
            [
                sample.cpu.is_err(),
                sample.leaf_cpu_max.is_err(),
                sample.effective_cpuset.is_err(),
                sample.memory_current_bytes.is_err(),
                sample.memory_peak_bytes.is_err(),
                sample.leaf_memory_max_bytes.is_err(),
                sample.leaf_memory_high_bytes.is_err(),
                sample.pids_current.is_err(),
                sample.leaf_pids_max.is_err(),
                sample.memory_stat.is_err(),
                sample.cpu_pressure.is_err(),
                sample.memory_pressure.is_err(),
                sample.io_pressure.is_err(),
                sample.io.is_err(),
            ]
            .into_iter()
            .filter(|missing| *missing)
            .count() as u64
        });
        process + cgroup
    }
}

trait Source: Send {
    fn sample(&mut self) -> Acquisition;
}

struct KernelSource {
    reader: Reader,
    proc: PathBuf,
    pid: u32,
    cgroup: PathBuf,
    process_identity: Option<ProcessIdentity>,
    cgroup_identity: Option<CgroupIdentity>,
}

impl KernelSource {
    fn new(options: &Options) -> Result<Self, Error> {
        Ok(Self {
            reader: Reader::linux(options.roots.clone(), options.units).map_err(Error::Read)?,
            proc: options.roots.proc.clone(),
            pid: options.pid,
            cgroup: options.cgroup.clone(),
            process_identity: None,
            cgroup_identity: None,
        })
    }

    fn membership(&self) -> Result<(), ReadError> {
        let file = File::open(self.proc.join(self.pid.to_string()).join("cgroup"))
            .map_err(|e| ReadError::Io { source: "self cgroup membership", kind: e.kind() })?;
        let mut bytes = Vec::new();
        file.take((MEMBERSHIP_BYTES + 1) as u64)
            .read_to_end(&mut bytes)
            .map_err(|e| ReadError::Io { source: "self cgroup membership", kind: e.kind() })?;
        if bytes.len() > MEMBERSHIP_BYTES {
            return Err(ReadError::Limit("self cgroup membership"));
        }
        let text = std::str::from_utf8(&bytes)
            .map_err(|_| ReadError::Malformed("self cgroup membership"))?;
        let mut lines = text.lines();
        let relative = lines
            .next()
            .and_then(|line| line.strip_prefix("0::/"))
            .ok_or(ReadError::Malformed("unified self cgroup membership"))?;
        if lines.next().is_some() || Path::new(relative) != self.cgroup {
            return Err(ReadError::IdentityChanged("self cgroup membership"));
        }
        Ok(())
    }
}

impl Source for KernelSource {
    fn sample(&mut self) -> Acquisition {
        let failure = |error: ReadError| Acquisition {
            process: Err(error.clone()),
            cgroup: Err(error.clone()),
            fatal: Some(Error::Read(error)),
        };
        if let Err(error) = self.membership() {
            return failure(error);
        }
        let process = self.reader.process(self.pid);
        let cgroup = self.reader.cgroup(&self.cgroup);
        if let Err(error) = self.membership() {
            return failure(error);
        }
        if let (Ok(process), Ok(cgroup)) = (&process, &cgroup) {
            if process.identity.boot_id != cgroup.identity.boot_id ||
                self.process_identity.as_ref().is_some_and(|old| old != &process.identity) ||
                self.cgroup_identity.as_ref().is_some_and(|old| old != &cgroup.identity)
            {
                return failure(ReadError::IdentityChanged("helper process or cgroup"));
            }
            self.process_identity = Some(process.identity.clone());
            self.cgroup_identity = Some(cgroup.identity.clone());
        }
        let fatal =
            process.as_ref().err().or_else(|| cgroup.as_ref().err()).cloned().map(Error::Read);
        Acquisition { process, cgroup, fatal }
    }
}

#[cfg(test)]
pub(crate) mod tests;
