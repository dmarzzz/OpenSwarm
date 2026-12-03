//! What machine a run ran on (#8 A5, `provenance.json`'s `host` block): the operating system and
//! its version, the kernel release, the architecture and the CPU, read once at the seal for the
//! development manifest and the native seal document. Every read is bounded in bytes and time; a
//! value that cannot be read is absent from the object, never guessed or null.
//!
//! Linux reads `/etc/os-release` and `/proc/cpuinfo`; macOS asks `sysctl` (a bounded child
//! process, [`command_output`]). The kernel release is `uname(2)` on both.

use std::{
    io::Read as _,
    path::Path,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

use serde_json::{Map, Value};

/// The most bytes read from a host file or a child's output.
pub const MAX_READ: u64 = 64 << 10;
/// How long a child process may take before it is killed.
pub const DEADLINE: Duration = Duration::from_secs(2);

/// The host block: `os`, `osVersion`, `kernel`, `arch`, `cpu`, `cpus`, each present only when
/// read.
pub fn facts() -> Value {
    let mut m = Map::new();
    m.insert("os".into(), std::env::consts::OS.into());
    if let Some(v) = os_version() {
        m.insert("osVersion".into(), v.into());
    }
    let release = rustix::system::uname().release().to_string_lossy().into_owned();
    if !release.is_empty() {
        m.insert("kernel".into(), release.into());
    }
    m.insert("arch".into(), std::env::consts::ARCH.into());
    let (cpu, cpus) = cpu();
    if let Some(c) = cpu {
        m.insert("cpu".into(), c.into());
    }
    if let Some(n) = cpus {
        m.insert("cpus".into(), n.into());
    }
    Value::Object(m)
}

/// The first line of `program args...`'s standard output, trimmed, when it exits 0 within
/// [`DEADLINE`] and its output fits in [`MAX_READ`] bytes; `None` otherwise. The child gets no
/// standard input, its standard error is discarded, and it is killed at the deadline.
pub fn command_output(program: &Path, args: &[&str]) -> Option<String> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let start = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break s,
            Ok(None) if start.elapsed() < DEADLINE => std::thread::sleep(Duration::from_millis(5)),
            // past the deadline, or the wait failed: never leave it running
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    };
    if !status.success() {
        return None;
    }
    // the child has exited: what it wrote is in the pipe, and the read is capped
    let mut out = Vec::new();
    child.stdout.take()?.take(MAX_READ).read_to_end(&mut out).ok()?;
    let text = String::from_utf8(out).ok()?;
    let first = text.lines().next()?.trim();
    (!first.is_empty()).then(|| first.to_string())
}

/// At most [`MAX_READ`] bytes of a text file.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))] // Linux reads; tested everywhere
fn read_text(path: &str) -> Option<String> {
    let mut out = Vec::new();
    std::fs::File::open(path).ok()?.take(MAX_READ).read_to_end(&mut out).ok()?;
    String::from_utf8(out).ok()
}

/// `PRETTY_NAME` of an os-release file's text, unquoted.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))] // Linux reads; tested everywhere
fn pretty_name(text: &str) -> Option<String> {
    let v = text.lines().find_map(|l| l.strip_prefix("PRETTY_NAME="))?.trim();
    let v = v.trim_matches('"').trim_matches('\'').trim();
    (!v.is_empty()).then(|| v.to_string())
}

/// The CPU model and the online logical CPU count from `/proc/cpuinfo`'s text: the first
/// `model name` (x86) and the number of `processor` lines.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))] // Linux reads; tested everywhere
fn cpuinfo(text: &str) -> (Option<String>, Option<u64>) {
    let field = |l: &str, key: &str| {
        let (k, v) = l.split_once(':')?;
        (k.trim() == key).then(|| v.trim().to_string()).filter(|v| !v.is_empty())
    };
    let model = text.lines().find_map(|l| field(l, "model name"));
    let n = text.lines().filter(|l| field(l, "processor").is_some()).count() as u64;
    (model, (n > 0).then_some(n))
}

#[cfg(target_os = "linux")]
fn os_version() -> Option<String> {
    pretty_name(&read_text("/etc/os-release")?)
}

#[cfg(target_os = "linux")]
fn cpu() -> (Option<String>, Option<u64>) {
    read_text("/proc/cpuinfo").map_or((None, None), |t| cpuinfo(&t))
}

#[cfg(target_os = "macos")]
fn sysctl(name: &str) -> Option<String> {
    command_output(Path::new("/usr/sbin/sysctl"), &["-n", name])
}

#[cfg(target_os = "macos")]
fn os_version() -> Option<String> {
    sysctl("kern.osproductversion").map(|v| format!("macOS {v}"))
}

#[cfg(target_os = "macos")]
fn cpu() -> (Option<String>, Option<u64>) {
    (sysctl("machdep.cpu.brand_string"), sysctl("hw.logicalcpu").and_then(|n| n.parse().ok()))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn os_version() -> Option<String> {
    None
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn cpu() -> (Option<String>, Option<u64>) {
    (None, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn os_release_pretty_name_is_unquoted() {
        let t = "NAME=\"Ubuntu\"\nPRETTY_NAME=\"Ubuntu 24.04.1 LTS\"\nID=ubuntu\n";
        assert_eq!(pretty_name(t).as_deref(), Some("Ubuntu 24.04.1 LTS"));
        assert_eq!(pretty_name("NAME=x\n"), None);
        assert_eq!(pretty_name("PRETTY_NAME=\"\"\n"), None);
    }

    #[test]
    fn cpuinfo_reads_the_model_and_counts_processors() {
        let t = "processor\t: 0\nmodel name\t: AMD EPYC 7543 32-Core Processor\n\nprocessor\t: 1\nmodel name\t: AMD EPYC 7543 32-Core Processor\n";
        assert_eq!(cpuinfo(t), (Some("AMD EPYC 7543 32-Core Processor".into()), Some(2)));
        // an arm64 cpuinfo names no model: absent, never guessed
        assert_eq!(cpuinfo("processor\t: 0\nCPU part\t: 0xd0c\n"), (None, Some(1)));
        assert_eq!(cpuinfo(""), (None, None));
    }

    #[test]
    fn facts_carry_os_and_arch_and_no_nulls() {
        let f = facts();
        assert_eq!(f["os"], std::env::consts::OS);
        assert_eq!(f["arch"], std::env::consts::ARCH);
        assert!(f.as_object().unwrap().values().all(|v| !v.is_null()));
    }

    #[test]
    fn a_command_past_its_deadline_is_killed_and_absent() {
        let t = Instant::now();
        assert_eq!(command_output(Path::new("/bin/sleep"), &["10"]), None);
        assert!(t.elapsed() < DEADLINE + Duration::from_secs(2));
        assert_eq!(
            command_output(Path::new("/bin/echo"), &["v1.2.3", "x"]).as_deref(),
            Some("v1.2.3 x")
        );
        assert_eq!(command_output(Path::new("/nonexistent/x"), &[]), None);
        assert_eq!(command_output(Path::new("/usr/bin/false"), &[]), None);
    }
}
