use super::*;
use std::{
    fs,
    sync::atomic::{AtomicBool, AtomicUsize},
};

const BOOT: &str = "b26db191-eec3-4ea0-8b05-954895d29103\n";
const STAT: &str = include_str!("../../../openswarm-diagnostics/tests/fixtures/process-stat.txt");
const CPU: &str = include_str!("../../../openswarm-diagnostics/tests/fixtures/cpu.stat");

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "osw-sample-{}-{}",
            std::process::id(),
            hex::encode(rand::random::<[u8; 4]>())
        ));
        fs::create_dir(&path).unwrap();
        let fixture = Self(path);
        fixture.put("proc/sys/kernel/random/boot_id", BOOT);
        fixture.put(
            &format!("proc/{}/stat", std::process::id()),
            &STAT.replacen("42 (", &format!("{} (", std::process::id()), 1),
        );
        fixture.put(
            &format!("proc/{}/io", std::process::id()),
            include_str!("../../../openswarm-diagnostics/tests/fixtures/process-io.txt"),
        );
        fixture.membership("0::/helper\n");
        for (name, text) in [
            ("cpu.stat", CPU),
            ("cpu.max", "50000 100000\n"),
            ("cpuset.cpus.effective", "0-1\n"),
            ("memory.current", "10000\n"),
            ("memory.peak", "20000\n"),
            ("memory.max", "max\n"),
            ("memory.high", "15000\n"),
            ("pids.current", "6\n"),
            ("pids.max", "128\n"),
            ("memory.stat", "anon 4000\nfile 5000\npgfault 90\n"),
            (
                "cpu.pressure",
                include_str!("../../../openswarm-diagnostics/tests/fixtures/pressure.txt"),
            ),
            (
                "memory.pressure",
                include_str!("../../../openswarm-diagnostics/tests/fixtures/pressure.txt"),
            ),
            (
                "io.pressure",
                include_str!("../../../openswarm-diagnostics/tests/fixtures/pressure.txt"),
            ),
            ("io.stat", include_str!("../../../openswarm-diagnostics/tests/fixtures/io.stat")),
        ] {
            fixture.put(&format!("cgroup/helper/{name}"), text);
        }
        fixture
    }
    fn put(&self, name: &str, text: &str) {
        let path = self.0.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
    fn membership(&self, text: &str) {
        self.put(&format!("proc/{}/cgroup", std::process::id()), text);
    }
    fn options(&self) -> Options {
        Options {
            run: "fixture".into(),
            pid: std::process::id(),
            roots: Roots {
                proc: self.0.join("proc"),
                cgroup: self.0.join("cgroup"),
                sys_class_net: self.0.join("net"),
            },
            units: KernelUnits::from_verified(250, 65536).unwrap(),
            cgroup: "helper".into(),
            cadence: Duration::from_millis(5),
            duration: Duration::from_secs(3),
            attempts: 3,
            queue_samples: 4,
            activation_timeout: Duration::from_millis(100),
        }
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn source(options: &Options) -> KernelSource {
    KernelSource {
        reader: Reader::fixture_roots(options.roots.clone(), options.units).unwrap(),
        proc: options.roots.proc.clone(),
        pid: options.pid,
        cgroup: options.cgroup.clone(),
        process_identity: None,
        cgroup_identity: None,
    }
}
fn fixture_factory() -> Factory {
    Box::new(|options| Ok(Box::new(source(options))))
}

fn run(options: Options, factory: Factory) -> (Report, Vec<Sample>) {
    let (control, task, samples) = prepare_with(options, factory).unwrap();
    let handle = thread::spawn(move || task.run());
    control.activate("fixture").unwrap();
    let report = handle.join().unwrap();
    (report, samples.try_iter().collect())
}

#[test]
fn prepare_does_no_acquisition_and_never_activated_task_exits() {
    let fixture = Fixture::new();
    let called = Arc::new(AtomicBool::new(false));
    let read = called.clone();
    let (control, task, samples) = prepare_with(
        fixture.options(),
        Box::new(move |_| {
            read.store(true, Ordering::SeqCst);
            Err(Error::Options("must not construct"))
        }),
    )
    .unwrap();
    assert!(!called.load(Ordering::SeqCst));
    let report = thread::spawn(move || task.run()).join().unwrap();
    assert_eq!(report.end, End::NeverActivated);
    assert_eq!(report.attempts, 0);
    assert!(!called.load(Ordering::SeqCst));
    assert!(samples.try_recv().is_err());
    assert_eq!(control.activate("fixture"), Err(ActivationError::TaskGone));
}

#[test]
fn queued_activation_after_wait_deadline_is_not_admitted() {
    let fixture = Fixture::new();
    let (control, task, _samples) = prepare_with(
        fixture.options(),
        Box::new(|_| panic!("expired activation must not initialize Reader")),
    )
    .unwrap();
    let expired = Instant::now() - Duration::from_millis(1);
    control.activate("fixture").unwrap();
    assert_eq!(task.await_activation(expired), Err(End::NeverActivated));
    assert_eq!(task.activation.try_recv(), Ok(()), "expired admission must not consume the token");
}

#[test]
fn bounds_are_checked_before_factory_or_thread() {
    let fixture = Fixture::new();
    for change in [
        |o: &mut Options| o.pid = o.pid.wrapping_add(1),
        |o: &mut Options| o.run = String::new(),
        |o: &mut Options| o.roots.proc = "relative".into(),
        |o: &mut Options| o.cgroup = "../foreign".into(),
        |o: &mut Options| o.cadence = Duration::ZERO,
        |o: &mut Options| o.duration = DAY + Duration::from_secs(1),
        |o: &mut Options| o.activation_timeout = Duration::ZERO,
        |o: &mut Options| o.attempts = MAX_ATTEMPTS + 1,
        |o: &mut Options| o.queue_samples = MAX_QUEUE + 1,
    ] {
        let mut options = fixture.options();
        change(&mut options);
        assert!(matches!(prepare(options), Err(Error::Options(_))));
    }
}

#[test]
fn duplicate_or_wrong_run_activation_is_rejected_without_reading() {
    let fixture = Fixture::new();
    for wrong_run in [false, true] {
        let (control, task, _samples) = prepare_with(
            fixture.options(),
            Box::new(|_| panic!("rejected activation must not initialize Reader")),
        )
        .unwrap();
        if wrong_run {
            assert_eq!(control.activate("another-run"), Err(ActivationError::Binding));
        } else {
            control.activate("fixture").unwrap();
            assert_eq!(
                control.activate("fixture"),
                Err(ActivationError::AlreadyActivatedOrStopped)
            );
        }
        assert_eq!(thread::spawn(move || task.run()).join().unwrap().end, End::ActivationRejected);
    }
}

#[test]
fn resource_fields_identity_windows_and_rates_come_from_reader() {
    let fixture = Fixture::new();
    let (report, samples) = run(fixture.options(), fixture_factory());
    assert_eq!(report.end, End::Attempts);
    assert_eq!((report.attempts, report.delivered, report.queue_full), (3, 3, 0));
    let binding = report.binding.unwrap();
    assert_eq!(binding.process.pid, std::process::id());
    assert_eq!(binding.process.start_ticks, 5000);
    assert_eq!(binding.cgroup.path, "helper");
    assert_eq!(binding.run, "fixture");
    for sample in &samples {
        let process = sample.process.as_ref().unwrap();
        let cgroup = sample.cgroup.as_ref().unwrap();
        assert_eq!(process.rss_bytes, 1234 * 65536);
        assert_eq!(
            process.window.clock.origin(),
            openswarm_diagnostics::ClockOrigin::PrivateInstant
        );
        assert!(process.window.clock.kernel_domain().is_none());
        assert_eq!(cgroup.memory_current_bytes.as_ref().unwrap().value, 10000);
        assert_eq!(cgroup.pids_current.as_ref().unwrap().value, 6);
        assert_eq!(process.identity, binding.process);
        assert_eq!(cgroup.identity, binding.cgroup);
    }
    assert!(samples[0].process_cpu.is_none());
    assert!(samples[0].cgroup_cpu.is_none());
    assert_eq!(samples[1].process_cpu.as_ref().unwrap().as_ref().unwrap().cores, 0.0);
    assert_eq!(samples[1].cgroup_cpu.as_ref().unwrap().as_ref().unwrap().cores, 0.0);
}

#[test]
fn missing_counter_remains_error_while_other_fields_are_available() {
    let fixture = Fixture::new();
    fs::remove_file(fixture.0.join("cgroup/helper/cpu.stat")).unwrap();
    let (report, samples) = run(fixture.options(), fixture_factory());
    assert_eq!(report.end, End::Attempts);
    assert_eq!((report.process_errors, report.cgroup_errors, report.field_errors), (0, 0, 3));
    assert!(matches!(samples[1].cgroup.as_ref().unwrap().cpu, Err(ReadError::Missing("cpu.stat"))));
    assert!(matches!(samples[1].cgroup_cpu, Some(Err(ReadError::Missing("cpu.stat")))));
    assert_eq!(
        samples[1].cgroup.as_ref().unwrap().memory_current_bytes.as_ref().unwrap().value,
        10000
    );
}

#[test]
fn queue_loss_and_closed_receiver_are_reported_without_waiting() {
    let fixture = Fixture::new();
    let mut options = fixture.options();
    options.queue_samples = 1;
    let (report, samples) = run(options.clone(), fixture_factory());
    assert_eq!(report.end, End::Attempts);
    assert_eq!((report.attempts, report.delivered, report.queue_full), (3, 1, 2));
    assert_eq!(samples.len(), 1);
    let (control, task, samples) = prepare_with(options, fixture_factory()).unwrap();
    drop(samples);
    control.activate("fixture").unwrap();
    let report = thread::spawn(move || task.run()).join().unwrap();
    assert_eq!(report.end, End::ReceiverClosed);
    assert_eq!((report.attempts, report.receiver_closed), (1, 1));
}

struct SlowSource {
    inner: KernelSource,
    delay: Duration,
}
impl Source for SlowSource {
    fn sample(&mut self) -> Acquisition {
        thread::sleep(self.delay);
        self.inner.sample()
    }
}

#[test]
fn slow_acquisition_skips_slots_and_duration_caps_new_reads() {
    let fixture = Fixture::new();
    let factory = || {
        Box::new(|o: &Options| {
            Ok(Box::new(SlowSource { inner: source(o), delay: Duration::from_millis(30) })
                as Box<dyn Source>)
        }) as Factory
    };
    let (report, samples) = run(fixture.options(), factory());
    assert!(report.missed_ticks >= 4);
    assert!(samples[1].scheduled_tick >= 5);
    let mut options = fixture.options();
    options.duration = Duration::from_millis(10);
    let (report, samples) = run(options, factory());
    assert_eq!(report.end, End::Duration);
    assert_eq!(report.attempts, 1);
    assert_eq!(samples.len(), 1); // the in-progress read may finish after the deadline
}

#[test]
fn binding_drift_and_unavailable_whole_target_stop_sampling() {
    let fixture = Fixture::new();
    let mut source = source(&fixture.options());
    assert!(source.sample().fatal.is_none());
    fixture.membership("0::/foreign\n");
    assert!(matches!(source.sample().fatal, Some(Error::Read(ReadError::IdentityChanged(_)))));
    fixture.membership("0::/helper\n");
    let path = fixture.0.join("cgroup/helper");
    fs::rename(&path, fixture.0.join("cgroup/old-helper")).unwrap();
    fs::create_dir(&path).unwrap();
    assert!(matches!(source.sample().fatal, Some(Error::Read(ReadError::IdentityChanged(_)))));
    fs::remove_dir(&path).unwrap();
    assert_eq!(source.sample().fatal, Some(Error::Read(ReadError::Missing("cgroup directory"))));
}

#[test]
fn no_activation_or_reader_work_is_allowed_on_tokio_executor() {
    let fixture = Fixture::new();
    let (control, task, _samples) =
        prepare_with(fixture.options(), Box::new(|_| panic!("must not read on executor"))).unwrap();
    control.activate("fixture").unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
    assert_eq!(runtime.block_on(async { task.run() }).end, End::WrongExecutor);
}

#[test]
fn daemon_error_stops_never_activated_worker_without_hiding_original_error() {
    let fixture = Fixture::new();
    let (control, task, _samples) = prepare_with(
        fixture.options(),
        Box::new(|_| panic!("invalid config must not construct Reader")),
    )
    .unwrap();
    let worker = thread::spawn(move || task.run());
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let result = runtime
        .block_on(crate::daemon::run_with_sampling(&fixture.0.join("no-config.json"), control));
    assert!(result.is_err());
    assert_eq!(worker.join().unwrap().end, End::DaemonFailed);
}

#[test]
fn dropping_unpolled_daemon_future_stops_without_activation() {
    let fixture = Fixture::new();
    let (control, task, _samples) = prepare_with(
        fixture.options(),
        Box::new(|_| panic!("unpolled daemon must not initialize Reader")),
    )
    .unwrap();
    let worker = thread::spawn(move || task.run());
    let path = fixture.0.join("no-config.json");
    drop(crate::daemon::run_with_sampling(&path, control));
    assert_eq!(worker.join().unwrap().end, End::Cancelled);
}

#[test]
fn stop_racing_initialization_wins_without_an_acquisition() {
    let fixture = Fixture::new();
    let (entered_tx, entered_rx) = mpsc::sync_channel(1);
    let (release_tx, release_rx) = mpsc::sync_channel(1);
    let (control, task, _samples) = prepare_with(
        fixture.options(),
        Box::new(move |o| {
            entered_tx.send(()).unwrap();
            let _ = release_rx.recv();
            Ok(Box::new(source(o)))
        }),
    )
    .unwrap();
    thread::scope(|scope| {
        let worker = scope.spawn(move || task.run());
        let release = Release(Some(release_tx));
        control.activate("fixture").unwrap();
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        control.cancel();
        drop(release);
        let report = worker.join().unwrap();
        assert_eq!(report.end, End::Cancelled);
        assert_eq!(report.attempts, 0);
    });
}

struct BlockedSource {
    inner: KernelSource,
    entered: SyncSender<()>,
    release: Receiver<()>,
}
impl Source for BlockedSource {
    fn sample(&mut self) -> Acquisition {
        self.entered.send(()).unwrap();
        let _ = self.release.recv();
        self.inner.sample()
    }
}

// Test owner releases the controlled blocked read on every exit, including panic,
// then the lexical thread scope joins. No service task owns or joins the thread.
struct Release(Option<SyncSender<()>>);
impl Drop for Release {
    fn drop(&mut self) {
        if let Some(tx) = self.0.take() {
            let _ = tx.try_send(());
        }
    }
}

pub(crate) fn with_blocked_task(body: impl FnOnce(Control, Receiver<()>)) -> Report {
    let fixture = Fixture::new();
    let (entered_tx, entered_rx) = mpsc::sync_channel(1);
    let (release_tx, release_rx) = mpsc::sync_channel(1);
    let (control, task, _samples) = prepare_with(
        fixture.options(),
        Box::new(move |o| {
            Ok(Box::new(BlockedSource {
                inner: source(o),
                entered: entered_tx,
                release: release_rx,
            }))
        }),
    )
    .unwrap();
    thread::scope(|scope| {
        let worker = scope.spawn(move || task.run());
        let release = Release(Some(release_tx));
        body(control, entered_rx);
        assert!(!worker.is_finished(), "stop request must not pretend to cancel a blocked read");
        drop(release);
        worker.join().unwrap()
    })
}

#[test]
fn cancelled_daemon_guard_does_not_join_a_blocked_read() {
    let report = with_blocked_task(|control, entered| {
        let guard = control.guard();
        guard.activate("fixture");
        entered.recv_timeout(Duration::from_secs(2)).unwrap();
        drop(guard);
    });
    assert_eq!(report.end, End::Cancelled);
    assert_eq!(report.attempts, 1);
}

#[test]
fn reader_initialization_unavailability_is_explicit_not_a_fallback() {
    let fixture = Fixture::new();
    let calls = Arc::new(AtomicUsize::new(0));
    let called = calls.clone();
    let (report, samples) = run(
        fixture.options(),
        Box::new(move |_| {
            called.fetch_add(1, Ordering::SeqCst);
            Err(Error::Read(ReadError::Missing("clock time namespace")))
        }),
    );
    assert_eq!(
        report.end,
        End::Unavailable(Error::Read(ReadError::Missing("clock time namespace")))
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(report.attempts, 0);
    assert!(samples.is_empty());
}

#[cfg(target_os = "linux")]
#[test]
fn linux_self_sampling_retains_kernel_clock_or_explicit_unavailability() {
    fn getconf(name: &str) -> u64 {
        let value = std::process::Command::new("getconf").arg(name).output().unwrap();
        assert!(value.status.success());
        std::str::from_utf8(&value.stdout).unwrap().trim().parse().unwrap()
    }
    let membership = fs::read_to_string("/proc/self/cgroup").unwrap();
    let cgroup = membership.trim_end().strip_prefix("0::/").unwrap();
    let options = Options {
        run: "linux-self".into(),
        pid: std::process::id(),
        roots: Roots {
            proc: "/proc".into(),
            cgroup: "/sys/fs/cgroup".into(),
            sys_class_net: "/sys/class/net".into(),
        },
        units: KernelUnits::from_verified(getconf("CLK_TCK"), getconf("PAGESIZE")).unwrap(),
        cgroup: cgroup.into(),
        cadence: Duration::from_millis(5),
        duration: Duration::from_secs(5),
        attempts: 2,
        queue_samples: 2,
        activation_timeout: Duration::from_secs(1),
    };
    let expected = Reader::linux(options.roots.clone(), options.units);
    let (control, task, samples) = prepare(options).unwrap();
    control.activate("linux-self").unwrap();
    let report = thread::spawn(move || task.run()).join().unwrap();
    match expected {
        Ok(_) => {
            assert_eq!(report.end, End::Attempts);
            assert_eq!(report.attempts, 2);
            for sample in samples.try_iter() {
                let process = sample.process.unwrap();
                assert_eq!(
                    process.window.clock.origin(),
                    openswarm_diagnostics::ClockOrigin::LinuxMonotonic
                );
                assert!(process.window.clock.kernel_domain().is_some());
                assert!(sample.cgroup.unwrap().cpu.is_ok());
            }
            eprintln!("LINUX_SAMPLING_KERNEL_PATH_EXECUTED");
        }
        Err(error) => {
            assert_eq!(report.end, End::Unavailable(Error::Read(error)));
            assert_eq!(report.attempts, 0);
            assert!(samples.try_recv().is_err());
            eprintln!("LINUX_SAMPLING_KERNEL_PATH_UNAVAILABLE: {:?}", report.end);
        }
    }
}
