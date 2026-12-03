//! One thread owns every `waitpid` in init (it is a subreaper, `main.rs`): exit statuses are kept
//! by pid and handed to whoever asks, so the runner's wait, an episode's wait and the orphan
//! reaping never race each other.

use crate::sys;
use std::{
    collections::BTreeMap,
    sync::{Arc, Condvar, Mutex, OnceLock},
    time::{Duration, Instant},
};

#[derive(Default)]
struct State {
    /// Raw wait statuses by pid, until taken.
    statuses: BTreeMap<i32, i32>,
    /// Pids nobody waits for (orphans of the agent tree): counted, not kept.
    orphans: u64,
    /// Pids a caller has declared interest in.
    wanted: Vec<i32>,
}

type Shared = Arc<(Mutex<State>, Condvar)>;

fn shared() -> &'static Shared {
    static S: OnceLock<Shared> = OnceLock::new();
    S.get_or_init(|| Arc::new((Mutex::new(State::default()), Condvar::new())))
}

/// Start the reaper thread. Off Linux it ends at once (`wait_any` is unsupported) and every wait
/// times out.
pub fn start() {
    let s = shared().clone();
    let _ = std::thread::Builder::new().name("reaper".into()).spawn(move || {
        loop {
            match sys::wait_any() {
                Ok((pid, status)) => {
                    let mut st = s.0.lock().unwrap_or_else(|e| e.into_inner());
                    if st.wanted.contains(&pid) {
                        st.statuses.insert(pid, status);
                    } else {
                        st.orphans += 1;
                    }
                    s.1.notify_all();
                }
                Err(e) if e.raw_os_error() == Some(libc::ECHILD) => {
                    // no children right now: wait for one to appear rather than spin
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(_) => return,
            }
        }
    });
}

/// Declare interest in `pid` before it can exit (right after the fork).
pub fn want(pid: i32) {
    let s = shared();
    s.0.lock().unwrap_or_else(|e| e.into_inner()).wanted.push(pid);
}

/// The raw status of `pid` if it has exited, taken once.
pub fn take(pid: i32) -> Option<i32> {
    let s = shared();
    s.0.lock().unwrap_or_else(|e| e.into_inner()).statuses.remove(&pid)
}

/// Wait up to `limit` for `pid` to exit; its raw status, taken once.
pub fn wait(pid: i32, limit: Duration) -> Option<i32> {
    let s = shared();
    let end = Instant::now() + limit;
    let mut st = s.0.lock().unwrap_or_else(|e| e.into_inner());
    loop {
        if let Some(x) = st.statuses.remove(&pid) {
            return Some(x);
        }
        let left = end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return None;
        }
        st = s.1.wait_timeout(st, left).unwrap_or_else(|e| e.into_inner()).0;
    }
}

/// Orphans reaped so far (the agent tree's escapees and the probes' children).
#[allow(dead_code)]
pub fn orphans() -> u64 {
    shared().0.lock().unwrap_or_else(|e| e.into_inner()).orphans
}

/// Exit code and signal of a raw wait status.
pub fn decode(status: i32) -> (Option<i32>, Option<i32>) {
    use std::os::unix::process::ExitStatusExt;
    let st = std::process::ExitStatus::from_raw(status);
    (st.code(), st.signal())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn statuses_are_kept_for_wanted_pids_and_taken_once() {
        let s = shared();
        {
            let mut st = s.0.lock().unwrap();
            st.wanted.push(4242);
            st.statuses.insert(4242, 9);
        }
        assert_eq!(wait(4242, Duration::from_millis(10)), Some(9));
        assert_eq!(wait(4242, Duration::from_millis(10)), None, "taken once");
        assert_eq!(take(4243), None);
        assert_eq!(decode(0), (Some(0), None));
        assert_eq!(decode(9), (None, Some(9)));
        assert_eq!(decode(3 << 8), (Some(3), None));
    }
}
