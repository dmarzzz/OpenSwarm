//! Cohort kill (P10) and the `/proc` scan behind every proof: every process of a uid dies, and we
//! prove none is left. A `/proc` that cannot be read is an evidence failure (`docs/RUST_GUEST.md`
//! §3.4), never an empty cohort.

use crate::sys;
use std::time::Duration;

/// True when a `/proc/<pid>/status` belongs to `uid` (real, effective, saved or fs) and is not
/// already a zombie.
pub fn is_live_of(status: &str, uid: u32) -> bool {
    let zombie = status.lines().any(|l| l.starts_with("State:") && l.contains('Z'));
    let of_uid = status
        .lines()
        .find_map(|l| l.strip_prefix("Uid:"))
        .is_some_and(|ids| ids.split_whitespace().any(|id| id.parse() == Ok(uid)));
    of_uid && !zombie
}

/// Live pids of `uid` now. A process that vanished between the listing and its status read is not
/// live; any other read failure is an error, so a scan never passes on what it could not see.
pub fn pids_of(uid: u32) -> Result<Vec<i32>, String> {
    let me = std::process::id() as i32;
    let d = std::fs::read_dir("/proc").map_err(|e| format!("/proc: {e}"))?;
    let mut out = Vec::new();
    for e in d {
        let e = e.map_err(|e| format!("/proc: {e}"))?;
        let Some(p) = e.file_name().to_str().and_then(|n| n.parse::<i32>().ok()) else { continue };
        if p == me {
            continue;
        }
        match std::fs::read_to_string(format!("/proc/{p}/status")) {
            Ok(s) if is_live_of(&s, uid) => out.push(p),
            Ok(_) => {}
            Err(e)
                if e.kind() == std::io::ErrorKind::NotFound ||
                    e.raw_os_error() == Some(libc::ESRCH) => {}
            Err(e) => return Err(format!("/proc/{p}/status: {e}")),
        }
    }
    Ok(out)
}

/// SIGKILL every process of `uid`, scanning again until a scan finds none (a forking process loses
/// the race within a few passes; nproc bounds it). Zombies are not live (`is_live_of`); the reaper
/// thread collects them. Returns `(killed, survivors)`: how many distinct processes were signalled,
/// and how many are still alive after the last pass; `Err` when a scan could not be trusted.
pub fn kill_all(uid: u32) -> Result<(u64, u64), String> {
    let mut killed = std::collections::BTreeSet::new();
    for pass in 0..200 {
        let pids = pids_of(uid)?;
        if pids.is_empty() {
            return Ok((killed.len() as u64, 0));
        }
        for p in pids {
            let _ = sys::kill9(p);
            killed.insert(p);
        }
        if pass > 2 {
            // Give the kernel a moment to tear down what it is already killing.
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    Ok((killed.len() as u64, pids_of(uid)?.len() as u64))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_matching() {
        let s = "Name:\tsh\nState:\tS (sleeping)\nUid:\t1000\t1000\t1000\t1000\n";
        assert!(is_live_of(s, 1000));
        assert!(!is_live_of(s, 0));
        assert!(
            is_live_of("State:\tR (running)\nUid:\t0\t1000\t0\t0\n", 1000),
            "a setuid-style split still counts"
        );
        assert!(!is_live_of("State:\tZ (zombie)\nUid:\t1000\t1000\t1000\t1000\n", 1000));
        assert!(!is_live_of("Name:\tkthreadd\n", 1000));
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn no_proc_is_an_error_not_an_empty_cohort() {
        assert!(pids_of(1000).unwrap_err().starts_with("/proc"));
        assert!(kill_all(1000).is_err());
    }
}
