//! The only `unsafe` in `swarm-init`: thin wrappers over Linux syscalls that std does not expose.
//! Each wrapper checks the return value and turns it into an `io::Result`. Off Linux every call
//! fails with `Unsupported`, so the crate still builds and its pure parts test on a Mac. The gated
//! fork ([`spawn_pinned`]) is the one place where code runs between `fork` and `exec` in a threaded
//! process: everything it needs is computed before the fork and it calls only async-signal-safe
//! syscalls on stack data (`docs/RUST_GUEST.md` §3.2).
//! The fixed-path export descriptor and termination-signal wrappers are portable Unix operations.
#![allow(unsafe_code)]

use crate::seccomp::Insn;
use std::{
    ffi::CString,
    os::fd::{OwnedFd, RawFd},
    process::Command,
};

/// What a dropped uid runs under. Applied in the child between fork and exec.
#[derive(Debug, Clone, Copy)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub struct Drop {
    pub uid: u32,
    pub gid: u32,
    pub nproc: u64,
    pub nofile: u64,
    pub fsize: u64,
    /// `RLIMIT_AS` in bytes, if any.
    pub mem: Option<u64>,
    /// `RLIMIT_CPU` in seconds, if any (world programs).
    pub cpu_s: Option<u64>,
}

/// Everything a gated child needs, computed before the fork: NUL-terminated argv/env, the
/// descriptors it keeps.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub struct Spawn<'a> {
    /// The pinned, hashed executable (`manifest::pinned`), exec'd by descriptor.
    pub exe: RawFd,
    pub argv: &'a [CString],
    pub env: &'a [CString],
    pub cwd: &'a CString,
    pub stdin: RawFd,
    pub stdout: RawFd,
    pub stderr: RawFd,
    pub drop: Drop,
    pub filter: &'a [Insn],
    /// Docker prototype only: acknowledge descriptor setup while still root, before gate C.
    /// This permits parent readback without granting CAP_SYS_PTRACE across the later UID drop.
    pub pre_drop_fd_check: bool,
}

/// A forked child waiting at its first gate. The parent places it in a cgroup, releases gate `C`,
/// checks it at ready, releases gate `E` (exec), or kills it.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub struct Gated {
    pub pid: i32,
    pub gate: OwnedFd,
    pub ready: OwnedFd,
}

/// The descriptors a gated child holds at the ready gate, by number: `0..=2`, the gate, the ready
/// pipe and the executable. `/proc/<pid>/fd` must list exactly these.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub const CHILD_FDS: [i32; 6] = [0, 1, 2, GATE_FD, READY_FD, EXE_FD];
pub const GATE_FD: i32 = 3;
pub const READY_FD: i32 = 4;
pub const EXE_FD: i32 = 5;

#[cfg(target_os = "linux")]
mod imp {
    use super::{Drop, Gated, Spawn, EXE_FD, GATE_FD, READY_FD};
    use crate::seccomp::Insn;
    use std::{
        ffi::CString,
        io,
        os::{
            fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
            unix::process::CommandExt,
        },
        process::Command,
    };

    fn check(r: libc::c_int) -> io::Result<()> {
        if r < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    fn checkl(r: libc::c_long) -> io::Result<()> {
        if r < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    fn cstr(s: &str) -> io::Result<CString> {
        CString::new(s).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))
    }

    pub fn uid() -> u32 {
        // SAFETY: getuid has no preconditions and cannot fail.
        unsafe { libc::getuid() }
    }

    pub fn mount(
        src: &str,
        target: &str,
        fstype: &str,
        noexec: bool,
        data: &str,
    ) -> io::Result<()> {
        let (s, t, f, d) = (cstr(src)?, cstr(target)?, cstr(fstype)?, cstr(data)?);
        let mut flags = libc::MS_NOSUID | libc::MS_NODEV;
        if noexec {
            flags |= libc::MS_NOEXEC;
        }
        // SAFETY: all pointers are valid NUL-terminated strings that outlive the call.
        check(unsafe { libc::mount(s.as_ptr(), t.as_ptr(), f.as_ptr(), flags, d.as_ptr().cast()) })
    }

    pub fn sethostname(name: &str) -> io::Result<()> {
        // SAFETY: the pointer and length describe `name`'s bytes.
        check(unsafe { libc::sethostname(name.as_ptr().cast(), name.len()) })
    }

