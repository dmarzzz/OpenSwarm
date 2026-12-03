//! The seccomp filters (`docs/RUST_GUEST.md` §5), assembled here as classic BPF from per-arch
//! syscall tables: no dependency, no file at run time, both arches buildable and testable on any
//! host. The agent filter is the legacy workload allowlist (`confinement_probe_init.c:141-208`);
//! the runner's removes exec and plain fork. Applying a filter is the one Linux-only part, in
//! `sys.rs`. x86_64 is the mandatory profile; aarch64 is for development.

use std::collections::BTreeSet;

/// One classic BPF instruction, laid out as `struct sock_filter`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(C)]
pub struct Insn {
    pub code: u16,
    pub jt: u8,
    pub jf: u8,
    pub k: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Arch {
    X86_64,
    Aarch64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // Runner is used by the `swarm` crate's runner self-hardening and the tests
pub enum Role {
    Agent,
    Runner,
}

impl Arch {
    pub fn native() -> Option<Arch> {
        match std::env::consts::ARCH {
            "x86_64" => Some(Arch::X86_64),
            "aarch64" => Some(Arch::Aarch64),
            _ => None,
        }
    }
    fn audit(self) -> u32 {
        match self {
            Arch::X86_64 => 0xc000_003e,  // AUDIT_ARCH_X86_64
            Arch::Aarch64 => 0xc000_00b7, // AUDIT_ARCH_AARCH64
        }
    }
}

// BPF opcodes (linux/bpf_common.h, linux/filter.h)
const BPF_LD: u16 = 0x00;
const BPF_W: u16 = 0x00;
const BPF_ABS: u16 = 0x20;
const BPF_ALU: u16 = 0x04;
const BPF_AND: u16 = 0x50;
const BPF_K: u16 = 0x00;
const BPF_JMP: u16 = 0x05;
const BPF_JEQ: u16 = 0x10;
const BPF_JSET: u16 = 0x40;
const BPF_RET: u16 = 0x06;
const MISC_TAX: u16 = 0x07; // BPF_MISC|BPF_TAX
const MISC_TXA: u16 = 0x87; // BPF_MISC|BPF_TXA

/// seccomp return values (linux/seccomp.h)
pub const RET_KILL_PROCESS: u32 = 0x8000_0000;
pub const RET_ERRNO: u32 = 0x0005_0000;
pub const RET_ALLOW: u32 = 0x7fff_0000;
const EPERM: u32 = 1;
const ENOSYS: u32 = 38;

/// `struct seccomp_data` offsets.
const OFF_NR: u32 = 0;
const OFF_ARCH: u32 = 4;
const OFF_ARG0_LO: u32 = 16;

const X32_BIT: u32 = 0x4000_0000;
const CLONE_VM: u32 = 0x0000_0100;
const CLONE_THREAD: u32 = 0x0001_0000;
const CLONE_NEW: u32 = 0x0200_0000 /* NEWCGROUP */
    | 0x0800_0000 /* NEWIPC */
    | 0x4000_0000 /* NEWNET */
    | 0x0002_0000 /* NEWNS */
    | 0x2000_0000 /* NEWPID */
    | 0x1000_0000 /* NEWUSER */
    | 0x0400_0000; /* NEWUTS */
const AF_UNIX: u32 = 1;
const AF_INET: u32 = 2;
const AF_INET6: u32 = 10;

fn stmt(code: u16, k: u32) -> Insn {
    Insn { code, jt: 0, jf: 0, k }
}
fn jump(code: u16, k: u32, jt: u8, jf: u8) -> Insn {
    Insn { code, jt, jf, k }
}

/// The workload allowlist (`confinement_probe_init.c:173-203` plus what musl, glibc and Rust std
/// use on both arches: the `*at` forms, `close_range`, `openat2` excluded). `clone`, `clone3` and
/// `socket` are not listed: they get their own argument checks.
const ALLOW_AGENT: &[&str] = &[
    "read",
    "write",
    "close",
    "openat",
    "newfstatat",
    "poll",
    "fstat",
    "statfs",
    "fstatfs",
    "lseek",
    "fcntl",
    "mmap",
    "munmap",
    "mprotect",
    "brk",
    "madvise",
    "getpid",
    "getppid",
    "getuid",
    "geteuid",
    "getgid",
    "getegid",
    "rt_sigaction",
    "rt_sigprocmask",
    "rt_sigreturn",
    "rt_sigpending",
    "rt_sigtimedwait",
    "rt_sigsuspend",
    "pause",
    "clock_gettime",
    "clock_nanosleep",
    "nanosleep",
    "wait4",
    "kill",
    "exit",
    "exit_group",
    "set_robust_list",
    "getrandom",
    "capget",
    "prlimit64",
    "getrlimit",
    "unlink",
    "unlinkat",
    "readlink",
    "readlinkat",
    "flock",
    "execve",
    "execveat",
    "arch_prctl",
    "set_tid_address",
    "rseq",
    "futex",
    "futex_waitv",
    "sched_getaffinity",
    "sched_yield",
    "getcpu",
    "uname",
    "prctl",
    "ioctl",
    "gettid",
    "tgkill",
    "tkill",
    "dup",
    "dup2",
    "dup3",
    "pipe",
    "pipe2",
    "fork",
    "vfork",
    "waitid",
    "setsid",
    "setpgid",
    "getpgrp",
    "getpgid",
    "getsid",
    "socketpair",
    "connect",
    "bind",
    "listen",
    "accept",
    "accept4",
    "getsockopt",
    "setsockopt",
    "getsockname",
    "getpeername",
    "shutdown",
    "sendto",
    "recvfrom",
    "sendmsg",
    "recvmsg",
    "sendmmsg",
    "recvmmsg",
    "epoll_create1",
    "epoll_ctl",
    "epoll_wait",
    "epoll_pwait",
    "epoll_pwait2",
    "ppoll",
    "pselect6",
    "select",
    "eventfd2",
    "timerfd_create",
    "timerfd_settime",
    "timerfd_gettime",
    "readv",
    "writev",
    "preadv",
    "pwritev",
    "preadv2",
    "pwritev2",
    "pread64",
    "pwrite64",
    "ftruncate",
    "truncate",
    "fsync",
    "fdatasync",
    "sync_file_range",
    "getdents64",
    "access",
    "faccessat",
    "faccessat2",
    "chdir",
    "fchdir",
    "getcwd",
    "umask",
    "mkdir",
    "mkdirat",
    "rmdir",
    "rename",
    "renameat",
    "renameat2",
    "link",
    "linkat",
    "symlink",
    "symlinkat",
    "chmod",
    "fchmod",
    "fchmodat",
    "chown",
    "fchown",
    "fchownat",
    "mknod",
    "mknodat",
    "utimensat",
    "gettimeofday",
    "times",
    "clock_getres",
    "sigaltstack",
    "mremap",
    "msync",
    "statx",
    "open",
    "stat",
    "lstat",
    "close_range",
    "getresuid",
    "getresgid",
    "getgroups",
    "sysinfo",
    "setitimer",
    "getitimer",
    "alarm",
    "timer_create",
    "timer_settime",
    "timer_gettime",
    "timer_delete",
    "fadvise64",
    "fallocate",
    "copy_file_range",
    "sendfile",
    "splice",
    "memfd_create",
    "inotify_init1",
    "inotify_add_watch",
    "inotify_rm_watch",
    "sched_getparam",
    "sched_getscheduler",
    "getpriority",
    "mlock",
    "munlock",
    "membarrier",
    "restart_syscall",
    "getrusage",
];

/// What the runner may not do on top of the agent's list: start a process (its own policy keeps
/// `clone` for threads only).
const RUNNER_REMOVES: &[&str] = &["execve", "execveat", "fork", "vfork"];

/// Never listed anywhere (checked by a test): the classes `docs/RUST_GUEST.md` §5 denies.
#[allow(dead_code)]
pub const DENIED: &[&str] = &[
    "ptrace",
    "process_vm_readv",
    "process_vm_writev",
    "mount",
    "umount2",
    "pivot_root",
    "fsopen",
    "fsconfig",
    "fsmount",
    "fspick",
    "open_tree",
    "move_mount",
    "mount_setattr",
    "unshare",
    "setns",
    "keyctl",
    "add_key",
    "request_key",
    "bpf",
    "perf_event_open",
    "io_uring_setup",
    "io_uring_enter",
    "io_uring_register",
    "setuid",
    "setgid",
    "setreuid",
    "setregid",
    "setresuid",
    "setresgid",
    "setfsuid",
    "setfsgid",
    "setgroups",
    "capset",
    "reboot",
    "init_module",
    "finit_module",
    "delete_module",
    "kexec_load",
    "kexec_file_load",
    "syslog",
    "sethostname",
    "setdomainname",
    "settimeofday",
    "clock_settime",
    "adjtimex",
    "clock_adjtime",
    "personality",
    "userfaultfd",
    "openat2",
    "pidfd_open",
    "pidfd_getfd",
    "pidfd_send_signal",
    "swapon",
    "swapoff",
    "chroot",
    "acct",
    "quotactl",
    "seccomp",
    "setrlimit",
    "sched_setaffinity",
    "sched_setscheduler",
    "setpriority",
    "nfsservctl",
    "vhangup",
];

#[rustfmt::skip]
const X86_64: &[(&str, u32)] = &[
    ("read",0),("write",1),("open",2),("close",3),("stat",4),("fstat",5),("lstat",6),("poll",7),("lseek",8),("mmap",9),
    ("mprotect",10),("munmap",11),("brk",12),("rt_sigaction",13),("rt_sigprocmask",14),("rt_sigreturn",15),("ioctl",16),
    ("pread64",17),("pwrite64",18),("readv",19),("writev",20),("access",21),("pipe",22),("select",23),("sched_yield",24),
    ("mremap",25),("msync",26),("madvise",28),("dup",32),("dup2",33),("pause",34),("nanosleep",35),("getitimer",36),
    ("alarm",37),("setitimer",38),("getpid",39),("sendfile",40),("socket",41),("connect",42),("accept",43),("sendto",44),
    ("recvfrom",45),("sendmsg",46),("recvmsg",47),("shutdown",48),("bind",49),("listen",50),("getsockname",51),
    ("getpeername",52),("socketpair",53),("setsockopt",54),("getsockopt",55),("clone",56),("fork",57),("vfork",58),
    ("execve",59),("exit",60),("wait4",61),("kill",62),("uname",63),("fcntl",72),("flock",73),("fsync",74),("fdatasync",75),
    ("truncate",76),("ftruncate",77),("getcwd",79),("chdir",80),("fchdir",81),("rename",82),("mkdir",83),("rmdir",84),
    ("link",86),("unlink",87),("symlink",88),("readlink",89),("chmod",90),("fchmod",91),("chown",92),("fchown",93),
    ("umask",95),("gettimeofday",96),("getrlimit",97),("getrusage",98),("sysinfo",99),("times",100),("ptrace",101),
    ("getuid",102),("syslog",103),("getgid",104),("setuid",105),("setgid",106),("geteuid",107),("getegid",108),
    ("setpgid",109),("getppid",110),("getpgrp",111),("setsid",112),("setreuid",113),("setregid",114),("getgroups",115),
    ("setgroups",116),("setresuid",117),("getresuid",118),("setresgid",119),("getresgid",120),("getpgid",121),
    ("setfsuid",122),("setfsgid",123),("getsid",124),("capget",125),("capset",126),("rt_sigpending",127),
    ("rt_sigtimedwait",128),("rt_sigsuspend",130),("sigaltstack",131),("mknod",133),("personality",135),("statfs",137),
    ("fstatfs",138),("getpriority",140),("setpriority",141),("sched_getparam",143),("sched_setscheduler",144),
    ("sched_getscheduler",145),("mlock",149),("munlock",150),("vhangup",153),("pivot_root",155),("prctl",157),
    ("arch_prctl",158),("adjtimex",159),("setrlimit",160),("chroot",161),("acct",163),("settimeofday",164),("mount",165),
    ("umount2",166),("swapon",167),("swapoff",168),("reboot",169),("sethostname",170),("setdomainname",171),
    ("init_module",175),("delete_module",176),("quotactl",179),("nfsservctl",180),("gettid",186),("time",201),
    ("futex",202),("sched_setaffinity",203),("sched_getaffinity",204),("getdents64",217),("set_tid_address",218),
    ("restart_syscall",219),("fadvise64",221),("timer_create",222),("timer_settime",223),("timer_gettime",224),
    ("timer_delete",226),("clock_settime",227),("clock_gettime",228),("clock_getres",229),("clock_nanosleep",230),
    ("exit_group",231),("epoll_wait",232),("epoll_ctl",233),("tgkill",234),("kexec_load",246),("waitid",247),
    ("add_key",248),("request_key",249),("keyctl",250),("inotify_init1",294),("inotify_add_watch",254),
    ("inotify_rm_watch",255),("openat",257),("mkdirat",258),("mknodat",259),("fchownat",260),("newfstatat",262),
    ("unlinkat",263),("renameat",264),("linkat",265),("symlinkat",266),("readlinkat",267),("fchmodat",268),
    ("faccessat",269),("pselect6",270),("ppoll",271),("unshare",272),("set_robust_list",273),("splice",275),
    ("sync_file_range",277),("utimensat",280),("epoll_pwait",281),("timerfd_create",283),("fallocate",285),
    ("timerfd_settime",286),("timerfd_gettime",287),("accept4",288),("eventfd2",290),("epoll_create1",291),("dup3",292),
    ("pipe2",293),("preadv",295),("pwritev",296),("recvmmsg",299),("fanotify_init",300),("prlimit64",302),
    ("clock_adjtime",305),("sendmmsg",307),("setns",308),("getcpu",309),("process_vm_readv",310),
    ("process_vm_writev",311),("finit_module",313),("renameat2",316),("seccomp",317),("getrandom",318),
    ("memfd_create",319),("kexec_file_load",320),("bpf",321),("execveat",322),("userfaultfd",323),("membarrier",324),
    ("copy_file_range",326),("preadv2",327),("pwritev2",328),("statx",332),("rseq",334),("pidfd_send_signal",424),
    ("io_uring_setup",425),("io_uring_enter",426),("io_uring_register",427),("open_tree",428),("move_mount",429),
    ("fsopen",430),("fsconfig",431),("fsmount",432),("fspick",433),("pidfd_open",434),("clone3",435),("close_range",436),
    ("openat2",437),("pidfd_getfd",438),("faccessat2",439),("epoll_pwait2",441),("mount_setattr",442),
    ("futex_waitv",449),("perf_event_open",298),("tkill",200),
];

#[rustfmt::skip]
const AARCH64: &[(&str, u32)] = &[
    ("getcwd",17),("eventfd2",19),("epoll_create1",20),("epoll_ctl",21),("epoll_pwait",22),("dup",23),("dup3",24),
    ("fcntl",25),("inotify_init1",26),("inotify_add_watch",27),("inotify_rm_watch",28),("ioctl",29),("flock",32),
    ("mknodat",33),("mkdirat",34),("unlinkat",35),("symlinkat",36),("linkat",37),("renameat",38),("umount2",39),
    ("mount",40),("pivot_root",41),("statfs",43),("fstatfs",44),("truncate",45),("ftruncate",46),("fallocate",47),
    ("faccessat",48),("chdir",49),("fchdir",50),("chroot",51),("fchmod",52),("fchmodat",53),("fchownat",54),("fchown",55),
    ("openat",56),("close",57),("vhangup",58),("pipe2",59),("quotactl",60),("getdents64",61),("lseek",62),("read",63),
    ("write",64),("readv",65),("writev",66),("pread64",67),("pwrite64",68),("preadv",69),("pwritev",70),("sendfile",71),
    ("pselect6",72),("ppoll",73),("splice",76),("readlinkat",78),("newfstatat",79),("fstat",80),("fsync",82),
    ("fdatasync",83),("sync_file_range",84),("timerfd_create",85),("timerfd_settime",86),("timerfd_gettime",87),
    ("utimensat",88),("acct",89),("capget",90),("capset",91),("personality",92),("exit",93),("exit_group",94),
    ("waitid",95),("set_tid_address",96),("unshare",97),("futex",98),("set_robust_list",99),("nanosleep",101),
    ("getitimer",102),("setitimer",103),("kexec_load",104),("init_module",105),("delete_module",106),("timer_create",107),
    ("timer_gettime",108),("timer_settime",110),("timer_delete",111),("clock_settime",112),("clock_gettime",113),
    ("clock_getres",114),("clock_nanosleep",115),("syslog",116),("ptrace",117),("sched_setscheduler",119),
    ("sched_getscheduler",120),("sched_getparam",121),("sched_setaffinity",122),("sched_getaffinity",123),
    ("sched_yield",124),("restart_syscall",128),("kill",129),("tkill",130),("tgkill",131),("sigaltstack",132),
    ("rt_sigsuspend",133),("rt_sigaction",134),("rt_sigprocmask",135),("rt_sigpending",136),("rt_sigtimedwait",137),
    ("rt_sigreturn",139),("setpriority",140),("getpriority",141),("reboot",142),("setregid",143),("setgid",144),
    ("setreuid",145),("setuid",146),("setresuid",147),("getresuid",148),("setresgid",149),("getresgid",150),
    ("setfsuid",151),("setfsgid",152),("times",153),("setpgid",154),("getpgid",155),("getsid",156),("setsid",157),
    ("getgroups",158),("setgroups",159),("uname",160),("sethostname",161),("setdomainname",162),("getrlimit",163),
    ("setrlimit",164),("getrusage",165),("umask",166),("prctl",167),("getcpu",168),("gettimeofday",169),
    ("settimeofday",170),("adjtimex",171),("getpid",172),("getppid",173),("getuid",174),("geteuid",175),("getgid",176),
    ("getegid",177),("gettid",178),("sysinfo",179),("socket",198),("socketpair",199),("bind",200),("listen",201),
    ("accept",202),("connect",203),("getsockname",204),("getpeername",205),("sendto",206),("recvfrom",207),
    ("setsockopt",208),("getsockopt",209),("shutdown",210),("sendmsg",211),("recvmsg",212),("brk",214),("munmap",215),
    ("mremap",216),("add_key",217),("request_key",218),("keyctl",219),("clone",220),("execve",221),("mmap",222),
    ("fadvise64",223),("swapon",224),("swapoff",225),("mprotect",226),("msync",227),("mlock",228),("munlock",229),
    ("madvise",233),("perf_event_open",241),("accept4",242),("recvmmsg",243),("wait4",260),("prlimit64",261),
    ("fanotify_init",262),("clock_adjtime",266),("setns",268),("sendmmsg",269),("process_vm_readv",270),
    ("process_vm_writev",271),("finit_module",273),("renameat2",276),("seccomp",277),("getrandom",278),
    ("memfd_create",279),("bpf",280),("execveat",281),("userfaultfd",282),("membarrier",283),("copy_file_range",285),
    ("preadv2",286),("pwritev2",287),("statx",291),("rseq",293),("kexec_file_load",294),("pidfd_send_signal",424),
    ("io_uring_setup",425),("io_uring_enter",426),("io_uring_register",427),("open_tree",428),("move_mount",429),
    ("fsopen",430),("fsconfig",431),("fsmount",432),("fspick",433),("pidfd_open",434),("clone3",435),("close_range",436),
    ("openat2",437),("pidfd_getfd",438),("faccessat2",439),("epoll_pwait2",441),("mount_setattr",442),
    ("futex_waitv",449),
];

fn table(arch: Arch) -> &'static [(&'static str, u32)] {
    match arch {
        Arch::X86_64 => X86_64,
        Arch::Aarch64 => AARCH64,
    }
}

