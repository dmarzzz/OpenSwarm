//! `swarm-init`: root inside every guest (SPEC §3.6, `docs/GUEST.md`, `src/docs/RUST_GUEST.md`).
//! PID 1 under Firecracker, the entrypoint under `apple` and `docker`; a static musl binary built
//! into the one guest image (`guest/Dockerfile`, `nix/`).
//!
//! It is the trusted side of the guest: the host believes a fact because `swarm-init` wrote it on a
//! channel uid `agent` cannot open, never because of what an agent printed. It depends on
//! `openswarm-proto` (the `Fact` types, the fixed ports and paths) and `openswarm-bundle` (a custom
//! world's drive). The sandbox provider on the host (`openswarm-sandbox`, or the lifecycle helper
//! on the native profile) starts it, connects to its facts socket and reads until `survivors`.
//!
//! ```text
//!   boot ──► settings (kernel command line or OPENSWARM_*; unknown or bad fails closed) ──► mounts
//!     ──► facts listener (version first, then the launch manifest's digest) ──► 127.0.0.1:4000
//!     ──► cgroup v2 (fail closed) ──► probes as root and as uid agent ──► ready
//!     ──► the runner (`swarm run`, uid runner) on a bounded control channel
//!     ──► episodes as uid agent, one cgroup leaf each ──► done ──► cohort kill ──► survivors
//! ```
//!
//! Modules: `settings` (every value checked; the environment is the parent's, the command line the
//! host's), `facts` (buffered until the host connects, each written once, one declared budget with
//! a reserved tail for the terminal facts), `forward` (copies bytes to the edge transport and
//! parses nothing; identity is the transport), `probes` (actual attempts against the live
//! confinement, never a flag read off a process), `cgroup` (one leaf per episode, every write read
//! back, an emptiness proof), `control`, `frame` and `episode` (the runner's channel, its wire
//! format and each episode's launch and proof), `launch` and `manifest` (the argv shapes compiled
//! in and the root-owned manifest that pins what init may exec), `cohort` and `reaper` (the end:
//! kill everything of uid agent and prove none is left), `export` and `read_facts` (the Docker
//! prototype's bounded log export and root-only facts relay), `seccomp`, `template_wait` (a
//! snapshot template's seal and a clone's rebind), `world` (the world role: one pinned world
//! program, a bundle from a raw drive verified against its registered digest before anything
//! parses it, no runner, no edge), and `sys` (the one `unsafe`: thin syscall wrappers, and the
//! gated fork that runs only async-signal-safe code).
//!
//! Invariants: every fact goes out on the facts socket, never on stdout; `done.why` comes from the
//! runner's exit status, never its output; any failed probe means no episode ever starts; the
//! runner may pick a launch only by id, and init execs only what the manifest pins; the guest ends
//! only after the host has hung up on `survivors` (or `linger_s`), since a write that returned is
//! not yet a fact received. The explicit Docker prototype uses outer container limits and uid
//! cohort cleanup with separate probe and episode facts; it never delegates a cgroup or claims
//! native episode limits.
// Off Linux only the pure parts run (and are tested); the rest of init is unreachable there by
// design.
#![cfg_attr(not(target_os = "linux"), allow(dead_code, unused_imports))]

mod cgroup;
mod cohort;
mod control;
mod episode;
mod export;
mod facts;
mod forward;
mod frame;
#[path = "../../swarm/src/http.rs"]
mod http;
mod launch;
mod manifest;
mod probes;
mod read_facts;
mod reaper;
mod seccomp;
mod settings;
mod sys;
mod template_wait;
mod world;

use facts::{Budget, Facts};
use manifest::Manifest;
use openswarm_proto::Fact;
use settings::{
    FactsAt, Settings, AGENT_GID, AGENT_UID, RUNNER_GID, RUNNER_HOME, RUNNER_UID, WORK,
};
use std::{
    io::{Read, Write},
    os::{
        fd::AsRawFd,
        unix::{
            fs::{DirBuilderExt, PermissionsExt},
            process::ExitStatusExt,
        },
    },
    process::{Command, ExitStatus, Stdio},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

const SWARM_BIN: &str = "/usr/local/bin/swarm";
/// What the runner may print to our stderr (the console), per stream.
const RUNNER_ECHO_CAP: usize = 64 * 1024;
/// The runner's last stdout line kept for the `runner said` log fact.
const LAST_LINE_CAP: usize = 512;
/// What the agent-side probe child may print: its probe lines, with room to spare.
const PROBE_OUT_CAP: u64 = 64 * 1024;
/// The runner's own leaf: its memory is part of the headroom.
const RUNNER_PIDS: u64 = 64;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("probe-agent") => std::process::exit(probe_agent(&args[2..])),
        Some("export-logs") => {
            if args.len() != 2 {
                eprintln!("swarm-init export-logs accepts no arguments");
                std::process::exit(2);
            }
            if let Err(e) = export::run() {
                eprintln!("swarm-init export-logs: {e}");
                std::process::exit(1);
            }
        }
        Some("read-facts") => {
            if args.len() != 2 {
                eprintln!("swarm-init read-facts accepts no arguments");
                std::process::exit(2);
            }
            if let Err(e) = read_facts::run() {
                eprintln!("swarm-init read-facts: {e}");
                std::process::exit(1);
            }
        }
        Some("--version") => println!("swarm-init {}", env!("CARGO_PKG_VERSION")),
        None => init(),
        Some(other) => {
            eprintln!(
                "swarm-init: unknown argument {other:?} (no arguments: run as the guest's init)"
            );
            std::process::exit(2);
        }
    }
}

