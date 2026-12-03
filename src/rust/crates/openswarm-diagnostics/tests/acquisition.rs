#![cfg(unix)]

use std::{
    fs,
    os::unix::fs::symlink,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

use openswarm_diagnostics::{
    interval,
    read::{Reader, Roots},
    Clock, ClockOrigin, Error, KernelUnits, Measured, ResourceLimit, Window, MAX_FILE_BYTES,
};

static NEXT: AtomicU64 = AtomicU64::new(0);
const BOOT: &str = "b26db191-eec3-4ea0-8b05-954895d29103\n";
const STAT: &str = include_str!("fixtures/process-stat.txt");
const CPU: &str = include_str!("fixtures/cpu.stat");
const PRESSURE: &str = include_str!("fixtures/pressure.txt");

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        let unique = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!(
            "openswarm-diag-{}-{unique}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&root).unwrap();
        let result = Self(root);
        result.put("proc/sys/kernel/random/boot_id", BOOT);
        result.put("proc/42/stat", STAT);
        result.put("proc/42/io", include_str!("fixtures/process-io.txt"));
        result.put("proc/stat", include_str!("fixtures/proc-stat.txt"));
        result.put("proc/meminfo", include_str!("fixtures/meminfo.txt"));
        for kind in ["cpu", "memory", "io"] {
            result.put(&format!("proc/pressure/{kind}"), PRESSURE);
        }
        result.cgroup_files("cgroup/run/agent");
        result.put("net/bench0/ifindex", "7\n");
        result.put("net/bench0/statistics/rx_bytes", "1000\n");
        result.put("net/bench0/statistics/tx_bytes", "2000\n");
        fs::create_dir_all(result.0.join("proc/self/ns")).unwrap();
        symlink("net:[12345]", result.0.join("proc/self/ns/net")).unwrap();
        result
    }

    fn cgroup_files(&self, at: &str) {
        for (name, value) in [
            ("cpu.stat", CPU),
            ("cpu.max", "150000 100000\n"),
            ("cpuset.cpus.effective", "0-2,5\n"),
            ("memory.current", "10000\n"),
            ("memory.peak", "20000\n"),
            ("memory.max", "max\n"),
            ("memory.high", "15000\n"),
            ("pids.current", "6\n"),
            ("pids.max", "128\n"),
            ("memory.stat", "anon 4000\nfile 5000\npgfault 90\n"),
            ("cpu.pressure", PRESSURE),
            ("memory.pressure", PRESSURE),
            ("io.pressure", PRESSURE),
            ("io.stat", include_str!("fixtures/io.stat")),
        ] {
            self.put(&format!("{at}/{name}"), value);
        }
    }

    fn put(&self, path: &str, data: &str) {
        let path = self.0.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, data).unwrap();
    }

    fn roots(&self) -> Roots {
        Roots {
            proc: self.0.join("proc"),
            cgroup: self.0.join("cgroup"),
            sys_class_net: self.0.join("net"),
        }
    }

    fn reader(&self) -> Reader {
        Reader::fixture_roots(self.roots(), KernelUnits::from_verified(250, 65536).unwrap())
            .unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

fn at<T>(sample: &mut Measured<T>, clock: &Clock, start: u64, end: u64) {
    sample.window = Window::new(clock.clone(), start, end).unwrap();
}

#[test]
fn acquisition_retains_units_identity_and_individual_read_windows() {
    let fixture = Fixture::new();
    let reader = fixture.reader();
    let process = reader.process(42).unwrap();
    assert_eq!(process.window.clock.origin(), ClockOrigin::PrivateInstant);
    assert!(process.window.clock.kernel_domain().is_none());
    assert_eq!(process.identity.boot_id, BOOT.trim());
    assert_eq!((process.identity.pid, process.identity.start_ticks), (42, 5000));
    assert_eq!(process.rss_bytes, 80_871_424);
    assert!(process.window.start_ns <= process.stat.window.start_ns);
    assert!(process.stat.window.end_ns <= process.io.as_ref().unwrap().window.start_ns);
    assert!(process.io.as_ref().unwrap().window.end_ns <= process.window.end_ns);
    let group = reader.cgroup(Path::new("run/agent")).unwrap();
    assert_eq!(group.leaf_cpu_max.unwrap().value.quota_us, Some(150000));
    assert_eq!(group.effective_cpuset.unwrap().value, [0, 1, 2, 5]);
    assert_eq!(group.memory_stat.unwrap().value.file_bytes, 5000);
    assert_eq!(group.memory_peak_bytes.unwrap().value, 20000);
    assert_eq!(group.leaf_memory_max_bytes.unwrap().value, ResourceLimit::Unlimited);
    assert_eq!(group.leaf_memory_high_bytes.unwrap().value, ResourceLimit::Value(15000));
    assert_eq!(group.pids_current.unwrap().value, 6);
    assert_eq!(group.leaf_pids_max.unwrap().value, ResourceLimit::Value(128));
    assert_eq!(reader.interface("bench0").unwrap().identity.network_namespace, "net:[12345]");
    assert!(reader.host().unwrap().memory.is_ok());
}

#[test]
fn leaf_limits_distinguish_missing_malformed_unlimited_and_zero() {
    let fixture = Fixture::new();
    let reader = fixture.reader();
    fs::remove_file(fixture.0.join("cgroup/run/agent/memory.max")).unwrap();
    fixture.put("cgroup/run/agent/memory.high", "0\n");
    fixture.put("cgroup/run/agent/pids.current", "max\n");
    fixture.put("cgroup/run/agent/pids.max", "max\n");
    let group = reader.cgroup(Path::new("run/agent")).unwrap();
    assert!(matches!(group.leaf_memory_max_bytes, Err(Error::Missing("memory.max"))));
    assert_eq!(group.leaf_memory_high_bytes.unwrap().value, ResourceLimit::Value(0));
    assert!(matches!(group.pids_current, Err(Error::Malformed("unsigned counter"))));
    assert_eq!(group.leaf_pids_max.unwrap().value, ResourceLimit::Unlimited);
}

#[cfg(target_os = "linux")]
#[test]
fn linux_reader_refuses_proc_root_with_different_boot() {
    let fixture = Fixture::new();
    assert!(matches!(
        Reader::linux(fixture.roots(), KernelUnits::from_verified(100, 4096).unwrap()),
        Err(Error::IdentityChanged("clock boot"))
    ));
}

#[test]
fn opaque_process_name_bytes_do_not_hide_cpu_rss_or_start_identity() {
    let fixture = Fixture::new();
    let reader = fixture.reader();
    let mut bytes = STAT.as_bytes().to_vec();
    let name = bytes.windows(5).position(|b| b == b"swarm").unwrap();
    bytes[name] = 0xff;
    fs::write(fixture.0.join("proc/42/stat"), &bytes).unwrap();
    let process = reader.process(42).unwrap();
    assert_eq!(process.identity.start_ticks, 5000);
    assert_eq!((process.stat.value.user_ticks, process.stat.value.system_ticks), (120, 30));
    assert_eq!(process.rss_bytes, 80_871_424);
    assert!(process.io.is_ok());
    let field = bytes.windows(5).position(|b| b == b"5000 ").unwrap();
    bytes[field] = 0xff;
    fs::write(fixture.0.join("proc/42/stat"), &bytes).unwrap();
    assert!(matches!(reader.process(42), Err(Error::Malformed("process stat fields"))));
}

#[test]
fn unavailable_malformed_and_oversized_fields_never_become_zero() {
    let fixture = Fixture::new();
    let reader = fixture.reader();
    fs::remove_file(fixture.0.join("proc/42/io")).unwrap();
    let process = reader.process(42).unwrap();
    assert!(matches!(process.io, Err(Error::Missing("process IO"))));
    fixture.put("cgroup/run/agent/cpu.stat", "usage_usec 10\nuser_usec 5\n");
    fs::remove_file(fixture.0.join("cgroup/run/agent/memory.peak")).unwrap();
    fixture.put("cgroup/run/agent/io.stat", &"x".repeat(MAX_FILE_BYTES + 1));
    let group = reader.cgroup(Path::new("run/agent")).unwrap();
    assert!(matches!(group.cpu, Err(Error::Missing("system_usec"))));
    assert!(matches!(group.memory_peak_bytes, Err(Error::Missing("memory.peak"))));
    assert!(matches!(group.io, Err(Error::Limit("io.stat"))));
    assert_eq!(group.memory_current_bytes.unwrap().value, 10000);
    assert!(matches!(reader.process(43), Err(Error::Missing("process directory"))));
    fixture.put("proc/42/stat", "43 (different) S 0");
    assert!(reader.process(42).is_err());
}

#[test]
fn explicit_entity_selection_rejects_path_escape_and_never_discovers_nics() {
    let fixture = Fixture::new();
    let reader = fixture.reader();
    for bad in ["../run", "/run/agent", "run/../agent", "."] {
        assert!(reader.cgroup(Path::new(bad)).is_err());
    }
    for bad in ["..", "../bench0", "", "a".repeat(16).as_str()] {
        assert!(reader.interface(bad).is_err());
    }
    assert!(reader.interface("unselected").is_err());
    let mut roots = fixture.roots();
    roots.proc = PathBuf::from("relative");
    assert!(Reader::fixture_roots(roots, KernelUnits::from_verified(100, 4096).unwrap()).is_err());
    #[cfg(not(target_os = "linux"))]
    assert!(matches!(
        Reader::linux(fixture.roots(), KernelUnits::from_verified(100, 4096).unwrap()),
        Err(Error::UnsupportedPlatform)
    ));
}

#[test]
fn process_cpu_uses_delta_over_elapsed_and_rejects_reused_identity_or_counter_reset() {
    let fixture = Fixture::new();
    let reader = fixture.reader();
    let mut before = reader.process(42).unwrap();
    fixture.put("proc/42/stat", &STAT.replace(" 120 30 ", " 320 80 "));
    let mut after = reader.process(42).unwrap();
    let clock = Clock::new();
    at(&mut before.stat, &clock, 0, 10_000_000);
    at(&mut after.stat, &clock, 1_000_000_000, 1_010_000_000);
    let rate = interval::process_cpu(&before, &after).unwrap();
    assert_eq!((rate.cpu_ns, rate.cores, rate.counter_quantum_ns), (1_000_000_000, 1.0, 4_000_000));
    assert!(rate.lower_cores < 1.0 && rate.upper_cores > 1.0);
    after.stat.value.user_ticks = 119;
    after.stat.value.system_ticks = 1000;
    assert_eq!(interval::process_cpu(&before, &after), Err(Error::CounterReset("process user")));
    after.identity.start_ticks += 1;
    assert!(matches!(interval::process_cpu(&before, &after), Err(Error::IdentityChanged(_))));
    after.identity = before.identity.clone();
    after.units = KernelUnits::from_verified(100, 65536).unwrap();
    assert!(matches!(interval::process_cpu(&before, &after), Err(Error::IdentityChanged(_))));
}

#[test]
fn process_io_does_not_subtract_cancellations_or_use_char_counts() {
    let fixture = Fixture::new();
    let reader = fixture.reader();
    let mut before = reader.process(42).unwrap();
    let mut after = before.clone();
    let clock = Clock::new();
    at(before.io.as_mut().unwrap(), &clock, 0, 0);
    at(after.io.as_mut().unwrap(), &clock, 1_000_000_000, 1_000_000_000);
    after.io.as_mut().unwrap().value.write_bytes += 1000;
    after.io.as_mut().unwrap().value.cancelled_write_bytes += 2000;
    assert_eq!(interval::process_io(&before, &after).unwrap().write_bytes.units_per_second, 1000.0);
    after.io = Err(Error::Missing("process IO"));
    assert!(matches!(interval::process_io(&before, &after), Err(Error::Missing("process IO"))));
}

#[test]
fn cgroup_rates_reject_inode_churn_missing_counters_and_device_set_changes() {
    let fixture = Fixture::new();
    let reader = fixture.reader();
    let mut before = reader.cgroup(Path::new("run/agent")).unwrap();
    let mut after = reader.cgroup(Path::new("run/agent")).unwrap();
    let clock = Clock::new();
    at(before.cpu.as_mut().unwrap(), &clock, 0, 0);
    at(after.cpu.as_mut().unwrap(), &clock, 1_000_000_000, 1_000_000_000);
    after.cpu.as_mut().unwrap().value.usage_us += 500000;
    after.cpu.as_mut().unwrap().value.user_us += 500000;
    assert_eq!(interval::cgroup_cpu(&before, &after).unwrap().cores, 0.5);
    after.cpu.as_mut().unwrap().value.throttled_us = None;
    assert_eq!(interval::cgroup_throttled(&before, &after), Err(Error::Missing("throttled_usec")));
    at(before.io.as_mut().unwrap(), &clock, 0, 0);
    at(after.io.as_mut().unwrap(), &clock, 1_000_000_000, 1_000_000_000);
    after.io.as_mut().unwrap().value[0].write_bytes += 4096;
    assert_eq!(interval::cgroup_io(&before, &after).unwrap()[0].bytes.write_bytes.delta, 4096);
    after.io.as_mut().unwrap().value.pop();
    assert_eq!(interval::cgroup_io(&before, &after), Err(Error::IdentityChanged("IO device set")));
    fs::rename(fixture.0.join("cgroup/run/agent"), fixture.0.join("cgroup/run/old-agent")).unwrap();
    fixture.cgroup_files("cgroup/run/agent");
    let replacement = reader.cgroup(Path::new("run/agent")).unwrap();
    assert_ne!(before.identity, replacement.identity);
    assert_eq!(interval::cgroup_cpu(&before, &replacement), Err(Error::IdentityChanged("cgroup")));
}

#[test]
fn host_busy_cpu_does_not_double_count_guest_or_treat_steal_as_cpu_used() {
    let fixture = Fixture::new();
    let reader = fixture.reader();
    let mut before = reader.host().unwrap();
    let mut after = before.clone();
    let clock = Clock::new();
    at(before.cpu.as_mut().unwrap(), &clock, 0, 0);
    at(after.cpu.as_mut().unwrap(), &clock, 1_000_000_000, 1_000_000_000);
    let cpu = &mut after.cpu.as_mut().unwrap().value;
    cpu.user_ticks += 125;
    cpu.guest_ticks += 100;
    cpu.steal_ticks += 125;
    cpu.iowait_ticks -= 1; // Kernel documents that iowait may decrease.
    assert_eq!(interval::host_cpu(&before, &after).unwrap().cores, 0.5);
    after.boot_id = "new-boot".to_owned();
    assert!(matches!(interval::host_cpu(&before, &after), Err(Error::IdentityChanged(_))));
}

#[test]
fn network_rx_tx_use_their_own_windows_and_incarnations() {
    let fixture = Fixture::new();
    let reader = fixture.reader();
    let mut before = reader.interface("bench0").unwrap();
    let mut after = before.clone();
    let clock = Clock::new();
    at(before.rx_bytes.as_mut().unwrap(), &clock, 0, 0);
    at(after.rx_bytes.as_mut().unwrap(), &clock, 1_000_000_000, 1_000_000_000);
    at(before.tx_bytes.as_mut().unwrap(), &clock, 0, 0);
    at(after.tx_bytes.as_mut().unwrap(), &clock, 2_000_000_000, 2_000_000_000);
    after.rx_bytes.as_mut().unwrap().value += 100;
    after.tx_bytes.as_mut().unwrap().value += 100;
    let rate = interval::interface_bytes(&before, &after).unwrap();
    assert_eq!((rate.rx_bytes.units_per_second, rate.tx_bytes.units_per_second), (100.0, 50.0));
    after.tx_bytes.as_mut().unwrap().value = 1;
    assert_eq!(
        interval::interface_bytes(&before, &after),
        Err(Error::CounterReset("interface TX"))
    );
    after.identity.network_namespace = "net:[6789]".to_owned();
    assert_eq!(
        interval::interface_bytes(&before, &after),
        Err(Error::IdentityChanged("interface"))
    );
}

#[test]
fn interval_refuses_overlapping_reversed_and_cross_domain_windows_without_overflow() {
    let clock = Clock::new();
    let first = Window::new(clock.clone(), 10, 20).unwrap();
    for (start, end) in [(0, 9), (15, 30), (20, 30)] {
        assert_eq!(
            interval::elapsed(&first, &Window::new(clock.clone(), start, end).unwrap()),
            Err(Error::ClockOrder)
        );
    }
    assert_eq!(
        interval::elapsed(&first, &Window::new(Clock::new(), 30, 40).unwrap()),
        Err(Error::ClockDomain)
    );
    assert!(Window::new(clock.clone(), 2, 1).is_err());
    let last = Window::new(clock, u64::MAX - 2, u64::MAX).unwrap();
    let elapsed = interval::elapsed(&first, &last).unwrap();
    assert_eq!(elapsed.maximum_ns, u64::MAX - 10);
}

#[test]
fn raw_pid_start_boot_and_network_replacements_are_not_joined() {
    let fixture = Fixture::new();
    let reader = fixture.reader();
    let process = reader.process(42).unwrap();
    fixture.put("proc/42/stat", &STAT.replace(" 5000 104857600 ", " 6000 104857600 "));
    let replacement = reader.process(42).unwrap();
    assert_ne!(process.identity, replacement.identity);
    assert!(matches!(
        interval::process_cpu(&process, &replacement),
        Err(Error::IdentityChanged(_))
    ));
    let network = reader.interface("bench0").unwrap();
    fixture.put("net/bench0/ifindex", "8\n");
    assert_eq!(
        interval::interface_bytes(&network, &reader.interface("bench0").unwrap()),
        Err(Error::IdentityChanged("interface"))
    );
    let host = reader.host().unwrap();
    fixture.put("proc/sys/kernel/random/boot_id", "b26db191-eec3-4ea0-8b05-954895d29104\n");
    assert!(matches!(
        interval::host_cpu(&host, &reader.host().unwrap()),
        Err(Error::IdentityChanged(_))
    ));
}

#[test]
fn interval_arithmetic_overflow_is_not_converted_to_a_rate() {
    let fixture = Fixture::new();
    let reader = fixture.reader();
    let mut before = reader.cgroup(Path::new("run/agent")).unwrap();
    let mut after = before.clone();
    let clock = Clock::new();
    at(before.cpu.as_mut().unwrap(), &clock, 0, 0);
    at(after.cpu.as_mut().unwrap(), &clock, 1_000_000_000, 1_000_000_000);
    after.cpu.as_mut().unwrap().value.usage_us = u64::MAX;
    assert_eq!(
        interval::cgroup_cpu(&before, &after),
        Err(Error::Overflow("cgroup CPU nanoseconds"))
    );
    let mut before = reader.process(42).unwrap();
    let mut after = before.clone();
    at(&mut before.stat, &clock, 0, 0);
    at(&mut after.stat, &clock, 1_000_000_000, 1_000_000_000);
    after.stat.value.user_ticks = u64::MAX;
    after.stat.value.system_ticks = u64::MAX;
    assert_eq!(interval::process_cpu(&before, &after), Err(Error::Overflow("counter delta sum")));
}

#[cfg(target_os = "linux")]
#[test]
fn live_linux_self_host_and_selected_loopback_acquisition() {
    // No fallback: failure of these local Linux prerequisites is a test failure.
    let verified = |key| {
        let output = std::process::Command::new("getconf").arg(key).output().unwrap();
        assert!(output.status.success());
        String::from_utf8(output.stdout).unwrap().trim().parse().unwrap()
    };
    let units = KernelUnits::from_verified(verified("CLK_TCK"), verified("PAGESIZE")).unwrap();
    let reader = Reader::linux(
        Roots {
            proc: "/proc".into(),
            cgroup: "/sys/fs/cgroup".into(),
            sys_class_net: "/sys/class/net".into(),
        },
        units,
    )
    .unwrap();
    assert_eq!(reader.process(std::process::id()).unwrap().identity.pid, std::process::id());
    let host = reader.host().unwrap();
    assert!(host.cpu.is_ok());
    assert!(host.memory.is_ok());
    assert!(reader.cgroup(Path::new("")).unwrap().cpu.is_ok());
    assert!(reader.interface("lo").unwrap().rx_bytes.is_ok());
}