/// The syscall number of `name` on `arch`, if the arch has it.
pub fn nr(arch: Arch, name: &str) -> Option<u32> {
    table(arch).iter().find(|(n, _)| *n == name).map(|(_, k)| *k)
}

/// The names `role` may call on `arch` (those the arch has).
pub fn allowed(arch: Arch, role: Role) -> Vec<&'static str> {
    ALLOW_AGENT
        .iter()
        .copied()
        .filter(|n| role == Role::Agent || !RUNNER_REMOVES.contains(n))
        .filter(|n| nr(arch, n).is_some())
        .collect()
}

/// Assemble the filter for `arch` and `role`.
pub fn build(arch: Arch, role: Role) -> Vec<Insn> {
    let mut p = Vec::with_capacity(ALLOW_AGENT.len() * 2 + 32);
    // arch check: anything else is killed
    p.push(stmt(BPF_LD | BPF_W | BPF_ABS, OFF_ARCH));
    p.push(jump(BPF_JMP | BPF_JEQ | BPF_K, arch.audit(), 1, 0));
    p.push(stmt(BPF_RET | BPF_K, RET_KILL_PROCESS));
    p.push(stmt(BPF_LD | BPF_W | BPF_ABS, OFF_NR));
    if arch == Arch::X86_64 {
        p.push(jump(BPF_JMP | BPF_JSET | BPF_K, X32_BIT, 0, 1));
        p.push(stmt(BPF_RET | BPF_K, RET_KILL_PROCESS));
    }
    // clone: no namespace flag; the runner also needs CLONE_THREAD|CLONE_VM (a thread, never a
    // process)
    let clone = nr(arch, "clone").expect("every arch has clone");
    match role {
        Role::Agent => {
            p.push(jump(BPF_JMP | BPF_JEQ | BPF_K, clone, 0, 5)); // not clone: skip 5
            p.push(stmt(BPF_LD | BPF_W | BPF_ABS, OFF_ARG0_LO));
            p.push(jump(BPF_JMP | BPF_JSET | BPF_K, CLONE_NEW, 1, 0));
            p.push(stmt(BPF_RET | BPF_K, RET_ALLOW));
            p.push(stmt(BPF_RET | BPF_K, RET_ERRNO | EPERM));
            p.push(stmt(BPF_LD | BPF_W | BPF_ABS, OFF_NR)); // reload nr for the checks below
        }
        Role::Runner => {
            p.push(jump(BPF_JMP | BPF_JEQ | BPF_K, clone, 0, 9)); // not clone: skip 9
            p.push(stmt(BPF_LD | BPF_W | BPF_ABS, OFF_ARG0_LO));
            p.push(jump(BPF_JMP | BPF_JSET | BPF_K, CLONE_NEW, 5, 0)); // a namespace flag: EPERM
            p.push(stmt(MISC_TAX, 0)); // X = flags
            p.push(stmt(BPF_ALU | BPF_AND | BPF_K, CLONE_THREAD | CLONE_VM));
            p.push(jump(BPF_JMP | BPF_JEQ | BPF_K, CLONE_THREAD | CLONE_VM, 0, 2)); // both set: allow
            p.push(stmt(MISC_TXA, 0));
            p.push(stmt(BPF_RET | BPF_K, RET_ALLOW));
            p.push(stmt(BPF_RET | BPF_K, RET_ERRNO | EPERM));
            p.push(stmt(BPF_LD | BPF_W | BPF_ABS, OFF_NR));
        }
    }
    // clone3: ENOSYS, so libc and Rust std fall back to clone
    p.push(jump(BPF_JMP | BPF_JEQ | BPF_K, nr(arch, "clone3").expect("clone3"), 0, 1));
    p.push(stmt(BPF_RET | BPF_K, RET_ERRNO | ENOSYS));
    // socket: AF_UNIX, AF_INET, AF_INET6 only (no vsock, no netlink, no packet)
    p.push(jump(BPF_JMP | BPF_JEQ | BPF_K, nr(arch, "socket").expect("socket"), 0, 7));
    p.push(stmt(BPF_LD | BPF_W | BPF_ABS, OFF_ARG0_LO));
    p.push(jump(BPF_JMP | BPF_JEQ | BPF_K, AF_UNIX, 2, 0));
    p.push(jump(BPF_JMP | BPF_JEQ | BPF_K, AF_INET, 1, 0));
    p.push(jump(BPF_JMP | BPF_JEQ | BPF_K, AF_INET6, 0, 1));
    p.push(stmt(BPF_RET | BPF_K, RET_ALLOW));
    p.push(stmt(BPF_RET | BPF_K, RET_ERRNO | EPERM));
    p.push(stmt(BPF_LD | BPF_W | BPF_ABS, OFF_NR));
    // the allowlist
    for name in allowed(arch, role) {
        p.push(jump(BPF_JMP | BPF_JEQ | BPF_K, nr(arch, name).expect("filtered above"), 0, 1));
        p.push(stmt(BPF_RET | BPF_K, RET_ALLOW));
    }
    p.push(stmt(BPF_RET | BPF_K, RET_ERRNO | EPERM));
    p
}