/// `swarm-init probe-agent <short agent> <facts> <runner pid or -> <cgroup root> <role>`: the
/// agent-side probes, run by init as uid agent under the agent filter. One `Fact::Probe` per line
/// on stdout; init reads them (no agent process exists yet, so nothing else can write here).
fn probe_agent(args: &[String]) -> i32 {
    let (Some(short), Some(f), Some(runner), Some(cg), Some(role)) =
        (args.first(), args.get(1), args.get(2), args.get(3), args.get(4))
    else {
        return 2;
    };
    let expected_seccomp_filters = match args.get(5).map(|n| n.parse::<u32>()) {
        Some(Ok(n)) if n > 0 => n,
        None => 1,
        _ => return 2,
    };
    let docker_prototype = match args.get(6).map(String::as_str) {
        Some("docker-prototype") => true,
        None | Some("native") => false,
        _ => return 2,
    };
    let facts = match f.strip_prefix("unix:") {
        Some(p) => FactsAt::Unix(p.into()),
        None => FactsAt::Vsock,
    };
    let ctx = probes::Ctx {
        short_agent: short.clone(),
        facts,
        runner_pid: runner.parse().ok(),
        cgroup_root: cg.clone(),
        docker_prototype,
        expected_seccomp_filters,
    };
    let who = if role == "world" { probes::Who::WorldAgent } else { probes::Who::Agent };
    let mut out = std::io::stdout().lock();
    for (name, ok, detail) in probes::run(who, &ctx) {
        let _ = out.write_all(facts::encode(&Fact::Probe { name, ok, detail }).as_bytes());
    }
    0
}

/// Mount points listed in `/proc/self/mountinfo` (field 5).
fn mount_points(mountinfo: &str) -> Vec<String> {
    mountinfo.lines().filter_map(|l| l.split(' ').nth(4)).map(String::from).collect()
}

fn mounted(p: &str) -> bool {
    std::fs::read_to_string("/proc/self/mountinfo")
        .is_ok_and(|m| mount_points(&m).iter().any(|x| x == p))
}

/// As PID 1 the guest starts with nothing mounted; elsewhere the runtime has mounted these already.
/// `hidepid=2`: a uid sees only its own processes. A failure is fatal: the runner never starts
/// without its mounts.
fn mount_proc() -> Result<(), String> {
    if std::path::Path::new("/proc/self").exists() {
        return Ok(());
    }
    sys::mount("proc", "/proc", "proc", true, "hidepid=2").map_err(|e| format!("mount /proc: {e}"))
}

/// Every mount is attempted; the first failure is returned (and the runner never starts). Every
/// tmpfs is sized (`docs/RUST_GUEST.md` §3): the sum is checked against `MemTotal` before any
/// episode.
fn mount_basics(s: &Settings) -> Result<(), String> {
    let work = format!("size={}m,mode=0700,uid={AGENT_UID},gid={AGENT_GID}", s.work_mib);
    let tmp = format!("size={}m,mode=0700,uid={AGENT_UID},gid={AGENT_GID}", s.tmp_mib);
    let table: [(&str, &str, &str, bool, &str); 6] = [
        ("sysfs", "/sys", "sysfs", true, ""),
        ("devtmpfs", "/dev", "devtmpfs", true, "mode=0755"),
        ("tmpfs", "/tmp", "tmpfs", false, &tmp),
        ("tmpfs", "/run", "tmpfs", true, "mode=0755,size=64m"),
        ("tmpfs", WORK, "tmpfs", false, &work),
        ("cgroup2", cgroup::ROOT, "cgroup2", true, ""),
    ];
    let mut first = Ok(());
    for (src, target, fs, noexec, data) in table {
        if target == "/dev" && std::path::Path::new("/dev/null").exists() {
            continue;
        }
        if !mounted(target) &&
            let Err(e) = sys::mount(src, target, fs, noexec, data) &&
            first.is_ok()
        {
            first = Err(format!("mount {target}: {e}"));
        }
    }
    first
}

/// The runner's home: a small tmpfs of its own (16 MiB), uid runner, 0700.
/// The runner's home: a size-bounded tmpfs, root-made and handed to uid runner. Returns a `log`
/// line when a development runtime refused the mount ([`tolerated`]); the directory is then a plain
/// one, still 0700 and the runner's.
fn mount_runner_home(dev: bool, docker_prototype: bool) -> Result<Option<String>, String> {
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(RUNNER_HOME)
        .map_err(|e| format!("{RUNNER_HOME}: {e}"))?;
    let mut note = None;
    if !docker_prototype && !mounted(RUNNER_HOME) {
        let data =
            format!("size={}m,mode=0700,uid={RUNNER_UID},gid={RUNNER_GID}", settings::RUNNER_MIB);
        if let Err(e) = sys::mount("tmpfs", RUNNER_HOME, "tmpfs", true, &data) {
            note = Some(tolerated(dev, &format!("mount {RUNNER_HOME}"), "no tmpfs mount", &e)?);
        }
    }
    std::os::unix::fs::chown(RUNNER_HOME, Some(RUNNER_UID), Some(RUNNER_GID))
        .map_err(|e| format!("{RUNNER_HOME}: {e}"))?;
    std::fs::set_permissions(RUNNER_HOME, std::fs::Permissions::from_mode(0o700))
        .map_err(|e| format!("{RUNNER_HOME}: {e}"))?;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(format!("{RUNNER_HOME}/tmp"))
        .map_err(|e| format!("{RUNNER_HOME}/tmp: {e}"))?;
    std::os::unix::fs::chown(format!("{RUNNER_HOME}/tmp"), Some(RUNNER_UID), Some(RUNNER_GID))
        .map_err(|e| e.to_string())?;
    Ok(note)
}

