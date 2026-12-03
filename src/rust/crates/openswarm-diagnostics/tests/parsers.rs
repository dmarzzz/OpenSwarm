use openswarm_diagnostics::{
    parse, Error, KernelUnits, ResourceLimit, MAX_CPUS, MAX_DEVICES, MAX_FILE_BYTES, MAX_KEYS,
    MAX_LINES,
};

const STAT: &str = include_str!("fixtures/process-stat.txt");
const CPU: &str = include_str!("fixtures/cpu.stat");
const IO: &str = include_str!("fixtures/io.stat");
const PRESSURE: &str = include_str!("fixtures/pressure.txt");

#[test]
fn documented_kernel_examples_have_exact_units_and_device_keys() {
    let cpu = parse::host_cpu(include_str!("fixtures/proc-stat.txt")).unwrap();
    assert_eq!(
        (cpu.user_ticks, cpu.nice_ticks, cpu.softirq_ticks),
        (237902850, 368826709, 14507935)
    );
    let io = parse::cgroup_io(IO).unwrap();
    assert_eq!((io[0].major, io[0].minor, io[0].read_bytes), (8, 0, 90430464));
    assert_eq!(io[0].discard_bytes, Some(50331648));
    assert_eq!(io[1].write_ios, 353);
    let pressure = parse::pressure(PRESSURE).unwrap();
    assert_eq!(pressure.some.total_us, 0);
    assert!(pressure.full.is_some());
}

#[test]
fn process_stat_handles_nested_parentheses_spaces_and_newline_without_field_shift() {
    for comm in ["swarm", "swarm (nested)", "name) spaces)\nmore", "("] {
        let value = parse::process_stat(&STAT.replace("(swarm)", &format!("({comm})"))).unwrap();
        assert_eq!(
            (value.pid, value.start_ticks, value.user_ticks, value.system_ticks),
            (42, 5000, 120, 30)
        );
        assert_eq!((value.threads, value.virtual_bytes, value.rss_pages), (4, 104857600, 1234));
    }
    assert!(parse::process_stat("42 swarm S 1").is_err());
    assert!(parse::process_stat(&STAT.replace("104857600 1234", "104857600 -1")).is_err());
    assert!(parse::process_stat(&STAT.replace(" 120 30 ", " 18446744073709551616 30 ")).is_err());
}

#[test]
fn process_stat_byte_entry_preserves_bounds_and_rejects_invalid_pid_bytes() {
    let mut bytes = STAT.as_bytes().to_vec();
    bytes[0] = 0xff;
    assert_eq!(parse::process_stat_bytes(&bytes), Err(Error::Malformed("process stat PID")));
    assert_eq!(parse::process_stat_bytes(&[0]), Err(Error::Malformed("NUL in counter file")));
    assert_eq!(
        parse::process_stat_bytes(&vec![b'x'; MAX_FILE_BYTES + 1]),
        Err(Error::Limit("file bytes"))
    );
    assert_eq!(
        parse::process_stat_bytes(&vec![b'\n'; MAX_LINES + 1]),
        Err(Error::Limit("file lines"))
    );
}

#[test]
fn kernel_unit_conversion_has_no_hundred_hz_or_four_kib_assumption() {
    let units = KernelUnits::from_verified(250, 65536).unwrap();
    assert_eq!(units.ticks_to_ns(150).unwrap(), 600_000_000);
    assert_eq!(units.pages_to_bytes(1234).unwrap(), 80_871_424);
    assert_eq!(KernelUnits::from_verified(3, 1024).unwrap().ticks_to_ns(1).unwrap(), 333_333_333);
    assert!(KernelUnits::from_verified(0, 4096).is_err());
    assert!(KernelUnits::from_verified(100, 3000).is_err());
    assert_eq!(units.pages_to_bytes(u64::MAX), Err(Error::Overflow("RSS bytes")));
    assert_eq!(units.ticks_to_ns(u64::MAX), Err(Error::Overflow("CPU nanoseconds")));
}

#[test]
fn missing_throttling_is_unavailable_not_zero_and_partial_groups_refuse() {
    let value = parse::cgroup_cpu("usage_usec 5\nuser_usec 3\nsystem_usec 2\n").unwrap();
    assert_eq!(value.throttled_us, None);
    assert_eq!(
        parse::cgroup_cpu("user_usec 3\nsystem_usec 2\n"),
        Err(Error::Missing("usage_usec"))
    );
    assert!(
        parse::cgroup_cpu("usage_usec 5\nuser_usec 3\nsystem_usec 2\nnr_throttled 0\n").is_err()
    );
    assert!(parse::cgroup_cpu(&format!("{CPU}usage_usec 9\n")).is_err());
    assert_eq!(parse::cgroup_cpu(CPU).unwrap().throttled_us, Some(50000));
    assert!(parse::cgroup_cpu(
        &CPU.replace("core_sched.force_idle_usec", "core_sched/force_idle_usec")
    )
    .is_err());
}

#[test]
fn leaf_quota_and_effective_cpuset_remain_distinct() {
    assert_eq!(parse::leaf_cpu_max("max 100000\n").unwrap().quota_us, None);
    assert_eq!(parse::leaf_cpu_max("150000 100000").unwrap().quota_us, Some(150000));
    for bad in ["0 100000", "10000 0", "max", "max 10 extra", "-1 10"] {
        assert!(parse::leaf_cpu_max(bad).is_err());
    }
    assert_eq!(parse::effective_cpuset("0-2,5,8-9\n").unwrap(), [0, 1, 2, 5, 8, 9]);
    assert!(parse::effective_cpuset("\n").unwrap().is_empty());
    for bad in ["2-1", "0-2,2", "1,,2", "-1", "1-2-3", " 1, 2 "] {
        assert!(parse::effective_cpuset(bad).is_err());
    }
    assert_eq!(
        parse::effective_cpuset(&format!("0-{MAX_CPUS}")),
        Err(Error::Limit("CPU identifier"))
    );
}