    pub fn set_child_subreaper() -> io::Result<()> {
        // SAFETY: prctl with integer arguments only.
        check(unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) })
    }

    /// Block until any child exits; `(pid, raw wait status)`.
    pub fn wait_any() -> io::Result<(i32, i32)> {
        let mut status = 0;
        loop {
            // SAFETY: `status` is a valid out pointer.
            let pid = unsafe { libc::waitpid(-1, &mut status, 0) };
            if pid >= 0 {
                return Ok((pid, status));
            }
            let e = io::Error::last_os_error();
            if e.kind() != io::ErrorKind::Interrupted {
                return Err(e);
            }
        }
    }

    /// `Some(raw status)` once `pid` has exited (and is reaped), `None` while it runs.
    #[allow(dead_code)]
    pub fn wait_pid_nohang(pid: i32) -> io::Result<Option<i32>> {
        let mut status = 0;
        // SAFETY: `status` is a valid out pointer.
        let r = unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) };
        match r {
            0 => Ok(None),
            p if p == pid => Ok(Some(status)),
            _ => Err(io::Error::last_os_error()),
        }
    }

    pub fn kill9(pid: i32) -> io::Result<()> {
        // SAFETY: kill with integer arguments only.
        check(unsafe { libc::kill(pid, libc::SIGKILL) })
    }

    pub fn kill_term(pid: i32) -> io::Result<()> {
        // SAFETY: kill with integer arguments only.
        check(unsafe { libc::kill(pid, libc::SIGTERM) })
    }

    pub fn sync() {
        // SAFETY: sync has no arguments and cannot fail.
        unsafe { libc::sync() }
    }

    /// End the VM (only a VM's init calls this, and only Firecracker boots one): restart, which
    /// with `reboot=k` makes Firecracker exit. `RB_POWER_OFF` would only halt the vCPUs there
    /// (the guest kernel has no ACPI power-off), leaving the VMM running until the host kills
    /// it.
    pub fn power_off() -> io::Error {
        // SAFETY: reboot with a constant command; on success it does not return.
        unsafe {
            libc::reboot(libc::RB_AUTOBOOT);
        }
        io::Error::last_os_error()
    }

    /// Bring `lo` up, as a VM's init must (nothing else will): the kernel then gives it 127.0.0.1,
    /// where the forwarder listens. The flags are read first and only `IFF_UP` is added.
    pub fn loopback_up() -> io::Result<()> {
        // SAFETY: socket with constant arguments; a non-negative result is a fresh fd we own.
        let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0) };
        check(fd)?;
        // SAFETY: `fd` is valid and owned by nobody else.
        let s = unsafe { OwnedFd::from_raw_fd(fd) };
        // SAFETY: ifreq is plain data; all-zero is a valid value.
        let mut req: libc::ifreq = unsafe { std::mem::zeroed() };
        for (d, b) in req.ifr_name.iter_mut().zip(b"lo\0") {
            *d = *b as libc::c_char;
        }
        // SAFETY: `req` is a valid ifreq naming `lo`; SIOCGIFFLAGS fills its flags.
        check(unsafe { libc::ioctl(s.as_raw_fd(), libc::SIOCGIFFLAGS as _, &mut req) })?;
        // SAFETY: the union's flags member is the one SIOCGIFFLAGS wrote.
        unsafe { req.ifr_ifru.ifru_flags |= libc::IFF_UP as libc::c_short };
        // SAFETY: as above; SIOCSIFFLAGS reads the flags.
        check(unsafe { libc::ioctl(s.as_raw_fd(), libc::SIOCSIFFLAGS as _, &req) })
    }

    #[repr(C)]
    struct CapHeader {
        version: u32,
        pid: libc::c_int,
    }
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CapData {
        effective: u32,
        permitted: u32,
        inheritable: u32,
    }
    const CAP_V3: u32 = 0x2008_0522;

    /// Drop privileges in a forked child: every guard, in order. Async-signal-safe: raw syscalls on
    /// stack data only, no allocation. `filter`, when given, is applied last (after
    /// `NoNewPrivs`, as an unprivileged process must).
    ///
    /// # Safety
    /// Must run in a single-threaded child between fork and exec.
    unsafe fn confine(d: &Drop, filter: Option<&[Insn]>) -> io::Result<()> {
        let limits = [
            (libc::RLIMIT_NPROC, Some(d.nproc)),
            (libc::RLIMIT_NOFILE, Some(d.nofile)),
            (libc::RLIMIT_FSIZE, Some(d.fsize)),
            (libc::RLIMIT_CORE, Some(0)),
            (libc::RLIMIT_AS, d.mem),
            (libc::RLIMIT_CPU, d.cpu_s),
        ];
        let (uid, gid) = (d.uid as libc::uid_t, d.gid as libc::gid_t);
        // SAFETY: the caller guarantees the single-threaded child context; every call is a raw
        // syscall.
        unsafe {
            for cap in 0..64 {
                // Fails with EINVAL past the last capability; NoNewPrivs below makes the bounding
                // set moot for exec, and the status readback checks the result.
                libc::prctl(libc::PR_CAPBSET_DROP, cap, 0, 0, 0);
            }
            for (res, v) in limits {
                if let Some(v) = v {
                    let r =
                        libc::rlimit { rlim_cur: v as libc::rlim_t, rlim_max: v as libc::rlim_t };
                    check(libc::setrlimit(res, &r))?;
                }
            }
            let groups = [gid];
            check(libc::syscall(libc::SYS_setgroups, 1, groups.as_ptr()) as libc::c_int)?;
            check(libc::syscall(libc::SYS_setresgid, gid, gid, gid) as libc::c_int)?;
            check(libc::syscall(libc::SYS_setresuid, uid, uid, uid) as libc::c_int)?;
            let mut hdr = CapHeader { version: CAP_V3, pid: 0 };
            let data = [CapData { effective: 0, permitted: 0, inheritable: 0 }; 2];
            check(libc::syscall(libc::SYS_capset, &mut hdr, data.as_ptr()) as libc::c_int)?;
            check(libc::prctl(libc::PR_CAP_AMBIENT, libc::PR_CAP_AMBIENT_CLEAR_ALL, 0, 0, 0))?;
            check(libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0))?;
            if let Some(f) = filter {
                let prog = libc::sock_fprog {
                    len: f.len() as u16,
                    filter: f.as_ptr() as *mut libc::sock_filter,
                };
                check(libc::prctl(libc::PR_SET_SECCOMP, libc::SECCOMP_MODE_FILTER, &prog, 0, 0))?;
            }
        }
        Ok(())
    }

    /// Arrange for `cmd` (the runner) to run as `d.uid` with every guard but a seccomp filter,
    /// which the runner applies itself after exec (its policy forbids `execve`). Fails the
    /// spawn if any required step fails.
    pub fn drop_to(cmd: &mut Command, d: Drop) {
        // SAFETY: the closure runs in the forked child before exec and calls only async-signal-safe
        // syscalls on stack data; it allocates nothing. Raw syscalls change only this
        // (single) thread's credentials, which is the child.
        unsafe {
            cmd.pre_exec(move || confine(&d, None));
        }
    }

    /// The gated fork of an episode or world child (`docs/RUST_GUEST.md` §3.2). Returns at the
    /// first gate; the child has already arranged its descriptors (`0..=2`, the gate at 3, the
    /// ready pipe at 4, the executable at 5, every other descriptor closed), reset its signal
    /// mask and dispositions, and changed directory. The parent then writes `C` to release
    /// confinement, reads `R` when the child is confined, checks it, and writes `E` for exec.
    pub fn spawn_pinned(s: &Spawn<'_>) -> io::Result<Gated> {
        let mut gate = [0 as libc::c_int; 2];
        let mut ready = [0 as libc::c_int; 2];
        // SAFETY: valid out arrays of two ints.
        check(unsafe { libc::pipe2(gate.as_mut_ptr(), libc::O_CLOEXEC) })?;
        // SAFETY: as above.
        check(unsafe { libc::pipe2(ready.as_mut_ptr(), libc::O_CLOEXEC) })?;
        // Precomputed pointer tables: no allocation after the fork.
        let mut argv: Vec<*const libc::c_char> = s.argv.iter().map(|a| a.as_ptr()).collect();
        argv.push(std::ptr::null());
        let mut envp: Vec<*const libc::c_char> = s.env.iter().map(|e| e.as_ptr()).collect();
        envp.push(std::ptr::null());
        let empty = c"";
        let drop = s.drop;
        // SAFETY: fork in a threaded process gives a child with one thread; the child below calls
        // only async-signal-safe functions (dup2, fcntl, close_range, sigprocmask, signal,
        // chdir, read, write, the syscalls in `confine`, execveat, _exit) on data computed
        // before the fork.
        let pid = unsafe { libc::fork() };
        check(pid)?;
        if pid == 0 {
            // ---- child ----
            unsafe {
                let fail = |code: i32| -> ! { libc::_exit(code) };
                // Every source is first copied ABOVE the fixed child numbers 0..=EXE_FD. A source
                // may itself be one of those numbers (the world pins its
                // interpreter early, so the executable can sit at 3 or 4), and a
                // sequential dup2 into 0..=5 would then overwrite it before it is
                // moved: the exec would run whatever now holds EXE_FD, or fail.
                let lift = |fd: i32| -> i32 { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, EXE_FD + 1) };
                let sources = [
                    lift(s.stdin),
                    lift(s.stdout),
                    lift(s.stderr),
                    lift(gate[0]),
                    lift(ready[1]),
                    lift(s.exe),
                ];
                if sources.iter().any(|&fd| fd < 0) {
                    fail(120);
                }
                let [stdin, stdout, stderr, gate_r, ready_w, exe] = sources;
                // standard streams
                if libc::dup2(stdin, 0) < 0 ||
                    libc::dup2(stdout, 1) < 0 ||
                    libc::dup2(stderr, 2) < 0
                {
                    fail(120);
                }
                // the three descriptors kept, at fixed numbers, all close-on-exec
                for (from, to) in [(gate_r, GATE_FD), (ready_w, READY_FD), (exe, EXE_FD)] {
                    if libc::dup2(from, to) < 0 ||
                        libc::fcntl(to, libc::F_SETFD, libc::FD_CLOEXEC) < 0
                    {
                        fail(121);
                    }
                }
                // everything else goes; the standard streams lose close-on-exec
                for fd in 0..=2 {
                    libc::fcntl(fd, libc::F_SETFD, 0);
                }
                if libc::syscall(libc::SYS_close_range, EXE_FD + 1, libc::c_uint::MAX, 0) < 0 {
                    for fd in (EXE_FD + 1)..4096 {
                        libc::close(fd);
                    }
                }
                // signals: nothing inherited from init
                let mut set: libc::sigset_t = std::mem::zeroed();
                libc::sigemptyset(&mut set);
                libc::sigprocmask(libc::SIG_SETMASK, &set, std::ptr::null_mut());
                for sig in 1..=64 {
                    if sig != libc::SIGKILL && sig != libc::SIGSTOP {
                        libc::signal(sig, libc::SIG_DFL);
                    }
                }
                if libc::chdir(s.cwd.as_ptr()) < 0 {
                    fail(122);
                }
                if s.pre_drop_fd_check && libc::write(READY_FD, b"G".as_ptr().cast(), 1) != 1 {
                    fail(125);
                }
                let mut byte = 0u8;
                if libc::read(GATE_FD, (&mut byte as *mut u8).cast(), 1) != 1 || byte != b'C' {
                    fail(123);
                }
                if confine(&drop, Some(s.filter)).is_err() {
                    fail(124);
                }
                if libc::write(READY_FD, b"R".as_ptr().cast(), 1) != 1 {
                    fail(125);
                }
                if libc::read(GATE_FD, (&mut byte as *mut u8).cast(), 1) != 1 || byte != b'E' {
                    fail(126);
                }
                libc::syscall(
                    libc::SYS_execveat,
                    EXE_FD,
                    empty.as_ptr(),
                    argv.as_ptr(),
                    envp.as_ptr(),
                    libc::AT_EMPTY_PATH,
                );
                // The exec failed: name the errno on the episode's stderr (async-signal-safe: a
                // fixed buffer, decimal digits and one write) so the evidence says
                // why, tell root on the ready pipe (close-on-exec, so only this
                // pre-exec code can ever write it after `R`; see `await_exec`),
                // then exit 127.
                let errno = *libc::__errno_location();
                let mut msg = *b"swarm-init: execveat failed, errno 0000\n";
                let mut n = errno.clamp(0, 9999);
                for i in (35..39).rev() {
                    msg[i] = b'0' + (n % 10) as u8;
                    n /= 10;
                }
                libc::write(2, msg.as_ptr().cast(), msg.len());
                // a parent that no longer reads must not turn this into a SIGPIPE death
                let mut pipe_sig: libc::sigset_t = std::mem::zeroed();
                libc::sigemptyset(&mut pipe_sig);
                libc::sigaddset(&mut pipe_sig, libc::SIGPIPE);
                libc::sigprocmask(libc::SIG_BLOCK, &pipe_sig, std::ptr::null_mut());
                let e = errno.to_ne_bytes();
                libc::write(READY_FD, e.as_ptr().cast(), e.len());
                fail(127);
            }
        }
        // ---- parent ----
        // SAFETY: the child's ends are closed here; the parent keeps the write end of the gate and
        // the read end of ready, both fresh descriptors it owns.
        unsafe {
            libc::close(gate[0]);
            libc::close(ready[1]);
            Ok(Gated {
                pid,
                gate: OwnedFd::from_raw_fd(gate[1]),
                ready: OwnedFd::from_raw_fd(ready[0]),
            })
        }
    }

    /// `(uid, gid, pid)` of the peer of a connected Unix socket.
    pub fn peercred(fd: RawFd) -> io::Result<(u32, u32, i32)> {
        // SAFETY: ucred is plain data; all-zero is a valid value.
        let mut c: libc::ucred = unsafe { std::mem::zeroed() };
        let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        // SAFETY: `c` and `len` are valid out pointers of the right size.
        check(unsafe {
            libc::getsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                (&mut c as *mut libc::ucred).cast(),
                &mut len,
            )
        })?;
        Ok((c.uid, c.gid, c.pid))
    }

    /// Apply `filter` to the calling process, every thread included (`SECCOMP_FILTER_FLAG_TSYNC`).
    /// `NoNewPrivs` must already be set.
    #[allow(dead_code)]
    pub fn apply_filter_tsync(filter: &[Insn]) -> io::Result<()> {
        let prog = libc::sock_fprog {
            len: filter.len() as u16,
            filter: filter.as_ptr() as *mut libc::sock_filter,
        };
        // SAFETY: seccomp with a valid program; TSYNC returns the failing thread id (positive) on
        // failure.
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

    #[allow(dead_code)]
    pub fn set_dumpable(on: bool) -> io::Result<()> {
        // SAFETY: prctl with integer arguments only.
        check(unsafe { libc::prctl(libc::PR_SET_DUMPABLE, on as libc::c_ulong, 0, 0, 0) })
    }

    /// Arrange for `cmd` (the agent-side probes) to run as `d.uid` with every guard and `filter`
    /// applied last.
    pub fn drop_to_filtered(cmd: &mut Command, d: Drop, filter: Vec<Insn>) {
        // SAFETY: as `drop_to`; the filter vector was allocated before the fork and is only read in
        // the child.
        unsafe {
            cmd.pre_exec(move || confine(&d, Some(&filter)));
        }
    }

    /// `kill(pid, 0)`: may this process signal `pid`?
    pub fn kill0(pid: i32) -> io::Result<()> {
        // SAFETY: kill with integer arguments only.
        check(unsafe { libc::kill(pid, 0) })
    }

    /// `ptrace(PTRACE_ATTACH, pid)`: a probe expects `EPERM`; on success the target is detached at
    /// once.
    pub fn ptrace_attach(pid: i32) -> io::Result<()> {
        // SAFETY: ptrace with integer arguments and null pointers.
        let r = unsafe {
            libc::ptrace(
                libc::PTRACE_ATTACH,
                pid,
                std::ptr::null_mut::<libc::c_void>(),
                std::ptr::null_mut::<libc::c_void>(),
            )
        };
        if r < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: as above.
        unsafe {
            libc::ptrace(
                libc::PTRACE_DETACH,
                pid,
                std::ptr::null_mut::<libc::c_void>(),
                std::ptr::null_mut::<libc::c_void>(),
            );
        }
        Ok(())
    }

    /// `unshare(CLONE_NEWUSER)`: a probe expects a refusal.
    pub fn unshare_userns() -> io::Result<()> {
        // SAFETY: unshare with an integer flag.
        check(unsafe { libc::unshare(libc::CLONE_NEWUSER) })
    }

    /// Has the peer hung up `fd` (`POLLRDHUP`/`POLLHUP`, without blocking)?
    pub fn hung_up(fd: RawFd) -> bool {
        let mut p = libc::pollfd { fd, events: libc::POLLRDHUP, revents: 0 };
        // SAFETY: one valid pollfd, zero timeout.
        let n = unsafe { libc::poll(&mut p, 1, 0) };
        n > 0 && p.revents & (libc::POLLRDHUP | libc::POLLHUP | libc::POLLERR) != 0
    }

    /// Release a gate: write one byte.
    pub fn release(fd: &OwnedFd, byte: u8) -> io::Result<()> {
        // SAFETY: a valid descriptor and a one-byte buffer.
        checkl(
            unsafe { libc::write(fd.as_raw_fd(), (&byte as *const u8).cast(), 1) } as libc::c_long
        )
    }

    /// After the `E` gate: wait up to `ms` for the exec. The ready pipe's write end is
    /// close-on-exec, so end of file means the exec happened; four bytes are the errno the
    /// child's own pre-exec code wrote when `execveat` returned (`Some(errno)`). The exec'd
    /// program can never write here, so what it prints cannot pass for a failed exec.
    pub fn await_exec(fd: &OwnedFd, ms: i32) -> io::Result<Option<i32>> {
        let end = std::time::Instant::now() + std::time::Duration::from_millis(ms.max(0) as u64);
        let mut buf = [0u8; 4];
        let mut got = 0usize;
        loop {
            let left = end.saturating_duration_since(std::time::Instant::now()).as_millis() as i32;
            let mut p = libc::pollfd { fd: fd.as_raw_fd(), events: libc::POLLIN, revents: 0 };
            // SAFETY: one valid pollfd.
            let n = unsafe { libc::poll(&mut p, 1, left) };
            if n < 0 {
                let e = io::Error::last_os_error();
                if e.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(e);
            }
            if n == 0 {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "no exec within the limit"));
            }
            // SAFETY: a valid descriptor and the unfilled part of a 4-byte buffer.
            let r = unsafe {
                libc::read(fd.as_raw_fd(), buf[got..].as_mut_ptr().cast(), buf.len() - got)
            };
            if r < 0 {
                let e = io::Error::last_os_error();
                if e.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(e);
            }
            if r == 0 {
                return match got {
                    0 => Ok(None),
                    _ => Err(io::Error::other(format!("{got} bytes of an exec status"))),
                };
            }
            got += r as usize;
            if got == buf.len() {
                return Ok(Some(i32::from_ne_bytes(buf)));
            }
        }
    }

    /// Wait up to `ms` for the child's ready byte.
    pub fn await_ready(fd: &OwnedFd, ms: i32) -> io::Result<()> {
        await_marker(fd, ms, b'R')
    }

    /// Docker prototype's first acknowledgement: descriptors are final and the child has not
    /// dropped UID or installed its filter yet. It waits at C until the parent has read them.
    pub fn await_pre_drop(fd: &OwnedFd, ms: i32) -> io::Result<()> {
        await_marker(fd, ms, b'G')
    }

    fn await_marker(fd: &OwnedFd, ms: i32, expected: u8) -> io::Result<()> {
        let mut p = libc::pollfd { fd: fd.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        // SAFETY: one valid pollfd.
        let n = unsafe { libc::poll(&mut p, 1, ms) };
        check(n)?;
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "no ready byte"));
        }
        let mut b = 0u8;
        // SAFETY: a valid descriptor and a one-byte buffer.
        let r = unsafe { libc::read(fd.as_raw_fd(), (&mut b as *mut u8).cast(), 1) };
        if r == 1 && b == expected {
            Ok(())
        } else {
            Err(io::Error::other("the child did not report ready"))
        }
    }

    fn vsock_addr(cid: u32, port: u32) -> libc::sockaddr_vm {
        // SAFETY: sockaddr_vm is plain data; all-zero is a valid value.
        let mut a: libc::sockaddr_vm = unsafe { std::mem::zeroed() };
        a.svm_family = libc::AF_VSOCK as libc::sa_family_t;
        a.svm_cid = cid;
        a.svm_port = port;
        a
    }

    fn vsock_socket() -> io::Result<OwnedFd> {
        // SAFETY: socket with constant arguments; a non-negative result is a fresh fd we own.
        let fd = unsafe { libc::socket(libc::AF_VSOCK, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
        check(fd)?;
        // SAFETY: `fd` is valid and owned by nobody else.
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }

    pub fn vsock_connect(cid: u32, port: u32) -> io::Result<OwnedFd> {
        let s = vsock_socket()?;
        let a = vsock_addr(cid, port);
        let len = std::mem::size_of::<libc::sockaddr_vm>() as libc::socklen_t;
        // SAFETY: `a` is a valid sockaddr_vm of `len` bytes.
        check(unsafe {
            libc::connect(s.as_raw_fd(), (&a as *const libc::sockaddr_vm).cast(), len)
        })?;
        Ok(s)
    }

    pub fn vsock_listen(port: u32) -> io::Result<OwnedFd> {
        let s = vsock_socket()?;
        let a = vsock_addr(libc::VMADDR_CID_ANY, port);
        let len = std::mem::size_of::<libc::sockaddr_vm>() as libc::socklen_t;
        // SAFETY: `a` is a valid sockaddr_vm of `len` bytes.
        check(unsafe { libc::bind(s.as_raw_fd(), (&a as *const libc::sockaddr_vm).cast(), len) })?;
        // SAFETY: listen on a fd we own.
        check(unsafe { libc::listen(s.as_raw_fd(), 4) })?;
        Ok(s)
    }

    /// Accept one vsock connection; `(stream, peer CID)`.
    pub fn vsock_accept(listener: RawFd) -> io::Result<(OwnedFd, u32)> {
        loop {
            // SAFETY: sockaddr_vm is plain data; all-zero is a valid value.
            let mut a: libc::sockaddr_vm = unsafe { std::mem::zeroed() };
            let mut len = std::mem::size_of::<libc::sockaddr_vm>() as libc::socklen_t;
            // SAFETY: `a` and `len` are valid out pointers of the right size; a non-negative result
            // is a fresh fd.
            let fd = unsafe {
                libc::accept4(
                    listener,
                    (&mut a as *mut libc::sockaddr_vm).cast(),
                    &mut len,
                    libc::SOCK_CLOEXEC,
                )
            };
            if fd >= 0 {
                // SAFETY: `fd` is valid and owned by nobody else.
                return Ok((unsafe { OwnedFd::from_raw_fd(fd) }, a.svm_cid));
            }
            let e = io::Error::last_os_error();
            if e.kind() != io::ErrorKind::Interrupted {
                return Err(e);
            }
        }
    }
}

#[cfg(not(target_os = "linux"))]
mod imp {
    use super::{Drop, Gated, Spawn};
    use crate::seccomp::Insn;
    use std::{
        io,
        os::fd::{OwnedFd, RawFd},
        process::Command,
    };

    fn no<T>() -> io::Result<T> {
        Err(io::ErrorKind::Unsupported.into())
    }
    pub fn uid() -> u32 {
        u32::MAX
    }
    pub fn mount(_: &str, _: &str, _: &str, _: bool, _: &str) -> io::Result<()> {
        no()
    }
    pub fn sethostname(_: &str) -> io::Result<()> {
        no()
    }
    pub fn set_child_subreaper() -> io::Result<()> {
        no()
    }
    pub fn wait_any() -> io::Result<(i32, i32)> {
        no()
    }
    pub fn wait_pid_nohang(_: i32) -> io::Result<Option<i32>> {
        no()
    }
    pub fn kill9(_: i32) -> io::Result<()> {
        no()
    }
    pub fn kill_term(_: i32) -> io::Result<()> {
        no()
    }
    pub fn sync() {}
    pub fn loopback_up() -> io::Result<()> {
        no()
    }
    pub fn power_off() -> io::Error {
        io::ErrorKind::Unsupported.into()
    }
    pub fn drop_to(cmd: &mut Command, _: Drop) {
        // Never run anything unconfined: off Linux the spawn itself is made to fail.
        cmd.current_dir("/nonexistent/openswarm-guest-is-linux-only");
    }
    pub fn spawn_pinned(_: &Spawn<'_>) -> io::Result<Gated> {
        no()
    }
    pub fn peercred(_: RawFd) -> io::Result<(u32, u32, i32)> {
        no()
    }
    pub fn apply_filter_tsync(_: &[Insn]) -> io::Result<()> {
        no()
    }
    pub fn set_dumpable(_: bool) -> io::Result<()> {
        no()
    }
    pub fn drop_to_filtered(cmd: &mut Command, d: Drop, _: Vec<Insn>) {
        drop_to(cmd, d)
    }
    pub fn kill0(_: i32) -> io::Result<()> {
        no()
    }
    pub fn ptrace_attach(_: i32) -> io::Result<()> {
        no()
    }
    pub fn unshare_userns() -> io::Result<()> {
        no()
    }
    pub fn release(_: &OwnedFd, _: u8) -> io::Result<()> {
        no()
    }
    pub fn hung_up(_: RawFd) -> bool {
        false
    }
    #[allow(dead_code)]
    pub fn unused_markers() {}
    pub fn await_ready(_: &OwnedFd, _: i32) -> io::Result<()> {
        no()
    }
    pub fn await_pre_drop(_: &OwnedFd, _: i32) -> io::Result<()> {
        no()
    }
    pub fn await_exec(_: &OwnedFd, _: i32) -> io::Result<Option<i32>> {
        no()
    }
    pub fn vsock_connect(_: u32, _: u32) -> io::Result<OwnedFd> {
        no()
    }
    pub fn vsock_listen(_: u32) -> io::Result<OwnedFd> {
        no()
    }
    pub fn vsock_accept(_: RawFd) -> io::Result<(OwnedFd, u32)> {
        no()
    }
}

#[allow(unused_imports)]
pub use imp::{
    apply_filter_tsync, await_exec, await_pre_drop, await_ready, drop_to_filtered, hung_up, kill0,
    kill9, kill_term, loopback_up, mount, peercred, power_off, ptrace_attach, release,
    set_child_subreaper, set_dumpable, sethostname, spawn_pinned, sync, uid, unshare_userns,
    vsock_accept, vsock_connect, vsock_listen, wait_any, wait_pid_nohang,
};

pub fn drop_to(cmd: &mut Command, d: Drop) {
    imp::drop_to(cmd, d)
}

/// Wait for a nonblocking Unix descriptor to become readable or close. A borrowed descriptor
/// keeps it alive across `poll`; the caller performs the read and handles closure or errors.
pub fn wait_readable(
    fd: std::os::fd::BorrowedFd<'_>,
    timeout: std::time::Duration,
) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    let deadline = std::time::Instant::now() + timeout;
    loop {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            return Err(std::io::ErrorKind::TimedOut.into());
        }
        let ms = left.as_millis().clamp(1, i32::MAX as u128) as i32;
        let mut p = libc::pollfd { fd: fd.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        // SAFETY: one initialized pollfd; its borrowed descriptor remains valid for this call.
        let n = unsafe { libc::poll(&mut p, 1, ms) };
        if n > 0 {
            if p.revents & libc::POLLNVAL != 0 {
                return Err(std::io::Error::from_raw_os_error(libc::EBADF));
            }
            return Ok(());
        }
        if n < 0 {
            let e = std::io::Error::last_os_error();
            if e.kind() != std::io::ErrorKind::Interrupted {
                return Err(e);
            }
        }
    }
}