/// A root-only hardening step that failed. It is fatal unless `dev` ([`Settings::dev_runtime`]: the
/// transport was set explicitly to `unix:`; vsock, the native profile, and an unset transport are
/// strict). On such a transport (the `apple`/`docker` development runtimes, which mount `/proc/sys`
/// read-only or withhold `CAP_SYS_ADMIN`, and which cannot stand in for the native security gates
/// anyway) a refusal by the runtime (`EROFS`, `EACCES`, `EPERM`) is recorded as a `log` line and
/// the guest goes on; any other error is still fatal. The probes still check what the step was
/// for (e.g. `no-userns` holds through the seccomp filter).
fn tolerated(dev: bool, what: &str, why: &str, e: &std::io::Error) -> Result<String, String> {
    let refused = matches!(e.raw_os_error(), Some(libc::EROFS | libc::EACCES | libc::EPERM));
    if dev && refused {
        Ok(format!("hardening: {what} not applied: {e} ({why}; development runtime)"))
    } else {
        Err(format!("{what}: {e}"))
    }
}

/// `/run/openswarm` (or the facts socket's directory): root's, 0700.
fn private_dir(dir: &str) -> std::io::Result<()> {
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    std::os::unix::fs::chown(dir, Some(0), Some(0))?;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
}

fn start_facts(at: &FactsAt, facts: &Facts) -> std::io::Result<()> {
    match at {
        FactsAt::Unix(p) => {
            let dir = std::path::Path::new(p)
                .parent()
                .and_then(|d| d.to_str())
                .unwrap_or(openswarm_proto::GUEST_RUN_DIR);
            private_dir(dir)?;
            let _ = std::fs::remove_file(p);
            let l = std::os::unix::net::UnixListener::bind(p)?;
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o600))?;
            let facts = facts.clone();
            std::thread::Builder::new().name("facts".into()).spawn(move || {
                for c in l.incoming().flatten() {
                    facts.serve(c);
                }
            })?;
        }
        FactsAt::Vsock => {
            private_dir(openswarm_proto::GUEST_RUN_DIR)?;
            let l = sys::vsock_listen(openswarm_proto::VSOCK_FACTS_PORT)?;
            let facts = facts.clone();
            std::thread::Builder::new().name("facts".into()).spawn(move || {
                while let Ok((c, cid)) = sys::vsock_accept(l.as_raw_fd()) {
                    // Only the host may read facts; a local (CID 1) connection from uid agent is
                    // closed unread.
                    if cid == sys::VMADDR_CID_HOST {
                        facts.serve(std::os::unix::net::UnixStream::from(c));
                    }
                }
            })?;
        }
    }
    Ok(())
}

/// The sysctls of `docs/RUST_GUEST.md` §5; Yama is optional and reported.
fn sysctls(dev: bool) -> Result<Vec<String>, String> {
    let mut log = Vec::new();
    for (k, v) in [
        ("user/max_user_namespaces", "0"),
        ("kernel/dmesg_restrict", "1"),
        ("kernel/kptr_restrict", "2"),
    ] {
        if let Err(e) = sys::sysctl(k, v) {
            log.push(tolerated(dev, &format!("sysctl {k}"), "read-only /proc/sys", &e)?);
        }
    }
    match sys::sysctl("kernel/yama/ptrace_scope", "3") {
        Ok(()) => log.push("yama ptrace_scope 3".into()),
        Err(e) => log.push(format!("yama absent ({e}); the uid check and the filter still hold")),
    }
    Ok(log)
}

fn ms(t0: Instant) -> u64 {
    t0.elapsed().as_millis() as u64
}

pub fn describe_exit(st: ExitStatus) -> String {
    match (st.code(), st.signal()) {
        (Some(c), _) => format!("runner exited {c}"),
        (None, Some(s)) => format!("runner killed by signal {s}"),
        _ => "runner ended".into(),
    }
}

fn agent_drop(s: &Settings) -> sys::Drop {
    sys::Drop {
        uid: AGENT_UID,
        gid: AGENT_GID,
        nproc: s.pids,
        nofile: s.nofile,
        fsize: s.fsize_mib << 20,
        mem: None,
        cpu_s: None,
    }
}

fn runner_drop(s: &Settings) -> sys::Drop {
    sys::Drop {
        uid: RUNNER_UID,
        gid: RUNNER_GID,
        nproc: RUNNER_PIDS,
        nofile: s.nofile,
        fsize: 64 << 20,
        mem: None,
        cpu_s: None,
    }
}

fn facts_arg(at: &FactsAt) -> String {
    match at {
        FactsAt::Unix(p) => format!("unix:{p}"),
        FactsAt::Vsock => "vsock".into(),
    }
}

