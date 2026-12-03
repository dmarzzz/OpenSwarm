//! The only `unsafe` in `swarm`: the runner's self-hardening after exec (`docs/RUST_GUEST.md` §5).
//! The runner's seccomp policy forbids `execve`, so init cannot apply it before exec; `swarm run`
//! applies it itself, to every thread (`SECCOMP_FILTER_FLAG_TSYNC`), with `PR_SET_DUMPABLE 0`, as
//! its first act. Off Linux these fail with `Unsupported`, so the pure parts still build on a Mac.
#![allow(unsafe_code)]

#[cfg(target_os = "linux")]
mod imp {
    use crate::seccomp::Insn;
    use std::io;

    /// `PR_SET_DUMPABLE 0`: the runner's `/proc/<pid>/*` become root-owned, so uid agent cannot
    /// read or trace it.
    pub fn set_dumpable_off() -> io::Result<()> {
        // SAFETY: prctl with integer arguments only.
        let r = unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) };
        if r < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    /// Apply `filter` to every thread of this process. `PR_SET_NO_NEW_PRIVS` must already be set
    /// (init set it before exec); the filter is installed with the thread-sync flag so no
    /// thread is left unfiltered.
    pub fn apply_filter_tsync(filter: &[Insn]) -> io::Result<()> {
        let prog = libc::sock_fprog {
            len: filter.len() as u16,
            filter: filter.as_ptr() as *mut libc::sock_filter,
        };
        // SAFETY: a valid program pointer and length; TSYNC returns the id of a thread that refused
        // (positive).
        let r = unsafe {
            libc::syscall(
                libc::SYS_seccomp,
                libc::SECCOMP_SET_MODE_FILTER,
                libc::SECCOMP_FILTER_FLAG_TSYNC,
                &prog,
            )
        };
        if r == 0 {
            Ok(())
        } else if r < 0 {
            Err(io::Error::last_os_error())
        } else {
            Err(io::Error::other(format!("thread {r} refused the filter")))
        }
    }
}

#[cfg(not(target_os = "linux"))]
mod imp {
    use crate::seccomp::Insn;
    use std::io;
    pub fn set_dumpable_off() -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }
    pub fn apply_filter_tsync(_: &[Insn]) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }
}

/// Self-harden the runner: `PR_SET_DUMPABLE 0`, then the runner seccomp filter on every thread.
/// Called before the runner opens any socket. An error is fatal to the runner (it must not run
/// unconfined).
pub fn self_harden() -> Result<(), String> {
    let arch = crate::seccomp::Arch::native().ok_or("unsupported architecture")?;
    imp::set_dumpable_off().map_err(|e| format!("PR_SET_DUMPABLE: {e}"))?;
    let filter = crate::seccomp::build(arch, crate::seccomp::Role::Runner);
    imp::apply_filter_tsync(&filter).map_err(|e| format!("seccomp: {e}"))
}

/// SIGKILL every process in group `pgid`. Retained for the legacy `process` provider rehearsal; a
/// guest episode's cohort is killed by init's cgroup, not here.
#[allow(dead_code)]
pub fn kill_group(pgid: u32) {
    if let Ok(pgid) = i32::try_from(pgid) &&
        pgid > 1
    {
        // SAFETY: kill with integer arguments only; a negative pid names the process group.
        #[cfg(target_os = "linux")]
        unsafe {
            libc::kill(-pgid, libc::SIGKILL);
        }
        #[cfg(not(target_os = "linux"))]
        let _ = pgid;
    }
}
