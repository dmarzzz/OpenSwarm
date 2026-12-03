//! The `unsafe` the host rehearsal needs: killing a client's whole process group when its episode
//! ends. Only [`crate::rehearsal`] (`swarm rehearse`, the trusted unsandboxed `process` provider)
//! uses it; the native runner's cohort is killed by `swarm-init`'s cgroup instead.
#![allow(unsafe_code)]

/// SIGKILL every process in group `pgid` (a client started with `process_group(0)`). Errors
/// (already gone) are ignored.
pub fn kill_group(pgid: u32) {
    if let Ok(pgid) = i32::try_from(pgid) &&
        pgid > 1
    {
        // SAFETY: kill with integer arguments only; a negative pid names the process group.
        unsafe {
            libc::kill(-pgid, libc::SIGKILL);
        }
    }
}