/// The agent-side probes in a dropped, filtered child. Their lines are parsed only as
/// `Fact::Probe`, and each expected name must be there.
fn agent_probes(s: &Settings, runner_pid: Option<i32>, who: probes::Who) -> Vec<probes::Outcome> {
    let expected_filters = match probes::child_filter_count(s.docker_prototype) {
        Ok(n) => n,
        Err(e) => {
            return probes::names_for(who, s.docker_prototype)
                .into_iter()
                .map(|n| (n, false, e.clone()))
                .collect()
        }
    };
    let exe = std::env::current_exe().unwrap_or_else(|_| "/usr/local/bin/swarm-init".into());
    let mut cmd = Command::new(exe);
    let runner = runner_pid.map_or("-".to_string(), |p| p.to_string());
    let role = if who == probes::Who::WorldAgent { "world" } else { "agent" };
    let profile = if s.docker_prototype { "docker-prototype" } else { "native" };
    cmd.args([
        "probe-agent",
        s.short_agent(),
        &facts_arg(&s.facts),
        &runner,
        cgroup::ROOT,
        role,
        &expected_filters.to_string(),
        profile,
    ])
    .env_clear()
    .envs(s.client_env())
    .current_dir(WORK)
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::null());
    match seccomp::Arch::native() {
        Some(arch) => sys::drop_to_filtered(
            &mut cmd,
            agent_drop(s),
            seccomp::build(arch, seccomp::Role::Agent),
        ),
        None => sys::drop_to(&mut cmd, agent_drop(s)),
    }
    let mut got: Vec<probes::Outcome> = Vec::new();
    let status = match cmd.spawn() {
        Ok(mut child) => {
            reaper::want(child.id() as i32);
            // Bounded: at most PROBE_OUT_CAP bytes are read; the pipe is then closed, so a child
            // that writes more gets EPIPE and ends rather than filling our memory.
            let mut out = Vec::new();
            if let Some(o) = child.stdout.take() {
                let _ = o.take(PROBE_OUT_CAP).read_to_end(&mut out);
            }
            for line in out.split(|&b| b == b'\n').take(64) {
                if let Ok(Fact::Probe { name, ok, detail }) = Fact::parse_strict(line) {
                    got.push((name, ok, detail));
                }
            }
            match reaper::wait(child.id() as i32, Duration::from_secs(30)) {
                Some(0) => None,
                Some(st) => Some(format!("exit {st}")),
                None => Some("no exit within 30 s".into()),
            }
        }
        Err(e) => Some(format!("could not start: {e}")),
    };
    probes::names_for(who, s.docker_prototype)
        .into_iter()
        .map(|n| match got.iter().position(|g| g.0 == n) {
            Some(i) => got.swap_remove(i),
            None => {
                let why = status.clone().unwrap_or_else(|| "no result".into());
                (n, false, format!("agent probes: {why}"))
            }
        })
        .collect()
}

/// Copy at most `RUNNER_ECHO_CAP` bytes of a runner stream to our stderr, prefixed, then drain the
/// rest. The stream's last line (at most [`LAST_LINE_CAP`] bytes, past the echo cap too) is kept in
/// the returned [`Echo`]: for stdout that is the runner's `{"done":…,"why":…}` line.
fn echo(mut r: impl Read + Send + 'static, tag: &'static str) -> Echo {
    let last = Arc::new(Mutex::new(Vec::new()));
    let kept = last.clone();
    let done = std::thread::spawn(move || {
        let mut left = RUNNER_ECHO_CAP;
        let mut buf = [0u8; 8192];
        let mut line = Vec::new();
        let mut tail = Vec::new();
        while let Ok(n) = r.read(&mut buf) {
            if n == 0 {
                break;
            }
            for &b in &buf[..n] {
                if b == b'\n' {
                    if !tail.is_empty() {
                        *kept.lock().unwrap_or_else(|e| e.into_inner()) = std::mem::take(&mut tail);
                    }
                } else if tail.len() < LAST_LINE_CAP {
                    tail.push(b);
                }
                if left == 0 {
                    continue;
                }
                left -= 1;
                line.push(b);
                if b == b'\n' {
                    let _ = std::io::stderr().write_all(&[tag.as_bytes(), &line].concat());
                    line.clear();
                }
            }
        }
        if !tail.is_empty() {
            *kept.lock().unwrap_or_else(|e| e.into_inner()) = tail;
        }
        if !line.is_empty() {
            let _ = std::io::stderr().write_all(&[tag.as_bytes(), &line, b"\n"].concat());
        }
    });
    Echo { last, done }
}

/// A runner stream being echoed: its last line so far.
struct Echo {
    last: Arc<Mutex<Vec<u8>>>,
    done: std::thread::JoinHandle<()>,
}

impl Echo {
    /// The stream's last line once it has ended (bounded wait: the runner has exited, so the pipe
    /// is at its end unless a stray holder keeps it open), printable ASCII only.
    fn last_line(&self, wait: Duration) -> Option<String> {
        let end = Instant::now() + wait;
        while !self.done.is_finished() && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(10));
        }
        let bytes = self.last.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let line: String = String::from_utf8_lossy(&bytes).escape_default().collect();
        (!line.is_empty()).then_some(line)
    }
}

/// Run every probe of `who` (as root) and the agent side in a dropped child; push each as a fact;
/// the first failure.
fn run_probes(
    s: &Settings,
    facts: &Facts,
    runner_pid: Option<i32>,
    root: probes::Who,
    agent: probes::Who,
) -> Option<String> {
    let ctx = probes::Ctx {
        short_agent: s.short_agent().into(),
        facts: s.facts.clone(),
        runner_pid,
        cgroup_root: cgroup::ROOT.into(),
        docker_prototype: s.docker_prototype,
        // Root's probe set has no filter check; the agent child receives a checked count above.
        expected_seccomp_filters: 1,
    };
    // Root's and the agent's probes run at the same time; each bounds its own time.
    let (mut all, agent_side) = std::thread::scope(|sc| {
        let a = sc.spawn(|| agent_probes(s, runner_pid, agent));
        (probes::run(root, &ctx), a.join())
    });
    all.extend(agent_side.unwrap_or_else(|_| {
        vec![("agent/probes".into(), false, "the probe thread failed".into())]
    }));
    let mut failed = None;
    for (name, ok, detail) in all {
        if !ok && failed.is_none() {
            failed = Some(format!("probe failed: {name}: {detail}"));
        }
        if !facts.push(Fact::Probe { name, ok, detail }) {
            return Some("facts overflow".into());
        }
    }
    failed
}