/// Every jump target is inside the program (what the kernel checks at load time, checked here on
/// any host).
#[allow(dead_code)]
pub fn well_formed(p: &[Insn]) -> Result<(), String> {
    if p.is_empty() || p.len() > 4096 {
        return Err(format!("{} instructions", p.len()));
    }
    for (i, insn) in p.iter().enumerate() {
        if insn.code & 0x07 == BPF_JMP {
            for t in [insn.jt, insn.jf] {
                if i + 1 + t as usize >= p.len() {
                    return Err(format!("instruction {i} jumps past the end"));
                }
            }
        }
    }
    if p.last().map(|i| i.code & 0x07) != Some(BPF_RET) {
        return Err("the program does not end in a return".into());
    }
    Ok(())
}

/// Run the filter on one `seccomp_data` (`nr`, `arch`, `arg0`): what the kernel would return. Tests
/// only; a minimal interpreter for the opcodes [`build`] emits.
#[allow(dead_code)]
pub fn eval(p: &[Insn], nr: u32, arch: u32, arg0: u64) -> u32 {
    let load = |off: u32| -> u32 {
        match off {
            OFF_NR => nr,
            OFF_ARCH => arch,
            OFF_ARG0_LO => arg0 as u32,
            _ => panic!("unexpected load offset {off}"),
        }
    };
    let (mut a, mut x, mut pc) = (0u32, 0u32, 0usize);
    loop {
        let i = p[pc];
        match i.code {
            c if c == BPF_LD | BPF_W | BPF_ABS => a = load(i.k),
            c if c == BPF_ALU | BPF_AND | BPF_K => a &= i.k,
            MISC_TAX => x = a,
            MISC_TXA => a = x,
            c if c == BPF_JMP | BPF_JEQ | BPF_K => {
                pc += if a == i.k { i.jt } else { i.jf } as usize
            }
            c if c == BPF_JMP | BPF_JSET | BPF_K => {
                pc += if a & i.k != 0 { i.jt } else { i.jf } as usize
            }
            c if c == BPF_RET | BPF_K => return i.k,
            other => panic!("unexpected opcode {other:#x}"),
        }
        pc += 1;
    }
}

