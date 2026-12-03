use openswarm_diagnostics::{Clock, ClockOrigin};

#[test]
fn private_clock_labels_and_clone_compatibility_are_explicit() {
    let clock = Clock::new();
    assert_eq!(clock.origin(), ClockOrigin::PrivateInstant);
    assert!(clock.kernel_domain().is_none());
    assert!(clock.same_domain(&clock.clone()));
    assert!(!clock.same_domain(&Clock::new()));
    assert!(clock.now_ns().unwrap() <= clock.now_ns().unwrap());
}

#[cfg(not(target_os = "linux"))]
#[test]
fn unsupported_host_cannot_create_a_linux_clock() {
    assert!(matches!(
        Clock::linux_monotonic(),
        Err(openswarm_diagnostics::Error::UnsupportedPlatform)
    ));
}

#[cfg(target_os = "linux")]
mod linux {
    use std::{
        io::Read,
        process::{Child, Command, Stdio},
        thread,
        time::{Duration, Instant},
    };

    use openswarm_diagnostics::{
        interval,
        read::{Reader, Roots},
        Error, KernelUnits,
    };

    use super::*;

    fn reader() -> Reader {
        let getconf = |key| {
            let output = Command::new("getconf").arg(key).output().unwrap();
            assert!(output.status.success());
            String::from_utf8(output.stdout).unwrap().trim().parse().unwrap()
        };
        Reader::linux(
            Roots {
                proc: "/proc".into(),
                cgroup: "/sys/fs/cgroup".into(),
                sys_class_net: "/sys/class/net".into(),
            },
            KernelUnits::from_verified(getconf("CLK_TCK"), getconf("PAGESIZE")).unwrap(),
        )
        .unwrap()
    }

    #[test]
    fn independent_linux_readers_share_the_verified_kernel_origin() {
        let clock = Clock::linux_monotonic().unwrap();
        assert_eq!(clock.origin(), ClockOrigin::LinuxMonotonic);
        assert!(!clock.same_domain(&Clock::new()));
        let first = reader().process(std::process::id()).unwrap();
        let second = reader().process(std::process::id()).unwrap();
        assert!(clock.same_domain(&first.window.clock));
        assert!(first.window.clock.same_domain(&second.window.clock));
        let domain = first.window.clock.kernel_domain().unwrap();
        assert_eq!(domain.boot_id(), first.identity.boot_id);
        assert!(interval::process_cpu(&first, &second).is_ok());
        let mut private = second;
        private.stat.window.clock = Clock::new();
        assert_eq!(interval::process_cpu(&first, &private), Err(Error::ClockDomain));
    }

    // Invoked as a separate process by the parent test and the independent Linux receipt.
    #[test]
    #[ignore = "subprocess entry point; exercised by separate_process_clock_is_inside_parent_bracket"]
    fn clock_child_probe() {
        let clock = Clock::linux_monotonic().unwrap();
        let start = clock.now_ns().unwrap();
        let sample = reader().host().unwrap();
        let end = clock.now_ns().unwrap();
        assert!(clock.same_domain(&sample.window.clock));
        assert!(start <= sample.window.start_ns && sample.window.end_ns <= end);
        let domain = clock.kernel_domain().unwrap();
        println!(
            "\nCLOCK {} {} {} {} {} {} {}",
            domain.boot_id(),
            domain.namespace_device(),
            domain.namespace_inode(),
            start,
            sample.window.start_ns,
            sample.window.end_ns,
            end
        );
    }

    struct OwnedChild(Child);

    impl Drop for OwnedChild {
        fn drop(&mut self) {
            if self.0.try_wait().ok().flatten().is_none() {
                let _ = self.0.kill();
                // The fixture creates no descendants. Preserve the original assertion if
                // reaping fails, but never silently report successful child cleanup.
                let stop = Instant::now() + Duration::from_secs(2);
                loop {
                    match self.0.try_wait() {
                        Ok(Some(_)) => break,
                        _ if Instant::now() >= stop => {
                            eprintln!("owned clock-test child cleanup failed");
                            std::process::abort();
                        }
                        _ => thread::sleep(Duration::from_millis(5)),
                    }
                }
            }
        }
    }

    #[test]
    fn separate_process_clock_is_inside_parent_bracket() {
        let clock = Clock::linux_monotonic().unwrap();
        let before = clock.now_ns().unwrap();
        let mut child = OwnedChild(
            Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "linux::clock_child_probe", "--ignored", "--nocapture"])
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        let status = loop {
            if let Some(status) = child.0.try_wait().unwrap() {
                break status;
            }
            assert!(Instant::now() < deadline, "clock child exceeded deadline");
            thread::sleep(Duration::from_millis(5));
        };
        let after = clock.now_ns().unwrap();
        assert!(status.success());
        let mut output = String::new();
        child.0.stdout.take().unwrap().take(4097).read_to_string(&mut output).unwrap();
        assert!(output.len() <= 4096);
        let lines: Vec<_> = output.lines().filter(|s| s.starts_with("CLOCK ")).collect();
        assert_eq!(lines.len(), 1, "{output}");
        let fields: Vec<_> = lines[0].split_whitespace().collect();
        assert_eq!(fields.len(), 8);
        let domain = clock.kernel_domain().unwrap();
        assert_eq!(fields[1], domain.boot_id());
        assert_eq!(fields[2].parse::<u64>().unwrap(), domain.namespace_device());
        assert_eq!(fields[3].parse::<u64>().unwrap(), domain.namespace_inode());
        let stamps: Vec<u64> = fields[4..].iter().map(|v| v.parse().unwrap()).collect();
        assert!(before <= stamps[0] && stamps[3] <= after, "{before} {stamps:?} {after}");
        assert!(stamps.windows(2).all(|w| w[0] <= w[1]));
    }
}