#[test]
fn resource_limits_preserve_unlimited_zero_and_numeric_bounds() {
    assert_eq!(parse::resource_limit("max\n"), Ok(ResourceLimit::Unlimited));
    assert_eq!(parse::resource_limit("0\n"), Ok(ResourceLimit::Value(0)));
    assert_eq!(parse::resource_limit(&u64::MAX.to_string()), Ok(ResourceLimit::Value(u64::MAX)));
    for bad in ["", "MAX", "-1", "1.0", "1e2", "max 10", "max\n0", "\0"] {
        assert!(parse::resource_limit(bad).is_err(), "{bad:?}");
    }
    assert_eq!(
        parse::resource_limit("18446744073709551616"),
        Err(Error::Overflow("unsigned counter"))
    );
    assert_eq!(
        parse::resource_limit(&"9".repeat(MAX_FILE_BYTES + 1)),
        Err(Error::Limit("file bytes"))
    );
}

#[test]
fn psi_percent_and_optional_full_scope_are_explicit() {
    let value = parse::pressure("some total=123 avg300=99.99 avg10=12.34 avg60=0.00\n").unwrap();
    assert_eq!((value.some.total_us, value.some.avg10_percent), (123, 12.34));
    assert_eq!(value.full, None);
    for bad in ["NaN", "inf", "-1.00", "100.01", "0.0", "1e2", "1.000"] {
        assert!(parse::pressure(&PRESSURE.replace("avg10=0.00", &format!("avg10={bad}"))).is_err());
    }
    assert!(parse::pressure(&format!("{PRESSURE}{PRESSURE}")).is_err());
    assert!(parse::pressure("full avg10=0.00 avg60=0.00 avg300=0.00 total=1").is_err());
}

#[test]
fn memory_and_io_counters_are_not_interchangeable_or_defaulted() {
    let value = parse::host_memory(include_str!("fixtures/meminfo.txt")).unwrap();
    assert_eq!(value.total_bytes, 131_072_000 * 1024);
    assert_eq!(value.available_bytes, 65_536_000 * 1024);
    for bad in ["Active(anon", "Active()", "Active(anon)(file)", "Active)anon("] {
        assert!(parse::host_memory(
            &include_str!("fixtures/meminfo.txt").replace("Active(anon)", bad)
        )
        .is_err());
    }
    assert!(parse::host_memory(
        &include_str!("fixtures/meminfo.txt")
            .replace("MemTotal: 131072000 kB", "MemTotal: 131072000")
    )
    .is_err());
    assert!(parse::host_memory("MemTotal: 18446744073709551615 kB\n").is_err());
    let io = parse::process_io(include_str!("fixtures/process-io.txt")).unwrap();
    assert_eq!((io.write_chars, io.write_bytes, io.cancelled_write_bytes), (5000, 8192, 2048));
    assert!(parse::process_io("read_bytes: 0\n").is_err());
    let memory = parse::memory_stat("anon 512\nfile 2048\npgfault 99\n").unwrap();
    assert_eq!((memory.anon_bytes, memory.counters["pgfault"]), (512, 99));
    assert!(parse::memory_stat("anon 512\n").is_err());
    assert!(parse::cgroup_io("").unwrap().is_empty());
    assert!(parse::cgroup_io("8:0 rbytes=0 wbytes=0 rios=0\n").is_err());
    assert!(parse::cgroup_io(&format!("{IO}{IO}")).is_err());
}

#[test]
fn every_parser_enforces_byte_and_collection_bounds() {
    let huge = "9".repeat(MAX_FILE_BYTES + 1);
    assert_eq!(parse::scalar(&huge), Err(Error::Limit("file bytes")));
    assert!(parse::process_stat(&huge).is_err());
    assert!(parse::cgroup_cpu(&huge).is_err());
    assert!(parse::pressure(&huge).is_err());
    assert!(parse::cgroup_io(&huge).is_err());
    assert!(parse::host_cpu(&huge).is_err());
    assert!(parse::host_memory(&huge).is_err());
    assert!(parse::memory_stat(&huge).is_err());
    assert_eq!(
        parse::host_cpu(&"ignored 0\n".repeat(MAX_LINES + 1)),
        Err(Error::Limit("file lines"))
    );
    let keys: String = (0..=MAX_KEYS).map(|i| format!("key{i} 0\n")).collect();
    assert_eq!(parse::memory_stat(&keys), Err(Error::Limit("counter keys")));
    let devices: String =
        (0..=MAX_DEVICES).map(|i| format!("8:{i} rbytes=0 wbytes=0 rios=0 wios=0\n")).collect();
    assert_eq!(parse::cgroup_io(&devices), Err(Error::Limit("IO devices")));
}

#[test]
fn bounded_deterministic_mutation_corpus_never_panics() {
    // Mutation of complete known formats exercises delimiters, field counts, units and numeric
    // edges.
    for source in [STAT, CPU, IO, PRESSURE, include_str!("fixtures/meminfo.txt")] {
        for position in 0..source.len() {
            for byte in [0, b'-', b'9', b' ', b'\n', b'='] {
                let mut bytes = source.as_bytes().to_vec();
                bytes[position] = byte;
                let text = String::from_utf8(bytes).unwrap();
                assert!(std::panic::catch_unwind(|| {
                    let _ = parse::process_stat(&text);
                    let _ = parse::cgroup_cpu(&text);
                    let _ = parse::cgroup_io(&text);
                    let _ = parse::pressure(&text);
                    let _ = parse::host_memory(&text);
                })
                .is_ok());
            }
        }
    }
}
