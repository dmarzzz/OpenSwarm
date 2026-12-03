//! The only `unsafe` in the sandbox crate: signalling a sandbox's processes, asking whether they
//! are gone, and the effective uid.
#![allow(unsafe_code)]

/// Send `sig` to every process in group `pgid`. False when the group is empty (ESRCH).
pub fn signal_group(pgid: u32, sig: i32) -> bool {
    let Ok(pgid) = i32::try_from(pgid) else { return false };
    if pgid <= 1 {
        return false;
    }
    // SAFETY: kill with integer arguments only; a negative pid names the process group.
    unsafe { libc::kill(-pgid, sig) == 0 }
}

/// Whether any process is left in group `pgid` (signal 0 checks without sending; only ESRCH means
/// empty).
pub fn group_alive(pgid: u32) -> bool {
    signal_group(pgid, 0) || std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

/// The effective uid of this process.
pub fn euid() -> u32 {
    // SAFETY: geteuid has no preconditions and cannot fail.
    unsafe { libc::geteuid() }
}

/// Bytes available to an unprivileged writer on the filesystem holding `path` (`statvfs`).
pub fn free_bytes(path: &std::path::Path) -> std::io::Result<u64> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(path.as_os_str().as_bytes())?;
    // SAFETY: statvfs is plain data; all-zero is a valid value to be overwritten.
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: `c` is NUL-terminated and `st` a valid out pointer, both alive for the call.
    if unsafe { libc::statvfs(c.as_ptr(), &mut st) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // Field widths differ by platform (u32 on macOS, u64 on Linux x86-64).
    #[allow(clippy::useless_conversion)]
    let (avail, frsize) = (u64::from(st.f_bavail), u64::from(st.f_frsize));
    Ok(avail.saturating_mul(frsize))
}

pub const SIGTERM: i32 = libc::SIGTERM;
pub const SIGKILL: i32 = libc::SIGKILL;

/// A Linux process reference immune to PID reuse.
#[derive(Debug)]
pub struct PidFd(std::os::fd::OwnedFd);

impl PidFd {
    /// Duplicate a descriptor from this exact process, never from a reused numeric PID.
    #[cfg(target_os = "linux")]
    pub fn duplicate(&self, target: i32) -> std::io::Result<std::os::fd::OwnedFd> {
        use std::os::fd::{AsRawFd, FromRawFd};
        // SAFETY: the kernel resolves target in the process pinned by this owned pidfd.
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_getfd, self.0.as_raw_fd(), target, 0) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: a successful syscall returns a new descriptor owned by this caller.
        Ok(unsafe { std::os::fd::OwnedFd::from_raw_fd(fd as i32) })
    }

    #[cfg(not(target_os = "linux"))]
    pub fn duplicate(&self, _: i32) -> std::io::Result<std::os::fd::OwnedFd> {
        Err(std::io::Error::other("pidfd_getfd requires Linux"))
    }

    #[cfg(target_os = "linux")]
    pub fn open(pid: u32) -> std::io::Result<Self> {
        use std::os::fd::FromRawFd;
        // SAFETY: integer PID/flags; a successful syscall yields one owned fd.
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: the descriptor is newly allocated and owned by this wrapper.
        Ok(Self(unsafe { std::os::fd::OwnedFd::from_raw_fd(fd as i32) }))
    }

    #[cfg(not(target_os = "linux"))]
    pub fn open(_: u32) -> std::io::Result<Self> {
        Err(std::io::Error::other("pidfd requires Linux"))
    }

    #[cfg(target_os = "linux")]
    pub fn signal(&self, signal: i32) -> std::io::Result<()> {
        use std::os::fd::AsRawFd;
        // SAFETY: valid owned pidfd, integer signal and null optional siginfo.
        let result = unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                self.0.as_raw_fd(),
                signal,
                std::ptr::null::<libc::siginfo_t>(),
                0,
            )
        };
        if result < 0 && std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH) {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }

    #[cfg(not(target_os = "linux"))]
    pub fn signal(&self, _: i32) -> std::io::Result<()> {
        Err(std::io::Error::other("pidfd requires Linux"))
    }

    pub fn exited(&self) -> std::io::Result<bool> {
        use std::os::fd::AsRawFd;
        let mut descriptor =
            libc::pollfd { fd: self.0.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        // SAFETY: descriptor points to one initialized pollfd for this owned fd.
        let result = unsafe { libc::poll(&mut descriptor, 1, 0) };
        if result < 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(result > 0 && descriptor.revents & libc::POLLIN != 0)
    }
}