/// The names in the allowlists that are not in [`DENIED`]: a build-time sanity check used by the
/// tests.
#[allow(dead_code)]
pub fn overlap() -> Vec<&'static str> {
    let denied: BTreeSet<&str> = DENIED.iter().copied().collect();
    ALLOW_AGENT.iter().copied().filter(|n| denied.contains(n)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const ARCHES: [Arch; 2] = [Arch::X86_64, Arch::Aarch64];

    #[test]
    fn programs_are_well_formed_on_both_arches() {
        for arch in ARCHES {
            for role in [Role::Agent, Role::Runner] {
                let p = build(arch, role);
                well_formed(&p).unwrap();
                assert!(p.len() < 600, "{arch:?} {role:?}: {} instructions", p.len());
            }
        }
        assert!(overlap().is_empty(), "allowed and denied overlap: {:?}", overlap());
        for n in ALLOW_AGENT {
            assert!(
                nr(Arch::X86_64, n).is_some() || nr(Arch::Aarch64, n).is_some(),
                "{n} is in no table"
            );
        }
        let dup: Vec<_> = X86_64
            .iter()
            .filter(|(n, _)| X86_64.iter().filter(|(m, _)| m == n).count() > 1)
            .collect();
        assert!(dup.is_empty(), "{dup:?}");
    }

    fn run(arch: Arch, role: Role, name: &str, arg0: u64) -> u32 {
        eval(&build(arch, role), nr(arch, name).unwrap(), arch.audit(), arg0)
    }

    #[test]
    fn the_filter_decides_as_the_adr_says() {
        const SIGCHLD: u64 = 17;
        for arch in ARCHES {
            for role in [Role::Agent, Role::Runner] {
                assert_eq!(run(arch, role, "openat", 0), RET_ALLOW, "{arch:?} {role:?}");
                assert_eq!(run(arch, role, "ptrace", 0), RET_ERRNO | EPERM);
                assert_eq!(run(arch, role, "unshare", 0), RET_ERRNO | EPERM);
                assert_eq!(run(arch, role, "mount", 0), RET_ERRNO | EPERM);
                assert_eq!(run(arch, role, "keyctl", 0), RET_ERRNO | EPERM);
                assert_eq!(run(arch, role, "bpf", 0), RET_ERRNO | EPERM);
                assert_eq!(run(arch, role, "setuid", 0), RET_ERRNO | EPERM);
                assert_eq!(run(arch, role, "clone3", 0), RET_ERRNO | ENOSYS);
                assert_eq!(
                    run(arch, role, "clone", 0x1000_0000 | SIGCHLD),
                    RET_ERRNO | EPERM,
                    "CLONE_NEWUSER"
                );
                assert_eq!(
                    run(arch, role, "clone", (CLONE_THREAD | CLONE_VM | 0x200) as u64),
                    RET_ALLOW,
                    "a thread"
                );
                assert_eq!(run(arch, role, "socket", AF_UNIX as u64), RET_ALLOW);
                assert_eq!(run(arch, role, "socket", AF_INET6 as u64), RET_ALLOW);
                assert_eq!(run(arch, role, "socket", 40), RET_ERRNO | EPERM, "AF_VSOCK");
                assert_eq!(run(arch, role, "socket", 16), RET_ERRNO | EPERM, "AF_NETLINK");
                assert_eq!(
                    eval(&build(arch, role), 0, 0x1234, 0),
                    RET_KILL_PROCESS,
                    "foreign arch"
                );
            }
            // only the agent may make a process
            assert_eq!(run(arch, Role::Agent, "clone", SIGCHLD), RET_ALLOW);
            assert_eq!(run(arch, Role::Runner, "clone", SIGCHLD), RET_ERRNO | EPERM);
            assert_eq!(
                run(arch, Role::Runner, "clone", CLONE_VM as u64 | SIGCHLD),
                RET_ERRNO | EPERM,
                "vfork-like"
            );
            assert_eq!(run(arch, Role::Agent, "execve", 0), RET_ALLOW);
            assert_eq!(run(arch, Role::Runner, "execve", 0), RET_ERRNO | EPERM);
        }
        assert_eq!(run(Arch::X86_64, Role::Agent, "fork", 0), RET_ALLOW);
        assert_eq!(run(Arch::X86_64, Role::Runner, "fork", 0), RET_ERRNO | EPERM);
        assert_eq!(
            eval(&build(Arch::X86_64, Role::Agent), X32_BIT | 2, Arch::X86_64.audit(), 0),
            RET_KILL_PROCESS
        );
    }
}