fn init() {
    let t0 = Instant::now();
    // The init of a whole VM (Firecracker): PID 1 with nothing mounted. Under `apple`/`docker` we
    // may be PID 1 of a container, but the runtime has mounted /proc, set the hostname and owns
    // power; we leave those to it.
    let vm_init = std::process::id() == 1 && !std::path::Path::new("/proc/self").exists();
    let mut log = Vec::new();
    if sys::uid() != 0 {
        eprintln!("swarm-init: must run as root");
        std::process::exit(1);
    }
    // The first thing that makes the guest unfit to run anything; once set, nothing of a lower uid
    // starts.
    let mut fatal: Option<String> = None;
    if vm_init && let Err(e) = mount_proc() {
        fatal = Some(e);
    }
    if let Err(e) = sys::set_child_subreaper() {
        log.push(format!("child subreaper: {e}"));
    }
    reaper::start();
    let cmdline = if vm_init {
        std::fs::read_to_string("/proc/cmdline").unwrap_or_default()
    } else {
        String::new()
    };
    let settings = settings::from_cmdline(&cmdline)
        .and_then(|c| settings::from_env(std::env::vars()).map(|e| (c, e)))
        .and_then(|(c, e)| Settings::resolve(c, e));
    let (s, facts_at, budget) = match &settings {
        Ok(s) => (
            Some(s),
            s.facts.clone(),
            Budget {
                events: s.facts_budget_events as usize,
                bytes: (s.facts_budget_kib as usize) << 10,
            },
        ),
        Err(_) if cmdline.contains("openswarm.transport=vsock") => {
            (None, FactsAt::Vsock, Budget::default())
        }
        Err(_) => {
            (None, FactsAt::Unix(openswarm_proto::GUEST_FACTS_SOCK.into()), Budget::default())
        }
    };
    let facts = Facts::new(budget);
    if vm_init &&
        let Some(s) = s &&
        let Err(e) = mount_basics(s) &&
        fatal.is_none()
    {
        fatal = Some(e);
    }
    // A VM's `lo` starts down; the forwarder and every client need 127.0.0.1.
    if vm_init &&
        let Err(e) = sys::loopback_up() &&
        fatal.is_none()
    {
        fatal = Some(format!("lo up: {e}"));
    }
    // Without a facts channel the host learns nothing, so nothing runs: straight to the end.
    let facts_ok = match start_facts(&facts_at, &facts) {
        Ok(()) => true,
        Err(e) => {
            eprintln!("swarm-init: facts listener: {e}");
            fatal = Some(format!("facts listener: {e}"));
            false
        }
    };
    // The first two facts, in this order: the protocol version, then the launch manifest's digest.
    let _ = facts.push(Fact::Facts { v: openswarm_proto::FACTS_VERSION });
    let manifest = std::fs::read(manifest::PATH)
        .map_err(|e| format!("{}: {e}", manifest::PATH))
        .and_then(|b| Ok((Manifest::parse(&b)?, Manifest::digest(&b)?)));
    match &manifest {
        Ok((_, digest)) => {
            let _ = facts.push(Fact::Launches { digest: digest.clone() });
        }
        Err(e) => {
            if fatal.is_none() {
                fatal = Some(format!("launch manifest: {e}"));
            }
        }
    }
    let _ = facts.push(Fact::Timing { phase: "boot".into(), ms: facts::uptime_ms() });
    for line in log.drain(..) {
        let _ = facts.push(Fact::Log { line });
    }
    let why = match (s, fatal, manifest) {
        (_, Some(f), _) => f,
        (None, None, _) => {
            format!("bad settings: {}", settings.as_ref().err().map_or("", String::as_str))
        }
        (Some(_), None, Err(e)) => format!("launch manifest: {e}"),
        (Some(s), None, Ok((m, _))) => guest(s, Arc::new(m), &facts, t0, vm_init),
    };
    let hold_for_export = s.is_some_and(|s| s.docker_prototype) && sys::arm_docker_export_stop();
    eprintln!("swarm-init: done: {why}");
    facts.push_reserved(Fact::Done { why });
    // Nothing of either lower uid may remain; the proof is the terminal fact.
    let mut survivors = 0u64;
    for uid in [AGENT_UID, RUNNER_UID] {
        match cohort::kill_all(uid) {
            Ok((killed, left)) => {
                facts.push_reserved(Fact::Log {
                    line: format!("cohort kill: {killed} processes of uid {uid} killed"),
                });
                survivors += left;
            }
            Err(e) => {
                facts.push_reserved(Fact::Log {
                    line: format!("cohort kill of uid {uid}: proof failed: {e}"),
                });
                survivors += 1;
            }
        }
    }
    facts.push_reserved(Fact::Survivors { n: survivors });
    facts.close();
    sys::sync();
    let linger = Duration::from_secs(s.map_or(30, |s| s.linger_s));
    if facts_ok && !facts.drain(linger) {
        eprintln!("swarm-init: the host did not read every fact within {} s", linger.as_secs());
    }
    if hold_for_export {
        // Docker exec requires the container to remain running while the host exports the
        // bounded root-owned logs. Both lower-UID cohorts are already killed and all facts are
        // terminal. Host teardown normally removes us; this bound also covers a vanished host.
        let until = Instant::now() + Duration::from_secs(300);
        while Instant::now() < until && !sys::docker_export_stopped() {
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    if vm_init {
        let e = sys::power_off();
        eprintln!("swarm-init: power off: {e}");
    }
    std::process::exit(0);
}

/// Seal, wait for the one `RestoreBind`, reseed and bind; returns the bound agent's settings or
/// the run's end (`no bind`, or a refusal).
fn template_phase(s: &Settings, facts: &Facts, vm_init: bool) -> Result<Settings, String> {
    use template_wait::{TemplateHost, WaitFact};
    let mut host = sys::TemplateSys;
    let entered = host.uptime_ms();
    let sealed = template_wait::seal(&host, true, true).map_err(|e| e.to_string())?;
    if !facts.push(Fact::Sealed {
        cohort_empty: sealed.cohort_empty,
        no_workload_started: sealed.no_workload_started,
        vmgenid_bound: sealed.vmgenid_bound,
        vmfork_notifications: sealed.vmfork_notifications,
        facts_reset: sealed.facts_reset,
    }) {
        return Err("facts overflow".into());
    }
    // The build's evidence ends here: once its reader has everything, the stream restarts with
    // the version declaration, so a clone's reader never sees the build's facts.
    let drained = facts.reset_after_drain(
        Duration::from_secs(s.bind_wait_s),
        Fact::Facts { v: openswarm_proto::FACTS_VERSION },
    );
    if !drained {
        return Err("seal: the build reader did not take the facts".into());
    }
    let timers =
        template_wait::Timers { bind_wait_s: s.bind_wait_s, bind_retry_ms: s.bind_retry_ms };
    let mut overflow = false;
    let mut emit = |f: WaitFact| {
        let fact = match f {
            WaitFact::Sealed(_) => return,
            WaitFact::Restored { generation } => Fact::Restored { generation },
            WaitFact::Bound { boot_id, random_sample, realtime_s } => {
                Fact::Bound { boot_id, random_sample, realtime_s }
            }
            WaitFact::Launches { digest } => Fact::Launches { digest },
        };
        overflow |= !facts.push(fact);
    };
    let reverify = || {
        let b = std::fs::read(manifest::PATH).map_err(|e| format!("{}: {e}", manifest::PATH))?;
        Manifest::parse(&b)?;
        Manifest::digest(&b)
    };
    let id = template_wait::run(&mut host, timers, entered, &sealed, reverify, &mut emit)
        .map_err(|e| e.to_string())?;
    if overflow {
        return Err("facts overflow".into());
    }
    let cmdline = std::fs::read_to_string("/proc/cmdline").unwrap_or_default();
    let bound = settings::from_cmdline(&cmdline)
        .and_then(|c| settings::from_env(std::env::vars()).map(|e| (c, e)))
        .and_then(|(c, e)| Settings::bind(c, e, &id.agent, &id.settings))
        .map_err(|e| format!("bind settings: {e}"))?;
    if vm_init && let Err(e) = sys::sethostname(bound.short_agent()) {
        let _ = facts.push(Fact::Log { line: format!("hostname: {e}") });
    }
    Ok(bound)
}

/// Everything between the facts listener and the end; returns `Fact::Done`'s `why`.
fn guest(s: &Settings, m: Arc<Manifest>, facts: &Facts, t0: Instant, vm_init: bool) -> String {
    // A template has no identity yet: its hostname is set after the bind (below).
    if !s.template &&
        vm_init &&
        let Err(e) = sys::sethostname(s.short_agent())
    {
        let _ = facts.push(Fact::Log { line: format!("hostname: {e}") });
    }
    if !vm_init || !mounted(WORK) {
        let made = std::fs::DirBuilder::new().recursive(true).mode(0o700).create(WORK);
        let owned =
            made.and_then(|_| std::os::unix::fs::chown(WORK, Some(AGENT_UID), Some(AGENT_GID)));
        if let Err(e) = owned
            .and_then(|_| std::fs::set_permissions(WORK, std::fs::Permissions::from_mode(0o700)))
        {
            return format!("{WORK}: {e}");
        }
    }
    // Unsupported kernels and runtimes fail closed, before any lower uid exists.
    match if s.docker_prototype {
        Ok(vec!["Docker prototype: container-wide limits and UID-cohort cleanup; no native cgroup proof".into()])
    } else {
        sysctls(s.dev_runtime)
    } {
        Ok(lines) => {
            for line in lines {
                let _ = facts.push(Fact::Log { line });
            }
        }
        Err(e) => return e,
    }
    let mem = match if s.docker_prototype {
        cgroup::container_limits(std::path::Path::new(cgroup::ROOT))
            .map(|limits| limits.memory_bytes >> 20)
            .map_err(|e| e.0)
    } else {
        sys::mem_total_mib().map_err(|e| e.to_string())
    } {
        Ok(m) => m,
        Err(e) => return format!("meminfo: {e}"),
    };
    if let Err(e) = s.check_budget(mem) {
        return e;
    }
    let cg_root = std::path::PathBuf::from(cgroup::ROOT);
    if !s.docker_prototype &&
        let Err(e) = cgroup::enable_root(&cg_root)
    {
        return format!("cgroup unavailable: {e}");
    }
    if let Err(e) = episode::make_dirs() {
        return format!("episode directories: {e}");
    }
    // `template-wait` (docs/RUST_SNAPSHOTS.md §1-§2.5): only with `openswarm.template=1`; a cold
    // boot never enters it. Before the hostname, the forwarder, control, the runner, the probes
    // and `ready`; the guest continues below as the bound agent.
    let bound;
    let s = if s.template {
        match template_phase(s, facts, vm_init) {
            Ok(b) => {
                bound = b;
                &bound
            }
            Err(why) => return why,
        }
    } else {
        s
    };
    if s.role.is_world() {
        return world::run(s, m, facts, &cg_root, t0);
    }
    match mount_runner_home(s.dev_runtime, s.docker_prototype) {
        Ok(Some(line)) => {
            let _ = facts.push(Fact::Log { line });
        }
        Ok(None) => {}
        Err(e) => return e,
    }
    if let Err(e) = forward::start(s.transport.clone()) {
        return format!("forwarder: {e}");
    }
    // The runner, in its own leaf within the headroom, on the control channel.
    let runner_leaf = if s.docker_prototype {
        None
    } else {
        match cgroup::Leaf::create(
            &cg_root,
            "runner",
            &cgroup::Limits::new(s.headroom_mib / 2, RUNNER_PIDS, &s.cpu_quota.as_cgroup()),
        ) {
            Ok(l) => Some(l),
            Err(e) => return format!("runner cgroup: {e}"),
        }
    };
    let expected_filters = match probes::child_filter_count(s.docker_prototype) {
        Ok(n) => n,
        Err(e) => return e,
    };
    let listener = match control::bind() {
        Ok(l) => l,
        Err(e) => return format!("control socket: {e}"),
    };
    let mut cmd = Command::new(SWARM_BIN);
    cmd.arg("run")
        .env_clear()
        .envs(s.runner_env())
        .current_dir(RUNNER_HOME)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    sys::drop_to(&mut cmd, runner_drop(s));
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return format!("runner did not start: {e}"),
    };
    let pid = child.id() as i32;
    reaper::want(pid);
    if let Some(leaf) = &runner_leaf &&
        let Err(e) = leaf.add_pid(pid)
    {
        let _ = sys::kill9(pid);
        return format!("runner cgroup: {e}");
    }
    let _ = facts.push(Fact::Timing { phase: "runner-start".into(), ms: ms(t0) });
    let said = child.stdout.take().map(|o| echo(o, "runner: "));
    if let Some(e) = child.stderr.take() {
        echo(e, "runner! ");
    }
    let svc = Arc::new(episode::Service::new(Arc::new(s.clone()), m, facts.clone(), cg_root));
    // handshake → probes → ready → episodes
    let conn = match control::accept_runner(&listener, pid, expected_filters) {
        Ok(c) => c,
        Err(end) => {
            let _ = sys::kill9(pid);
            return end.why();
        }
    };
    control::refuse_extra(listener, svc.clone());
    if let Some(f) = run_probes(s, facts, Some(pid), probes::Who::Root, probes::Who::Agent) {
        let _ = sys::kill9(pid);
        return f;
    }
    // Nothing may be left of uid agent from the probes before an episode starts.
    match cohort::kill_all(AGENT_UID) {
        Ok((_, 0)) => {}
        Ok((_, n)) => return format!("{n} processes of uid {AGENT_UID} survived the probes"),
        Err(e) => return format!("cohort scan: {e}"),
    }
    // Pin the client now, during the staggered boots, not in every agent's first start at the
    // world's open (#12). A failure here is not the run's end: the first start pins again and is
    // refused with the same reason, which `done.why` then names.
    match svc.pin(crate::launch::Launch::of_settings(s)) {
        Ok(_) => {
            let _ = facts.push(Fact::Timing { phase: "pinned".into(), ms: ms(t0) });
        }
        Err(e) => {
            let _ = facts.push(Fact::Log { line: format!("pin before ready: {}", e.why()) });
        }
    }
    svc.ready.store(true, std::sync::atomic::Ordering::SeqCst);
    let _ = facts.push(Fact::Ready);
    let _ = facts.push(Fact::Timing { phase: "ready".into(), ms: ms(t0) });
    if let Some(after) = s.test_kill_runner_s {
        let _ = facts
            .push(Fact::Log { line: format!("test: the runner will be killed after {after} s") });
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(after));
            let _ = sys::kill9(pid);
        });
    }
    let end = control::serve(conn, svc.clone());
    // the run is ending: whatever episode runs is proven gone first
    svc.end_all();
    let runner = match reaper::wait(pid, Duration::from_secs(5)) {
        Some(st) => describe_exit(ExitStatus::from_raw(st)),
        None => {
            let _ = sys::kill9(pid);
            "runner killed at the end".into()
        }
    };
    let _ = facts.push(Fact::Timing { phase: "runner-exit".into(), ms: ms(t0) });
    // The runner's own last words (its `{"done":…,"why":…}` line): a log fact, never `done.why`,
    // which stays root's observation. Without it a mass `runner exited 1` had no reason (#12).
    if let Some(line) = said.and_then(|e| e.last_line(Duration::from_secs(1))) {
        let _ = facts.push(Fact::Log { line: format!("runner said: {line}") });
    }
    if let Some(leaf) = runner_leaf {
        let _ = leaf.remove();
    }
    agent_done_why(&end, svc.client_failure(), runner)
}