/// Bind-mount the file open as `source` onto the existing empty file `target`, then remount the
/// bind read-only, nosuid, nodev and noexec. The source is named through `/proc/self/fd`, so the
/// mounted inode is the descriptor's, never whatever its path names by now.
#[cfg(target_os = "linux")]
pub fn bind_readonly(
    source: &impl std::os::fd::AsRawFd,
    target: &std::path::Path,
) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let from = std::ffi::CString::new(format!("/proc/self/fd/{}", source.as_raw_fd()))?;
    let to = std::ffi::CString::new(target.as_os_str().as_bytes())?;
    let none = std::ptr::null();
    // SAFETY: NUL-terminated paths alive for the call; a bind and a remount take no fstype or data.
    if unsafe { libc::mount(from.as_ptr(), to.as_ptr(), none, libc::MS_BIND, std::ptr::null()) } !=
        0
    {
        return Err(std::io::Error::last_os_error());
    }
    let flags = libc::MS_REMOUNT |
        libc::MS_BIND |
        libc::MS_RDONLY |
        libc::MS_NOSUID |
        libc::MS_NODEV |
        libc::MS_NOEXEC;
    // SAFETY: as above.
    if unsafe { libc::mount(none, to.as_ptr(), none, flags, std::ptr::null()) } != 0 {
        let error = std::io::Error::last_os_error();
        let _detached = detach(target);
        return Err(error);
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
pub fn bind_readonly(_: &impl std::os::fd::AsRawFd, _: &std::path::Path) -> std::io::Result<()> {
    Err(std::io::Error::other("bind mounts require Linux"))
}

/// Lazily unmount `target` without following a final symlink. False when nothing was mounted
/// there (EINVAL) or the path is gone (ENOENT).
#[cfg(target_os = "linux")]
pub fn detach(target: &std::path::Path) -> std::io::Result<bool> {
    use std::os::unix::ffi::OsStrExt;
    let to = std::ffi::CString::new(target.as_os_str().as_bytes())?;
    // SAFETY: NUL-terminated path alive for the call, integer flags.
    if unsafe { libc::umount2(to.as_ptr(), libc::MNT_DETACH | libc::UMOUNT_NOFOLLOW) } == 0 {
        return Ok(true);
    }
    let error = std::io::Error::last_os_error();
    match error.raw_os_error() {
        Some(libc::EINVAL) | Some(libc::ENOENT) => Ok(false),
        _ => Err(error),
    }
}

#[cfg(not(target_os = "linux"))]
pub fn detach(_: &std::path::Path) -> std::io::Result<bool> {
    Ok(false)
}

/// Whether the filesystem view at `path` is mounted read-only (`statvfs` `ST_RDONLY`).
pub fn read_only(path: &std::path::Path) -> std::io::Result<bool> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(path.as_os_str().as_bytes())?;
    // SAFETY: statvfs is plain data; all-zero is a valid value to be overwritten.
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: `c` is NUL-terminated and `st` a valid out pointer, both alive for the call.
    if unsafe { libc::statvfs(c.as_ptr(), &mut st) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // Field widths differ by platform (u32 on macOS, u64 on Linux x86-64).
    #[allow(clippy::useless_conversion)]
    Ok(u64::from(st.f_flag) & u64::from(libc::ST_RDONLY) != 0)
}