/// The host's CID as seen from a guest.
pub const VMADDR_CID_HOST: u32 = 2;

/// Write a sysctl (`/proc/sys/<path>`); the value is read back.
pub fn sysctl(path: &str, value: &str) -> std::io::Result<()> {
    let p = format!("/proc/sys/{path}");
    std::fs::write(&p, value)?;
    let back = std::fs::read_to_string(&p)?;
    if back.trim() != value {
        return Err(std::io::Error::other(format!(
            "{p}: wrote {value:?}, read back {:?}",
            back.trim()
        )));
    }
    Ok(())
}

/// `MemTotal` of `/proc/meminfo`, in MiB.
pub fn mem_total_mib() -> std::io::Result<u64> {
    let s = std::fs::read_to_string("/proc/meminfo")?;
    parse_mem_total_mib(&s).ok_or_else(|| std::io::Error::other("no MemTotal in /proc/meminfo"))
}

pub fn parse_mem_total_mib(meminfo: &str) -> Option<u64> {
    let kib: u64 = meminfo
        .lines()
        .find_map(|l| l.strip_prefix("MemTotal:"))?
        .split_whitespace()
        .next()?
        .parse()
        .ok()?;
    Some(kib / 1024)
}

/// The descriptors `pid` holds, from `/proc/<pid>/fd`.
pub fn fd_list(pid: i32) -> std::io::Result<Vec<i32>> {
    let mut v: Vec<i32> = std::fs::read_dir(format!("/proc/{pid}/fd"))?
        .filter_map(|e| e.ok()?.file_name().to_str()?.parse().ok())
        .collect();
    v.sort_unstable();
    Ok(v)
}