/// An agent guest's `done.why`: a client that never ran first (SPEC §5.3 rule 2; root's own
/// observation, never the runner's words), then how the control channel ended unless the runner
/// closed it, then how the runner ended.
fn agent_done_why(end: &control::End, client: Option<String>, runner: String) -> String {
    let mut parts: Vec<String> = client.iter().cloned().collect();
    match end {
        control::End::Closed => {}
        control::End::Fatal(f) if client.as_ref() == Some(f) => {}
        other => parts.push(other.why()),
    }
    parts.push(runner);
    parts.join("; ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_runners_last_line_is_kept_past_the_echo_cap() {
        let mut out = vec![b'x'; RUNNER_ECHO_CAP + 10];
        out.extend_from_slice(
            b"\n{\"done\":true,\"why\":\"control read: timed out\",\"failed\":true}\n",
        );
        let e = echo(std::io::Cursor::new(out), "runner: ");
        assert_eq!(
            e.last_line(Duration::from_secs(5)).unwrap(),
            r#"{\"done\":true,\"why\":\"control read: timed out\",\"failed\":true}"#
        );
        let long = echo(std::io::Cursor::new(vec![b'y'; 4 * LAST_LINE_CAP]), "runner: ");
        assert_eq!(long.last_line(Duration::from_secs(5)).unwrap().len(), LAST_LINE_CAP);
        let quiet = echo(std::io::Cursor::new(Vec::new()), "runner: ");
        assert_eq!(quiet.last_line(Duration::from_secs(5)), None);
    }

    #[test]
    fn mountinfo_points() {
        let m = "22 1 0:21 / /proc rw,nosuid - proc proc rw\n23 1 0:22 / /work rw - tmpfs tmpfs rw,size=1024k\n";
        assert_eq!(mount_points(m), ["/proc", "/work"]);
    }

    #[test]
    fn done_names_a_client_that_never_ran() {
        use control::End;
        assert_eq!(agent_done_why(&End::Closed, None, "runner exited 0".into()), "runner exited 0");
        assert_eq!(
            agent_done_why(
                &End::Closed,
                Some("client missing: no launch-manifest row \"nanocodex\"".into()),
                "runner exited 1".into()
            ),
            "client missing: no launch-manifest row \"nanocodex\"; runner exited 1"
        );
        let none = "client made no connection in episode 1 (exit 0)".to_string();
        assert_eq!(
            agent_done_why(&End::Fatal(none.clone()), Some(none.clone()), "runner exited 1".into()),
            format!("{none}; runner exited 1"),
            "the cause is named once"
        );
        assert_eq!(
            agent_done_why(&End::Fatal("facts overflow".into()), None, "runner exited 0".into()),
            "facts overflow; runner exited 0"
        );
    }

    #[test]
    fn a_development_runtime_may_refuse_root_only_hardening() {
        let resolve = |env: &[(&str, &str)]| {
            let mut all = vec![
                ("OPENSWARM_AGENT", "a"),
                ("OPENSWARM_MEM_MIB", "512"),
                ("OPENSWARM_CPU_QUOTA", "50000 100000"),
                ("OPENSWARM_PIDS", "256"),
                ("OPENSWARM_WORK_MIB", "128"),
                ("OPENSWARM_TMP_MIB", "64"),
            ];
            all.extend_from_slice(env);
            let e = settings::from_env(all.iter().map(|(k, v)| (k.to_string(), v.to_string())))
                .unwrap();
            Settings::resolve(Default::default(), e).unwrap()
        };
        // only an explicit unix: transport is a development runtime
        assert!(
            !resolve(&[]).dev_runtime,
            "unset: the edge falls back to unix, hardening does not"
        );
        assert!(!resolve(&[("OPENSWARM_TRANSPORT", "vsock")]).dev_runtime);
        let unix = resolve(&[("OPENSWARM_TRANSPORT", "unix:/run/edge.sock")]).dev_runtime;
        assert!(unix);
        let strict = resolve(&[]).dev_runtime;
        let rofs = std::io::Error::from_raw_os_error(libc::EROFS);
        let what = "sysctl user/max_user_namespaces";
        assert_eq!(
            tolerated(unix, what, "read-only /proc/sys", &rofs),
            Ok(format!(
                "hardening: sysctl user/max_user_namespaces not applied: {rofs} (read-only \
                 /proc/sys; development runtime)"
            ))
        );
        for errno in [libc::EACCES, libc::EPERM] {
            let e = std::io::Error::from_raw_os_error(errno);
            assert!(tolerated(unix, what, "x", &e).is_ok(), "{e}");
        }
        assert_eq!(
            tolerated(false, what, "read-only /proc/sys", &rofs),
            Err(format!("sysctl user/max_user_namespaces: {rofs}")),
            "the native profile still refuses"
        );
        assert!(tolerated(strict, what, "x", &rofs).is_err(), "an unset transport refuses too");
        let other = std::io::Error::other("wrote \"0\", read back \"1\"");
        assert!(tolerated(unix, what, "x", &other).is_err(), "a wrong value is not a refusal");
        let eio = std::io::Error::from_raw_os_error(libc::EIO);
        assert!(tolerated(unix, what, "x", &eio).is_err());
    }

    #[test]
    fn exit_descriptions() {
        assert_eq!(describe_exit(ExitStatus::from_raw(0)), "runner exited 0");
        assert_eq!(describe_exit(ExitStatus::from_raw(3 << 8)), "runner exited 3");
        assert_eq!(describe_exit(ExitStatus::from_raw(9)), "runner killed by signal 9");
    }
}