/// `/proc/<pid>/status` and `/proc/<pid>/cgroup`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn proc_status(pid: i32) -> std::io::Result<String> {
    std::fs::read_to_string(format!("/proc/{pid}/status"))
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn proc_cgroup(pid: i32) -> std::io::Result<String> {
    std::fs::read_to_string(format!("/proc/{pid}/cgroup"))
}

/// Portable Unix wrapper used by fixed-path log export. One filename only, relative to a held
/// directory descriptor; links and blocking special files are never followed.
pub fn open_child_nofollow(
    dir: &std::fs::File,
    name: &str,
    directory: bool,
) -> std::io::Result<std::fs::File> {
    use std::os::fd::{AsRawFd, FromRawFd};
    if name.is_empty() || name.contains('/') || matches!(name, "." | "..") {
        return Err(std::io::Error::other("invalid child filename"));
    }
    let name = CString::new(name).map_err(std::io::Error::other)?;
    let flags = libc::O_RDONLY |
        libc::O_CLOEXEC |
        libc::O_NOFOLLOW |
        if directory { libc::O_DIRECTORY } else { libc::O_NONBLOCK };
    // SAFETY: a valid borrowed directory descriptor and NUL-terminated name; no ownership is
    // taken from dir. O_NOFOLLOW prevents link replacement between enumeration and open.
    let fd = unsafe { libc::openat(dir.as_raw_fd(), name.as_ptr(), flags) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: openat returned a fresh owned descriptor, transferred exactly once to File.
    Ok(unsafe { std::fs::File::from_raw_fd(fd) })
}

static DOCKER_EXPORT_STOP: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

extern "C" fn stop_docker_export(_: libc::c_int) {
    // AtomicBool is lock-free on both supported architectures; the handler performs no I/O.
    DOCKER_EXPORT_STOP.store(true, std::sync::atomic::Ordering::Relaxed);
}

/// Arm a SIGTERM handler before terminal facts: Docker's subsequent stop ends PID 1's export
/// hold promptly, instead of waiting for the engine's stop timeout and SIGKILL.
pub fn arm_docker_export_stop() -> bool {
    // SAFETY: the handler uses only a lock-free atomic and stays installed until process exit.
    let previous = unsafe {
        libc::signal(libc::SIGTERM, stop_docker_export as *const () as libc::sighandler_t)
    };
    previous != libc::SIG_ERR
}

pub fn docker_export_stopped() -> bool {
    DOCKER_EXPORT_STOP.load(std::sync::atomic::Ordering::Relaxed)
}

/// The Linux side of `template-wait` (`docs/RUST_SNAPSHOTS.md` §2.5, `guest_snapshot.h:14-71`):
/// the one vsock 4003 dial, the VMGenID driver and fork-notification reads, the crng reseed, the
/// fresh `boot_id` and the wall clock, each read back. Off Linux every call is `Unsupported` and
/// the VMGenID driver is never bound, so a template fails closed.
pub struct TemplateSys;

/// Directories that must be empty (or absent) in a pristine template.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
const AGENT_STATE: &[&str] = &["/work", "/tmp", "/run/runner", "/run/prompt"];
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
const VMFORK_LINE: &[u8] = b"crng reseeded due to virtual machine fork";

#[cfg(target_os = "linux")]
mod template_imp {
    use super::{TemplateSys, AGENT_STATE, VMFORK_LINE};
    use std::{
        fs::File,
        io::{self, Read},
        os::fd::{AsRawFd, OwnedFd},
        time::Duration,
    };

    /// `_IOW('R', 0x03, int[2])` and `_IO('R', 0x07)` from `linux/random.h` (not in `libc`).
    const RNDADDENTROPY: u32 = 0x4008_5203;
    const RNDRESEEDCRNG: u32 = 0x0000_5207;
    const SYSLOG_ACTION_READ_ALL: i32 = 3;
    const SYSLOG_ACTION_SIZE_BUFFER: i32 = 10;
    const BOOT_ID_FILE: &str = "/run/openswarm/boot-id";
    const BOOT_ID: &str = "/proc/sys/kernel/random/boot_id";

    #[repr(C)]
    struct Entropy {
        entropy_count: libc::c_int,
        buf_size: libc::c_int,
        buf: [u8; 32],
    }

    fn check(r: libc::c_int) -> io::Result<()> {
        if r < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    fn clock(id: libc::clockid_t) -> io::Result<libc::timespec> {
        let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
        // SAFETY: `ts` is a valid out pointer for the call's duration.
        check(unsafe { libc::clock_gettime(id, &mut ts) })?;
        Ok(ts)
    }

    fn set_rcv_timeout(fd: &OwnedFd, secs: i64) -> io::Result<()> {
        let tv = libc::timeval { tv_sec: secs as _, tv_usec: 0 };
        // SAFETY: `tv` is a valid timeval of the given size; `fd` is an open socket we own.
        check(unsafe {
            libc::setsockopt(
                fd.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_RCVTIMEO,
                (&tv as *const libc::timeval).cast(),
                std::mem::size_of::<libc::timeval>() as libc::socklen_t,
            )
        })
    }

    fn kmsg() -> io::Result<Vec<u8>> {
        // SAFETY: SIZE_BUFFER takes no buffer; null and 0 are what it expects.
        let size = unsafe { libc::klogctl(SYSLOG_ACTION_SIZE_BUFFER, std::ptr::null_mut(), 0) };
        check(size)?;
        let mut buf = vec![0u8; (size as usize).clamp(4096, 16 << 20)];
        // SAFETY: `buf` is valid for `buf.len()` bytes for the call's duration.
        let n = unsafe {
            libc::klogctl(SYSLOG_ACTION_READ_ALL, buf.as_mut_ptr().cast(), buf.len() as libc::c_int)
        };
        check(n)?;
        buf.truncate(n as usize);
        Ok(buf)
    }

    impl crate::template_wait::TemplateHost for TemplateSys {
        type Conn = File;

        fn uptime_ms(&self) -> u64 {
            clock(libc::CLOCK_MONOTONIC)
                .map_or(0, |t| t.tv_sec as u64 * 1000 + t.tv_nsec as u64 / 1_000_000)
        }

        fn sleep_ms(&mut self, ms: u64) {
            std::thread::sleep(Duration::from_millis(ms));
        }

        fn dial_restore(&mut self) -> io::Result<File> {
            let fd = super::vsock_connect(
                super::VMADDR_CID_HOST,
                crate::template_wait::VSOCK_RESTORE_PORT,
            )?;
            set_rcv_timeout(&fd, 5)?;
            Ok(File::from(fd))
        }

        fn vmgenid_bound(&self) -> bool {
            ["/sys/bus/acpi/drivers/vmgenid", "/sys/bus/platform/drivers/vmgenid"].iter().any(|d| {
                std::fs::read_dir(d).is_ok_and(|it| {
                    it.flatten().any(|e| {
                        let n = e.file_name();
                        let n = n.to_string_lossy();
                        n.starts_with("VMGENCTR:") || n.starts_with("VM_GEN_COUNTER:")
                    })
                })
            })
        }

        fn vmfork_notifications(&self) -> io::Result<u64> {
            let log = kmsg()?;
            Ok(log.windows(VMFORK_LINE.len()).filter(|w| *w == VMFORK_LINE).count() as u64)
        }

        fn cohort_empty(&self) -> io::Result<bool> {
            for uid in [crate::settings::AGENT_UID, crate::settings::RUNNER_UID] {
                if !crate::cohort::pids_of(uid).map_err(io::Error::other)?.is_empty() {
                    return Ok(false);
                }
            }
            Ok(true)
        }

        fn no_agent_state(&self) -> io::Result<bool> {
            for d in AGENT_STATE {
                match std::fs::read_dir(d) {
                    Ok(mut it) => {
                        if it.next().is_some() {
                            return Ok(false);
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e),
                }
            }
            Ok(true)
        }

        fn reseed(&mut self, seed: &[u8; 32]) -> io::Result<()> {
            let f = std::fs::OpenOptions::new().read(true).write(true).open("/dev/urandom")?;
            let mut e = Entropy { entropy_count: 256, buf_size: 32, buf: *seed };
            // SAFETY: `e` is a valid rand_pool_info with a 32-byte payload, alive for the call.
            let added = unsafe { libc::ioctl(f.as_raw_fd(), RNDADDENTROPY as _, &mut e) };
            e.buf.fill(0);
            std::hint::black_box(&e.buf);
            check(added)?;
            // SAFETY: RNDRESEEDCRNG takes no argument.
            check(unsafe { libc::ioctl(f.as_raw_fd(), RNDRESEEDCRNG as _, 0) })
        }

        fn getrandom(&mut self, buf: &mut [u8]) -> io::Result<()> {
            let mut done = 0;
            while done < buf.len() {
                // SAFETY: the pointer and length describe the unfilled tail of `buf`.
                let n = unsafe {
                    libc::getrandom(buf[done..].as_mut_ptr().cast(), buf.len() - done, 0)
                };
                if n < 0 {
                    let e = io::Error::last_os_error();
                    if e.kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    return Err(e);
                }
                done += n as usize;
            }
            Ok(())
        }

        fn install_boot_id(&mut self, boot_id: &str) -> io::Result<String> {
            use std::{io::Write, os::unix::fs::OpenOptionsExt};
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o444)
                .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
                .open(BOOT_ID_FILE)?;
            f.write_all(format!("{boot_id}\n").as_bytes())?;
            f.sync_all()?;
            drop(f);
            let src = std::ffi::CString::new(BOOT_ID_FILE)?;
            let dst = std::ffi::CString::new(BOOT_ID)?;
            // SAFETY: valid NUL-terminated paths; no fstype or data for a bind mount.
            check(unsafe {
                libc::mount(
                    src.as_ptr(),
                    dst.as_ptr(),
                    std::ptr::null(),
                    libc::MS_BIND,
                    std::ptr::null(),
                )
            })?;
            // SAFETY: as above; the remount makes the bind read-only.
            check(unsafe {
                libc::mount(
                    std::ptr::null(),
                    dst.as_ptr(),
                    std::ptr::null(),
                    libc::MS_BIND | libc::MS_REMOUNT | libc::MS_RDONLY,
                    std::ptr::null(),
                )
            })?;
            let mut seen = String::new();
            File::open(BOOT_ID)?.take(64).read_to_string(&mut seen)?;
            Ok(seen)
        }

        fn set_realtime(&mut self, ns: u64) -> io::Result<i64> {
            let ts = libc::timespec {
                tv_sec: (ns / 1_000_000_000) as _,
                tv_nsec: (ns % 1_000_000_000) as _,
            };
            // SAFETY: `ts` is a valid timespec for the call's duration.
            check(unsafe { libc::clock_settime(libc::CLOCK_REALTIME, &ts) })?;
            Ok(clock(libc::CLOCK_REALTIME)?.tv_sec as i64)
        }
    }
}

#[cfg(not(target_os = "linux"))]
mod template_imp {
    use super::TemplateSys;
    use std::{fs::File, io};

    fn no<T>() -> io::Result<T> {
        Err(io::Error::from(io::ErrorKind::Unsupported))
    }

    impl crate::template_wait::TemplateHost for TemplateSys {
        type Conn = File;
        fn uptime_ms(&self) -> u64 {
            0
        }
        fn sleep_ms(&mut self, ms: u64) {
            std::thread::sleep(std::time::Duration::from_millis(ms));
        }
        fn dial_restore(&mut self) -> io::Result<File> {
            no()
        }
        fn vmgenid_bound(&self) -> bool {
            false
        }
        fn vmfork_notifications(&self) -> io::Result<u64> {
            no()
        }
        fn cohort_empty(&self) -> io::Result<bool> {
            no()
        }
        fn no_agent_state(&self) -> io::Result<bool> {
            no()
        }
        fn reseed(&mut self, _: &[u8; 32]) -> io::Result<()> {
            no()
        }
        fn getrandom(&mut self, _: &mut [u8]) -> io::Result<()> {
            no()
        }
        fn install_boot_id(&mut self, _: &str) -> io::Result<String> {
            no()
        }
        fn set_realtime(&mut self, _: u64) -> io::Result<i64> {
            no()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Run inside the hardened Docker prototype to exercise its inherited engine filter too.
    /// The same test can run on a root Linux worker with zero inherited filters.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "Linux root only, run with --test-threads=1: forks and drops UID"]
    fn prototype_gate_proves_fds_before_uid_drop_and_filter_after() {
        use std::{fs::File, os::fd::AsRawFd};
        assert_eq!(uid(), 0, "run as root on the worker");
        let parent = proc_status(std::process::id() as i32).unwrap();
        let expected = parent
            .lines()
            .find_map(|l| l.strip_prefix("Seccomp_filters:"))
            .unwrap()
            .trim()
            .parse::<u32>()
            .unwrap() +
            1;
        let exe = File::open("/bin/true").unwrap();
        let null = std::fs::OpenOptions::new().read(true).write(true).open("/dev/null").unwrap();
        let argv = [CString::new("true").unwrap()];
        let env: [CString; 0] = [];
        let cwd = CString::new("/").unwrap();
        let filter = crate::seccomp::build(
            crate::seccomp::Arch::native().unwrap(),
            crate::seccomp::Role::Agent,
        );
        let spawn = Spawn {
            exe: exe.as_raw_fd(),
            argv: &argv,
            env: &env,
            cwd: &cwd,
            stdin: null.as_raw_fd(),
            stdout: null.as_raw_fd(),
            stderr: null.as_raw_fd(),
            drop: Drop {
                uid: 1000,
                gid: 1000,
                nproc: 64,
                nofile: 64,
                fsize: 1 << 20,
                mem: None,
                cpu_s: None,
            },
            filter: &filter,
            pre_drop_fd_check: true,
        };
        struct Child(Option<i32>);
        impl std::ops::Drop for Child {
            fn drop(&mut self) {
                if let Some(pid) = self.0 {
                    let _ = kill9(pid);
                    // SAFETY: this fixture owns this child and no reaper thread runs in the test.
                    unsafe {
                        libc::waitpid(pid, std::ptr::null_mut(), 0);
                    }
                }
            }
        }
        let gated = spawn_pinned(&spawn).unwrap();
        let mut child = Child(Some(gated.pid));
        await_pre_drop(&gated.ready, 3000).unwrap();
        assert_eq!(fd_list(gated.pid).unwrap(), CHILD_FDS);
        let root = proc_status(gated.pid).unwrap();
        assert_eq!(
            root.lines()
                .find_map(|l| l.strip_prefix("Uid:"))
                .unwrap()
                .split_whitespace()
                .collect::<Vec<_>>(),
            ["0", "0", "0", "0"]
        );
        release(&gated.gate, b'C').unwrap();
        await_ready(&gated.ready, 3000).unwrap();
        crate::episode::check_status_with_filters(&proc_status(gated.pid).unwrap(), 1000, expected)
            .unwrap();
        release(&gated.gate, b'E').unwrap();
        assert_eq!(await_exec(&gated.ready, 3000).unwrap(), None);
        let mut status = 0;
        // SAFETY: the pid is our child, status is writable, and no reaper thread is running.
        assert_eq!(unsafe { libc::waitpid(gated.pid, &mut status, 0) }, gated.pid);
        child.0 = None;
        assert!(libc::WIFEXITED(status));
        assert_eq!(libc::WEXITSTATUS(status), 0);
    }

    /// The world pins its interpreter before the gate and ready pipes exist, so the executable can
    /// arrive as descriptor 3 or 4 — exactly the fixed child numbers the gate and ready pipes are
    /// moved to. The child must lift every source above the fixed range first; otherwise the exec
    /// runs whatever now holds descriptor 5, or fails with 127. Root only (uid drop + seccomp).
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "Linux root only, run with --test-threads=1: rewrites descriptors 3 and 4 in-process"]
    fn an_executable_on_a_fixed_child_descriptor_still_execs() {
        use std::os::fd::AsRawFd;
        assert_eq!(uid(), 0, "run as root on the worker");
        for target in [3, 4] {
            // Park whatever the harness holds at `target` first. Then every descriptor the fixture
            // opens is moved above the fixed range and its original dropped, so nothing the fixture
            // owns can sit at 3 or 4 when `target` is overwritten and later restored.
            let saved = unsafe { libc::fcntl(target, libc::F_DUPFD_CLOEXEC, 100) };
            let high = |f: std::fs::File| -> std::os::fd::OwnedFd {
                let fd = unsafe { libc::fcntl(f.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 100) };
                assert!(fd >= 100);
                drop(f);
                unsafe { std::os::fd::FromRawFd::from_raw_fd(fd) }
            };
            let exe = high(std::fs::File::open("/bin/true").unwrap());
            let devnull =
                high(std::fs::OpenOptions::new().read(true).write(true).open("/dev/null").unwrap());
            assert!(unsafe { libc::dup2(exe.as_raw_fd(), target) } == target);
            let argv = [CString::new("true").unwrap()];
            let env: [CString; 0] = [];
            let cwd = CString::new("/").unwrap();
            let filter = crate::seccomp::build(
                crate::seccomp::Arch::native().unwrap(),
                crate::seccomp::Role::Agent,
            );
            let spawn = Spawn {
                exe: target,
                argv: &argv,
                env: &env,
                cwd: &cwd,
                stdin: devnull.as_raw_fd(),
                stdout: devnull.as_raw_fd(),
                stderr: devnull.as_raw_fd(),
                drop: Drop {
                    uid: 1000,
                    gid: 1000,
                    nproc: 64,
                    nofile: 64,
                    fsize: 1 << 20,
                    mem: None,
                    cpu_s: None,
                },
                filter: &filter,
                pre_drop_fd_check: false,
            };
            let gated = spawn_pinned(&spawn).unwrap();
            // restore the harness's descriptor before asserting, so a failure still cleans up
            unsafe {
                if saved >= 0 {
                    libc::dup2(saved, target);
                    libc::close(saved);
                } else {
                    libc::close(target);
                }
            }
            let mut b = [0u8; 1];
            assert_eq!(unsafe { libc::write(gated.gate.as_raw_fd(), b"C".as_ptr().cast(), 1) }, 1);
            assert_eq!(unsafe { libc::read(gated.ready.as_raw_fd(), b.as_mut_ptr().cast(), 1) }, 1);
            assert_eq!(&b, b"R");
            assert_eq!(unsafe { libc::write(gated.gate.as_raw_fd(), b"E".as_ptr().cast(), 1) }, 1);
            let mut status = 0;
            assert_eq!(unsafe { libc::waitpid(gated.pid, &mut status, 0) }, gated.pid);
            assert!(libc::WIFEXITED(status), "status {status:#x}");
            assert_eq!(
                libc::WEXITSTATUS(status),
                0,
                "exe at fd {target}: 127 means the exec was clobbered"
            );
        }
    }

    #[test]
    fn meminfo_parses() {
        assert_eq!(parse_mem_total_mib("MemTotal:        1048576 kB\nMemFree: 1 kB\n"), Some(1024));
        assert_eq!(parse_mem_total_mib("MemFree: 1 kB\n"), None);
    }
}
