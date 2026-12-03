//! The episode service (`docs/RUST_GUEST.md` §3): one episode at a time, launched by init into its
//! own cgroup leaf through the gated fork, its output captured and capped by init, ended by exit,
//! deadline or cancel, and proven gone (`populated 0`, `cgroup.procs` empty, no process of uid
//! agent) before the next may start. Every end emits root's `Fact::Episode`. The bookkeeping is
//! portable and unit-tested; the launch and the proof need Linux.
//! The explicit Docker prototype instead cleans the immutable agent UID cohort within its
//! private container PID namespace. It emits `PrototypeEpisode`, with no cgroup or resource
//! counter claims; the provider independently removes the whole container at the end.

#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

use crate::{
    cgroup::{Evidence, Fds, Leaf, Limits, Observed},
    facts::Facts,
    frame,
    launch::Launch,
    manifest::Manifest,
    settings::{Settings, EPISODES_DIR, PROMPT_DIR},
};
use openswarm_proto::{EpisodeState, Fact};
use std::{
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

/// How long the proof may take after the kill (`confinement_probe_init.c:296-307`).
pub const PROOF_LIMIT: Duration = Duration::from_secs(3);
/// What `cohort::kill_all`'s 200 passes and the observation reads may add to a supervisor's end,
/// with slack: `cancel`/`end_all` wait this long past the grace and the two proof limits, so an
/// episode's fact is in before the run's terminal facts (`main.rs`) and `survivors` stays last.
pub const KILL_ALL_LIMIT: Duration = Duration::from_secs(5);
/// How long a native episode's output readers get to finish after its processes are gone.
const OUTPUT_SETTLE: Duration = Duration::from_millis(250);
/// How long a child may take to reach its ready gate.
const READY_LIMIT_MS: i32 = 5_000;
/// The output marker appended once a stream passes its cap.
pub fn truncation_marker(n: u64) -> String {
    format!("\n[openswarm: truncated after {n} bytes]\n")
}

/// What init keeps of a client's output while it runs: byte counts, whether a cap was hit, the last
/// bytes, and the last bytes of stderr alone (for [`agent_failed`]).
#[derive(Debug, Default)]
pub struct Captured {
    pub stdout_bytes: u64,
    pub stderr_bytes: u64,
    pub truncated: bool,
    pub tail: Vec<u8>,
    pub stderr_tail: Vec<u8>,
}

const KEY_PREFIX: &str = "sk-";
/// How many of stderr's last bytes [`Captured`] keeps to find its last line.
pub const STDERR_TAIL: usize = 4096;
/// The bound on the stderr line an agent failure carries, in escaped bytes.
pub const FAILURE_STDERR_MAX: usize = 512;

impl Captured {
    /// Account `chunk` of `stream` (0 stdout, 1 stderr) against `cap`; returns how many bytes to
    /// keep in the file.
    pub fn take(&mut self, stream: u8, chunk: &[u8], cap: u64) -> usize {
        let count = if stream == 0 { &mut self.stdout_bytes } else { &mut self.stderr_bytes };
        let room = cap.saturating_sub(*count);
        let keep = (chunk.len() as u64).min(room) as usize;
        *count += chunk.len() as u64;
        if keep < chunk.len() {
            self.truncated = true;
        }
        self.tail.extend_from_slice(&chunk[chunk.len().saturating_sub(frame::TAIL)..]);
        let over = self.tail.len().saturating_sub(frame::TAIL);
        self.tail.drain(..over);
        if stream == 1 {
            self.stderr_tail.extend_from_slice(&chunk[chunk.len().saturating_sub(STDERR_TAIL)..]);
            let over = self.stderr_tail.len().saturating_sub(STDERR_TAIL);
            self.stderr_tail.drain(..over);
        }
        keep
    }
}

/// An agent that failed on its own: it exited non-zero or was killed by a signal it did not get
/// from init (a deadline, a cancel and an OOM kill are their own states). The line init logs as a
/// fact, so the run's record and the collector's `agent.log` say why an episode made no moves:
/// root's measures (exit or signal, elapsed) and the client's own last stderr line, escaped to
/// printable ASCII, bounded to [`FAILURE_STDERR_MAX`] bytes and with key-like words redacted.
/// The client wrote that line: it explains, it proves nothing.
pub fn agent_failed(
    n: u32,
    state: EpisodeState,
    exit_code: Option<i32>,
    signal: Option<i32>,
    ms: u64,
    stderr_tail: &[u8],
) -> Option<String> {
    let how = match (state, exit_code, signal) {
        (EpisodeState::Exited, Some(c), _) if c != 0 => format!("exit {c}"),
        (EpisodeState::Signaled, _, Some(s)) => format!("signal {s}"),
        _ => return None,
    };
    let line = last_line(stderr_tail);
    let said = if line.is_empty() { "no stderr".into() } else { format!("last stderr: {line}") };
    Some(format!("episode {n}: agent failed: {how} after {ms} ms; {said}"))
}

/// The last non-empty line of `raw`: key-like words redacted ([`redact_keys`]), escaped
/// ([`frame::escape_tail`]), then cut to its first [`FAILURE_STDERR_MAX`] bytes. The cut comes
/// last, so neither redaction nor escaping can grow the line past the bound, and a key is redacted
/// whole before any cut could leave a fragment too short to recognize.
fn last_line(raw: &[u8]) -> String {
    let end = raw.iter().rposition(|b| !b.is_ascii_whitespace()).map_or(0, |i| i + 1);
    let raw = &raw[..end];
    let start = raw.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
    let mut line = frame::escape_tail(&redact_keys(&raw[start..]), usize::MAX);
    // escaped, the line is ASCII: any byte index is a character boundary
    line.truncate(FAILURE_STDERR_MAX);
    line
}

/// A guest holds only a dummy key, but its client's words still never carry anything key-like.
/// Words are runs of token bytes (`[A-Za-z0-9._~+/=-]`); every other byte (space, tab, `:`, `"`,
/// non-ASCII) separates them. Redacted: a word with [`KEY_PREFIX`] and eight more token bytes, a
/// word that starts with `bearer` (any case) and has more after it, and the word after one that
/// starts with `bearer`. Runs on the raw bytes, before escaping turns a tab into `\x09` text.
fn redact_keys(raw: &[u8]) -> Vec<u8> {
    let token = |b: u8| b.is_ascii_alphanumeric() || b"._~+/=-".contains(&b);
    let keyish = |w: &[u8]| {
        w.windows(KEY_PREFIX.len())
            .enumerate()
            .any(|(i, p)| p == KEY_PREFIX.as_bytes() && w.len() - i - KEY_PREFIX.len() >= 8)
    };
    let bearer = |w: &[u8]| w.len() >= 6 && w[..6].eq_ignore_ascii_case(b"bearer");
    let mut out = Vec::with_capacity(raw.len());
    let mut after_bearer = false;
    let mut i = 0;
    while i < raw.len() {
        if !token(raw[i]) {
            out.push(raw[i]);
            i += 1;
            continue;
        }
        let end = raw[i..].iter().position(|&b| !token(b)).map_or(raw.len(), |n| i + n);
        let w = &raw[i..end];
        if after_bearer || keyish(w) || (bearer(w) && w.len() > 6) {
            out.extend_from_slice(b"[redacted]");
        } else {
            out.extend_from_slice(w);
        }
        after_bearer = bearer(w);
        i = end;
    }
    out
}

/// An episode that has ended, as `status` reports it until the next starts.
#[derive(Debug, Clone, PartialEq)]
pub struct Finished {
    pub n: u32,
    pub state: EpisodeState,
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
    pub tail: String,
    pub truncated: bool,
    pub result_recorded: bool,
}

struct Running {
    n: u32,
    cancel: Arc<AtomicBool>,
    out: Arc<Mutex<Captured>>,
    /// Set by the supervisor thread when the episode has ended and been proven gone.
    ended: Arc<(Mutex<Option<Finished>>, std::sync::Condvar)>,
}

#[derive(Default)]
struct Inner {
    next: u32,
    running: Option<Running>,
    last: Option<Finished>,
}

/// Why a `start-episode` was refused (its text goes back to the runner; the same text is a `log`
/// fact).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refused(pub String);

/// Why a launch started no client (SPEC §5.3 rule 2: a client that never ran fails the run). Its
/// [`NotStarted::why`] is what the runner is refused with and what `done.why` names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotStarted {
    /// The executable is not in the image: no manifest row for it, or nothing at the row's path.
    Missing(String),
    /// Everything else between the admission and the exec: the pin, the argv, the leaf, the gates.
    Failed(String),
}

impl NotStarted {
    pub fn why(&self) -> String {
        match self {
            NotStarted::Missing(w) => format!("client missing: {w}"),
            NotStarted::Failed(w) => format!("client failed to start: {w}"),
        }
    }
}

impl From<String> for NotStarted {
    fn from(w: String) -> NotStarted {
        NotStarted::Failed(w)
    }
}

impl From<&str> for NotStarted {
    fn from(w: &str) -> NotStarted {
        NotStarted::Failed(w.into())
    }
}

/// How long the exec may take after the `E` gate before the start is refused.
const EXEC_LIMIT_MS: i32 = 5_000;

/// Whether the first episode's end shows a client that never played: it ended by itself while the
/// forwarder accepted no connection (`calls`; model and world calls alike). Root's own measures
/// only: nothing here is read from the client's output, which the client writes. A deadline, a
/// cancel or an OOM kill are not judged: the client was running. (A failed exec is caught at the
/// start, from the ready pipe: `sys::await_exec`.)
pub fn never_ran(
    n: u32,
    state: EpisodeState,
    exit_code: Option<i32>,
    signal: Option<i32>,
    calls: u64,
) -> Option<String> {
    if n == 1 && calls == 0 && matches!(state, EpisodeState::Exited | EpisodeState::Signaled) {
        let how = match (exit_code, signal) {
            (_, Some(s)) => format!("signal {s}"),
            (Some(c), None) => format!("exit {c}"),
            (None, None) => "no status".into(),
        };
        return Some(format!("client made no connection in episode 1 ({how})"));
    }
    None
}

pub struct Service {
    pub settings: Arc<Settings>,
    pub manifest: Arc<Manifest>,
    pub facts: Facts,
    pub cgroup_root: PathBuf,
    pub ready: AtomicBool,
    /// Set when something made the run unsafe to continue (an unprovable proof, a facts overflow).
    pub fatal: Mutex<Option<String>>,
    /// Set when a client never ran ([`NotStarted`], [`never_ran`]): the first such cause, which
    /// `done.why` names.
    client: Mutex<Option<String>>,
    inner: Mutex<Inner>,
    /// The recipe's executable, pinned once ([`Service::pin`]) and reused while its inode is
    /// unchanged: (row id, pin).
    #[cfg(target_os = "linux")]
    pinned: Mutex<Option<(String, Arc<crate::manifest::pinned::Pinned>)>>,
}

/// Native episodes own a delegated cgroup. The Docker prototype instead owns every process of
/// the agent UID in its private PID namespace. Its outer limits include init and runner, and its
/// cleanup evidence deliberately carries no native cgroup accounting or emptiness claim.
enum Confinement {
    Cgroup { leaf: Leaf, fds: Fds },
    DockerUidCohort,
}

impl Confinement {
    fn create(settings: &Settings, root: &Path, n: u32) -> Result<Self, Evidence> {
        if settings.docker_prototype {
            return Ok(Self::DockerUidCohort);
        }
        let limits = Limits::new(settings.mem_mib, settings.pids, &settings.cpu_quota.as_cgroup());
        let leaf = Leaf::create(root, &format!("episode-{n}"), &limits)?;
        match leaf.open_fds() {
            Ok(fds) => Ok(Self::Cgroup { leaf, fds }),
            Err(e) => {
                let _ = leaf.remove();
                Err(e)
            }
        }
    }

    fn place(&self, pid: i32, root: &Path) -> Result<(), String> {
        if let Self::Cgroup { leaf, .. } = self {
            leaf.add_pid(pid).map_err(|e| e.0)?;
            let cg =
                crate::sys::proc_cgroup(pid).map_err(|e| format!("/proc/{pid}/cgroup: {e}"))?;
            if cg.trim() != leaf.proc_name(root) {
                return Err(format!(
                    "pid {pid} is in cgroup {:?}, not {:?}",
                    cg.trim(),
                    leaf.proc_name(root)
                ));
            }
        }
        Ok(())
    }

    fn pids(&mut self) -> Result<Vec<i32>, Evidence> {
        match self {
            Self::Cgroup { fds, .. } => Leaf::pids(fds),
            Self::DockerUidCohort => {
                crate::cohort::pids_of(crate::settings::AGENT_UID).map_err(Evidence)
            }
        }
    }

    fn kill(&mut self) -> Result<(), Evidence> {
        match self {
            Self::Cgroup { fds, .. } => Leaf::kill(fds),
            Self::DockerUidCohort => {
                let (_, left) =
                    crate::cohort::kill_all(crate::settings::AGENT_UID).map_err(Evidence)?;
                if left == 0 {
                    Ok(())
                } else {
                    Err(Evidence(format!("Docker UID cohort has {left} live processes after kill")))
                }
            }
        }
    }

    fn wait_empty(&mut self, limit: Duration) -> Result<bool, Evidence> {
        match self {
            Self::Cgroup { fds, .. } => wait_empty(fds, limit),
            Self::DockerUidCohort => self.pids().map(|pids| pids.is_empty()),
        }
    }

    fn observe(&self) -> Option<Observed> {
        match self {
            Self::Cgroup { leaf, .. } => Some(leaf.observe().unwrap_or_default()),
            Self::DockerUidCohort => None,
        }
    }

    fn remove(&self) -> Result<(), Evidence> {
        match self {
            Self::Cgroup { leaf, .. } => leaf.remove(),
            Self::DockerUidCohort => Ok(()),
        }
    }
}

impl Service {
    pub fn new(
        settings: Arc<Settings>,
        manifest: Arc<Manifest>,
        facts: Facts,
        cgroup_root: PathBuf,
    ) -> Service {
        Service {
            settings,
            manifest,
            facts,
            cgroup_root,
            ready: AtomicBool::new(false),
            fatal: Mutex::new(None),
            client: Mutex::new(None),
            inner: Mutex::new(Inner { next: 1, ..Inner::default() }),
            #[cfg(target_os = "linux")]
            pinned: Mutex::new(None),
        }
    }

    fn fail(&self, why: String) {
        let mut f = self.fatal.lock().unwrap_or_else(|e| e.into_inner());
        if f.is_none() {
            *f = Some(why);
        }
    }

    pub fn fatal(&self) -> Option<String> {
        self.fatal.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// The first client that never ran, if any: `done.why` names it.
    pub fn client_failure(&self) -> Option<String> {
        self.client.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn client_failed(&self, why: &str) {
        let mut c = self.client.lock().unwrap_or_else(|e| e.into_inner());
        if c.is_none() {
            *c = Some(why.into());
        }
    }

    /// Judge an episode's end ([`never_ran`]). A client that never ran ends the run: the cause is
    /// recorded and made fatal, so the control channel closes and the runner stops. Called by the
    /// supervisor before the end is visible to `status`, so the runner cannot start another first.
    fn judge(
        &self,
        n: u32,
        state: EpisodeState,
        exit_code: Option<i32>,
        signal: Option<i32>,
        calls: u64,
    ) {
        if let Some(why) = never_ran(n, state, exit_code, signal, calls) {
            self.log(format!("episode {n}: {why}"));
            self.client_failed(&why);
            self.fail(why);
        }
    }

    /// Log an episode's [`agent_failed`] line as a fact, if its agent failed on its own.
    fn report_agent_failure(
        &self,
        n: u32,
        state: EpisodeState,
        exit_code: Option<i32>,
        signal: Option<i32>,
        ms: u64,
        stderr_tail: &[u8],
    ) {
        if let Some(line) = agent_failed(n, state, exit_code, signal, ms, stderr_tail) {
            self.log(line);
        }
    }

    fn log(&self, line: String) {
        if !self.facts.push(Fact::Log { line }) {
            self.fail("facts overflow".into());
        }
    }

    /// The checks every `start-episode` passes before anything is created (portable, tested).
    pub fn admit(&self, launch_id: &str, n: u32) -> Result<Launch, Refused> {
        if !self.ready.load(Ordering::SeqCst) {
            return Err(Refused("not ready: the probes have not passed".into()));
        }
        if let Some(f) = self.fatal() {
            return Err(Refused(format!("the run is ending: {f}")));
        }
        let launch = Launch::from_id(launch_id)
            .ok_or_else(|| Refused(format!("unknown launch {launch_id:?}")))?;
        let want = Launch::of_settings(&self.settings);
        if launch != want {
            return Err(Refused(format!(
                "launch {launch_id:?} is not the recipe's ({})",
                want.id()
            )));
        }
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.running.is_some() {
            return Err(Refused("an episode is running".into()));
        }
        if n != inner.next {
            return Err(Refused(format!("episode {n}: expected {}", inner.next)));
        }
        if n > self.settings.episodes {
            return Err(Refused(format!(
                "episode {n} is past the recipe's {}",
                self.settings.episodes
            )));
        }
        Ok(launch)
    }

    /// `status` for episode `n`: the running one or the last finished one; anything else is
    /// refused.
    pub fn status(&self, n: u32) -> Result<frame::Reply, Refused> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(r) = &inner.running &&
            r.n == n
        {
            let out = r.out.lock().unwrap_or_else(|e| e.into_inner());
            return Ok(frame::Reply::State {
                episode: n,
                state: EpisodeState::Running,
                exit_code: None,
                signal: None,
                output_tail: frame::escape_tail(&out.tail, frame::TAIL),
                truncated: out.truncated,
            });
        }
        match &inner.last {
            Some(f) if f.n == n => Ok(frame::Reply::State {
                episode: n,
                state: f.state,
                exit_code: f.exit_code,
                signal: f.signal,
                output_tail: f.tail.clone(),
                truncated: f.truncated,
            }),
            _ => Err(Refused(format!("episode {n} is not the current one"))),
        }
    }

    /// The runner's own result for a finished episode: relayed once as `Fact::Runner`.
    pub fn result(&self, n: u32, why: &str, moves: u64) -> Result<(), Refused> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        match &mut inner.last {
            Some(f) if f.n == n && !f.result_recorded => {
                f.result_recorded = true;
                if !self.facts.push(Fact::Runner { n, why: why.into(), moves }) {
                    self.fail("facts overflow".into());
                }
                Ok(())
            }
            Some(f) if f.n == n => Err(Refused(format!("episode {n} already has a result"))),
            _ => Err(Refused(format!("episode {n} has not finished"))),
        }
    }

    /// For tests of the bookkeeping: record a finished episode as the supervisor would.
    #[cfg(test)]
    fn finish_for_test(&self, f: Finished) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.running = None;
        inner.next = f.n + 1;
        inner.last = Some(f);
    }

    /// Start episode `n` with `launch`. Linux: fork into a fresh leaf, prove the child before exec,
    /// supervise it.
    #[cfg(target_os = "linux")]
    pub fn start(self: &Arc<Self>, launch_id: &str, n: u32, prompt: &str) -> Result<(), Refused> {
        let launch = self.admit(launch_id, n)?;
        let t = Instant::now();
        match self.launch(launch, n, prompt) {
            Ok(()) => {
                // how long this start took init: the runner's `start-episode` budget is the same
                // wall clock (`swarm` control.rs START_TIMEOUT)
                let _ = self.facts.push(Fact::Timing {
                    phase: format!("start-{n}"),
                    ms: t.elapsed().as_millis() as u64,
                });
                Ok(())
            }
            Err(not) => {
                let why = not.why();
                self.log(format!("episode {n} refused: {why}"));
                self.client_failed(&why);
                Err(Refused(why))
            }
        }
    }

    #[cfg(not(target_os = "linux"))]
    pub fn start(self: &Arc<Self>, launch_id: &str, n: u32, _prompt: &str) -> Result<(), Refused> {
        self.admit(launch_id, n)?;
        Err(Refused("episodes run on Linux only".into()))
    }

    /// The recipe's executable, pinned (`manifest::pinned::open`: opened, checked and hashed on its
    /// descriptor) on first use and then reused while [`Pinned::unchanged`] holds. Init calls it
    /// once before `ready`, so the hash runs during the staggered boots and never in the burst of
    /// first episodes at the world's open (#12); a launch only `fstat`s the kept descriptor.
    ///
    /// [`Pinned::unchanged`]: crate::manifest::pinned::Pinned::unchanged
    #[cfg(target_os = "linux")]
    pub fn pin(&self, launch: Launch) -> Result<Arc<crate::manifest::pinned::Pinned>, NotStarted> {
        let id = launch.row_id(&self.settings)?;
        let mut kept = self.pinned.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((row, p)) = kept.as_ref() &&
            row == id &&
            p.unchanged()
        {
            return Ok(p.clone());
        }
        *kept = None;
        // Absent (no row, or nothing at its path) is named as such; the lstat only classifies, the
        // pin decides.
        let row = self.manifest.row(id).map_err(NotStarted::Missing)?;
        if std::fs::symlink_metadata(&row.path)
            .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
        {
            return Err(NotStarted::Missing(row.path.clone()));
        }
        let p = Arc::new(crate::manifest::pinned::open(row)?);
        *kept = Some((id.to_string(), p.clone()));
        Ok(p)
    }

    #[cfg(not(target_os = "linux"))]
    pub fn pin(&self, _: Launch) -> Result<(), NotStarted> {
        Err("episodes run on Linux only".into())
    }

    /// `cancel`: ask the supervisor to end episode `n` now and wait for its proof.
    pub fn cancel(&self, n: u32) -> Result<(), Refused> {
        let (cancel, ended) = {
            let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            match &inner.running {
                Some(r) if r.n == n => (r.cancel.clone(), r.ended.clone()),
                _ => return Err(Refused(format!("episode {n} is not running"))),
            }
        };
        cancel.store(true, Ordering::SeqCst);
        // The supervisor's own worst path: SIGTERM and the grace, the wait after cgroup.kill, the
        // emptiness poll, the /proc kill passes (about 2 s) and the observation reads.
        let limit = Duration::from_secs(self.settings.grace_s) + 2 * PROOF_LIMIT + KILL_ALL_LIMIT;
        let (m, cv) = &*ended;
        let mut g = m.lock().unwrap_or_else(|e| e.into_inner());
        let end = Instant::now() + limit;
        while g.is_none() {
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(Refused(format!("episode {n}: no proof within {limit:?}")));
            }
            g = cv.wait_timeout(g, left).unwrap_or_else(|e| e.into_inner()).0;
        }
        Ok(())
    }

    /// Whether an episode is running (the run's end waits for its proof).
    pub fn running(&self) -> Option<u32> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).running.as_ref().map(|r| r.n)
    }

    /// End whatever runs (the run is ending): cancel and wait for the proof, bounded.
    pub fn end_all(&self) {
        if let Some(n) = self.running() {
            let _ = self.cancel(n);
        }
    }

    #[cfg(target_os = "linux")]
    fn launch(self: &Arc<Self>, launch: Launch, n: u32, prompt: &str) -> Result<(), NotStarted> {
        use crate::{
            cohort, launch, reaper, seccomp,
            settings::{AGENT_GID, AGENT_UID, WORK},
            sys,
        };
        use std::{
            ffi::CString,
            io::Write,
            os::{
                fd::AsRawFd,
                unix::fs::{OpenOptionsExt, PermissionsExt},
            },
        };

        let s = &self.settings;
        let t0 = Instant::now();
        // what the forwarder had accepted before this client existed (the runner is parked on
        // control for the whole episode, so anything after is the client's)
        let calls0 = crate::forward::accepted();
        // the executable: opened, checked and hashed on its descriptor, once (`pin`)
        let pinned = self.pin(launch)?;
        // the prompt file for a command launch (root 0644 in root's 0755 directory; the agent reads
        // it)
        if launch == Launch::Command &&
            s.command.as_ref().is_some_and(|t| t.iter().any(|a| a == "{prompt_file}"))
        {
            let p = Launch::prompt_file(n);
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o644)
                .custom_flags(libc::O_NOFOLLOW)
                .open(&p)
                .map_err(|e| format!("{p}: {e}"))?;
            f.write_all(prompt.as_bytes()).map_err(|e| format!("{p}: {e}"))?;
        }
        let argv = launch::argv(launch, s, &self.manifest, prompt, n)?;
        let argv_c: Vec<CString> = argv
            .iter()
            .map(|a| CString::new(a.as_bytes()))
            .collect::<Result<_, _>>()
            .map_err(|_| "argv has a NUL")?;
        let env_c: Vec<CString> = s
            .client_env()
            .iter()
            .map(|(k, v)| CString::new(format!("{k}={v}")))
            .collect::<Result<_, _>>()
            .map_err(|_| "env has a NUL")?;
        let cwd = CString::new(WORK).expect("constant");
        let mut confinement = Confinement::create(s, &self.cgroup_root, n).map_err(|e| e.0)?;
        let expected_filters = crate::probes::child_filter_count(s.docker_prototype)?;
        // output: files root 0600 in a per-episode directory, pipes to the child
        let dir = format!("{EPISODES_DIR}/{n}");
        std::fs::create_dir_all(&dir).map_err(|e| format!("{dir}: {e}"))?;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))
            .map_err(|e| format!("{dir}: {e}"))?;
        let open_out = |name: &str| {
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW)
                .open(format!("{dir}/{name}"))
                .map_err(|e| format!("{dir}/{name}: {e}"))
        };
        let (out_file, err_file) = (open_out("stdout")?, open_out("stderr")?);
        let (out_r, out_w) = std::io::pipe().map_err(|e| format!("pipe: {e}"))?;
        let (err_r, err_w) = std::io::pipe().map_err(|e| format!("pipe: {e}"))?;
        let null = std::fs::File::open("/dev/null").map_err(|e| format!("/dev/null: {e}"))?;
        let filter = seccomp::build(
            seccomp::Arch::native().ok_or("unsupported arch")?,
            seccomp::Role::Agent,
        );
        let spawn = sys::Spawn {
            exe: pinned.fd.as_raw_fd(),
            argv: &argv_c,
            env: &env_c,
            cwd: &cwd,
            stdin: null.as_raw_fd(),
            stdout: out_w.as_raw_fd(),
            stderr: err_w.as_raw_fd(),
            drop: sys::Drop {
                uid: AGENT_UID,
                gid: AGENT_GID,
                nproc: s.pids,
                nofile: s.nofile,
                fsize: s.fsize_mib << 20,
                mem: None,
                cpu_s: None,
            },
            filter: &filter,
            pre_drop_fd_check: s.docker_prototype,
        };
        let gated = sys::spawn_pinned(&spawn).map_err(|e| format!("fork: {e}"))?;
        reaper::want(gated.pid);
        drop((out_w, err_w, null));
        let pid = gated.pid;
        // the gates: cgroup membership, then confinement, then the readback, then exec
        let placed = (|| -> Result<(), String> {
            confinement.place(pid, &self.cgroup_root)?;
            let check_fds = || {
                let fd_list = sys::fd_list(pid).map_err(|e| format!("/proc/{pid}/fd: {e}"))?;
                if fd_list != sys::CHILD_FDS {
                    return Err(format!(
                        "pid {pid} holds descriptors {fd_list:?}, expected {:?}",
                        sys::CHILD_FDS
                    ));
                }
                Ok(())
            };
            if s.docker_prototype {
                sys::await_pre_drop(&gated.ready, READY_LIMIT_MS)
                    .map_err(|e| format!("pre-drop gate: {e}"))?;
                check_fds()?;
            }
            sys::release(&gated.gate, b'C').map_err(|e| format!("gate C: {e}"))?;
            sys::await_ready(&gated.ready, READY_LIMIT_MS).map_err(|e| format!("ready: {e}"))?;
            let status = sys::proc_status(pid).map_err(|e| format!("/proc/{pid}/status: {e}"))?;
            check_status_with_filters(&status, AGENT_UID, expected_filters)?;
            if !s.docker_prototype {
                check_fds()?;
            }
            sys::release(&gated.gate, b'E').map_err(|e| format!("gate E: {e}"))?;
            // the exec, from the ready pipe only (never from the client's output)
            match sys::await_exec(&gated.ready, EXEC_LIMIT_MS) {
                Ok(None) => Ok(()),
                Ok(Some(errno)) => {
                    Err(format!("exec: {}", std::io::Error::from_raw_os_error(errno)))
                }
                Err(e) => Err(format!("exec: {e}")),
            }
        })();
        drop(pinned);
        if let Err(why) = placed {
            // never leave a half-made child: kill the leaf and prove it, then report the refusal
            // A child can still be root before gate C; kill its exact pid as well as the
            // confinement scope. UID cleanup alone cannot own that not-yet-dropped child.
            if s.docker_prototype {
                let _ = sys::kill9(pid);
            }
            let _ = confinement.kill();
            let _ = reaper::wait(pid, PROOF_LIMIT);
            let _ = confinement.wait_empty(PROOF_LIMIT);
            let _ = confinement.remove();
            return Err(why.into());
        }
        // supervise: output threads, the deadline, the proof
        let out = Arc::new(Mutex::new(Captured::default()));
        let cap = s.output_cap_kib * 1024;
        let prototype = s.docker_prototype;
        let mut output_threads = Vec::new();
        for (stream, r, mut file) in [(0u8, out_r, out_file), (1u8, err_r, err_file)] {
            let out = out.clone();
            let reader =
                std::thread::Builder::new().name(format!("out{stream}")).spawn(move || {
                    let mut r = r;
                    let mut buf = [0u8; 8192];
                    let mut marked = false;
                    loop {
                        let n = match std::io::Read::read(&mut r, &mut buf) {
                            Ok(0) => break,
                            Err(e) if prototype && e.kind() == std::io::ErrorKind::Interrupted => {
                                continue
                            }
                            Err(e) if prototype => return Err(format!("output read: {e}")),
                            Err(_) => break,
                            Ok(n) => n,
                        };
                        let keep = out.lock().unwrap_or_else(|e| e.into_inner()).take(
                            stream,
                            &buf[..n],
                            cap,
                        );
                        if keep > 0 &&
                            let Err(e) = file.write_all(&buf[..keep]) &&
                            prototype
                        {
                            return Err(format!("output write: {e}"));
                        }
                        if keep < n && !marked {
                            marked = true;
                            if let Err(e) = file.write_all(truncation_marker(cap).as_bytes()) &&
                                prototype
                            {
                                return Err(format!("output truncation marker: {e}"));
                            }
                        }
                    }
                    Ok(())
                });
            output_threads.push(reader);
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let ended = Arc::new((Mutex::new(None), std::sync::Condvar::new()));
        {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.running =
                Some(Running { n, cancel: cancel.clone(), out: out.clone(), ended: ended.clone() });
        }
        let me = self.clone();
        let deadline = t0 + Duration::from_secs(s.episode_timeout_s);
        let grace = Duration::from_secs(s.grace_s);
        let launch_id = launch.id().to_string();
        let _ = std::thread::Builder::new().name(format!("episode-{n}")).spawn(move || {
            // the leaf's own descriptors live on this thread; nothing below resolves a cgroup path
            // again
            let mut status = None;
            let mut state = EpisodeState::Exited;
            loop {
                if let Some(x) = reaper::take(pid) {
                    status = Some(x);
                    break;
                }
                if cancel.load(Ordering::SeqCst) {
                    state = EpisodeState::Cancelled;
                    break;
                }
                if Instant::now() >= deadline {
                    state = EpisodeState::Deadline;
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            if status.is_none() {
                // SIGTERM to everything in the leaf, the grace, then the whole leaf
                if let Ok(pids) = confinement.pids() {
                    for p in pids {
                        let _ = sys::kill_term(p);
                    }
                }
                status = reaper::wait(pid, grace);
            }
            let kill = confinement.kill();
            if status.is_none() {
                status = reaper::wait(pid, PROOF_LIMIT);
            }
            let (exit_code, signal) = status.map(reaper::decode).unwrap_or((None, None));
            let empty = kill.and_then(|_| confinement.wait_empty(PROOF_LIMIT)).map_err(|e| e.0);
            let (boundary_empty, mut proof_err) = match empty {
                Ok(true) => (true, None),
                Ok(false) => (
                    false,
                    Some(format!("episode {n}: the confinement scope is still populated after {PROOF_LIMIT:?}")),
                ),
                Err(e) => (false, Some(format!("episode {n}: {e}"))),
            };
            // nothing of uid agent may remain anywhere; one outside the leaf is an escape and a
            // failed proof
            let (escaped, agent_procs) = match cohort::kill_all(AGENT_UID) {
                Ok((killed, left)) => (killed, left),
                Err(e) => {
                    proof_err.get_or_insert(format!("episode {n}: {e}"));
                    (0, u64::MAX)
                }
            };
            let observed = confinement.observe();
            // Every agent process is gone, so the readers are at their pipes' ends. The prototype
            // proves its output complete; a native episode only lets them finish (bounded) so the
            // stderr tail an agent failure names is whole.
            let drained =
                finish_output(output_threads, if prototype { PROOF_LIMIT } else { OUTPUT_SETTLE });
            if prototype && let Err(e) = drained {
                proof_err.get_or_insert(format!("episode {n}: {e}"));
            }
            if observed.is_some_and(|obs| obs.oom_kills > 0) &&
                matches!(state, EpisodeState::Exited) && signal == Some(9) {
                state = EpisodeState::Oom;
            }
            if let Some(e) = &proof_err {
                me.log(e.clone());
            }
            if proof_err.is_some() || escaped > 0 || agent_procs > 0 {
                state = EpisodeState::ProofFailed;
            } else if signal.is_some() && state == EpisodeState::Exited {
                state = EpisodeState::Signaled;
            }
            let _ = confinement.remove();
            let _ = std::fs::remove_file(Launch::prompt_file(n));
            let (tail, truncated, stdout_bytes, stderr_bytes, stderr_tail) = {
                let o = out.lock().unwrap_or_else(|e| e.into_inner());
                (
                    frame::escape_tail(&o.tail, frame::TAIL),
                    o.truncated,
                    o.stdout_bytes,
                    o.stderr_bytes,
                    o.stderr_tail.clone(),
                )
            };
            let ms = t0.elapsed().as_millis() as u64;
            let fact = if let Some(obs) = observed { Fact::Episode {
                n,
                launch: launch_id,
                state,
                exit_code,
                signal,
                ms,
                stdout_bytes,
                stderr_bytes,
                truncated,
                peak_mem_bytes: obs.peak_mem_bytes,
                oom_kills: obs.oom_kills,
                pids_max_events: obs.pids_max_events,
                cpu_usec: obs.cpu_usec,
                escaped,
                cgroup_empty: boundary_empty,
                agent_procs,
            }} else { Fact::PrototypeEpisode {
                n,
                launch: launch_id,
                state,
                exit_code,
                signal,
                ms,
                stdout_bytes,
                stderr_bytes,
                truncated,
                agent_procs,
            }};
            if !me.facts.push(fact) {
                me.fail("facts overflow".into());
            }
            if state == EpisodeState::ProofFailed {
                me.fail(format!("episode {n}: proof failed"));
            }
            me.report_agent_failure(n, state, exit_code, signal, ms, &stderr_tail);
            let calls = crate::forward::accepted().saturating_sub(calls0);
            me.judge(n, state, exit_code, signal, calls);
            let fin =
                Finished { n, state, exit_code, signal, tail, truncated, result_recorded: false };
            {
                let mut inner = me.inner.lock().unwrap_or_else(|e| e.into_inner());
                inner.running = None;
                inner.next = n + 1;
                inner.last = Some(fin.clone());
            }
            let (m, cv) = &*ended;
            *m.lock().unwrap_or_else(|e| e.into_inner()) = Some(fin);
            cv.notify_all();
        });
        Ok(())
    }
}

/// The prototype exports byte-exact files before removing its container. After every writer UID
/// is gone, wait for both pipe readers and surface I/O failures before recording episode counts.
fn finish_output(
    threads: Vec<std::io::Result<std::thread::JoinHandle<Result<(), String>>>>,
    limit: Duration,
) -> Result<(), String> {
    let until = Instant::now() + limit;
    for thread in threads {
        let thread = thread.map_err(|e| format!("output thread: {e}"))?;
        while !thread.is_finished() {
            if Instant::now() >= until {
                return Err("output did not drain within the deadline".into());
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        thread.join().map_err(|_| "output thread panicked")??;
    }
    Ok(())
}

/// Poll the leaf until `populated 0` and no pid, or `limit` passes. `Ok(false)`: still populated.
/// An unreadable file is an error (never "empty").
pub fn wait_empty(fds: &mut Fds, limit: Duration) -> Result<bool, Evidence> {
    let end = Instant::now() + limit;
    loop {
        let populated = Leaf::populated(fds)?;
        let pids = Leaf::pids(fds)?;
        if !populated && pids.is_empty() {
            return Ok(true);
        }
        if Instant::now() >= end {
            return Ok(false);
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The readback at the ready gate: the uids, empty capability sets, `NoNewPrivs`, a seccomp filter
/// installed (`confinement_probe_init.c:274-292`). `Seccomp: 2` proves a filter is installed, not
/// which one: the binary pin is what makes it meaningful; `Seccomp_filters: 1` says exactly one.
pub fn check_status(status: &str, uid: u32) -> Result<(), String> {
    check_status_with_filters(status, uid, 1)
}

/// The same UID, capability and no-new-privileges gate with an exact trusted filter count.
/// Only the explicit Docker prototype supplies a count above one.
pub fn check_status_with_filters(status: &str, uid: u32, filters: u32) -> Result<(), String> {
    let field =
        |k: &str| status.lines().find_map(|l| l.strip_prefix(k).map(|v| v.trim().to_string()));
    let want_ids = format!("{uid}\t{uid}\t{uid}\t{uid}");
    let filters = filters.to_string();
    for (k, want) in [
        ("Uid:", want_ids.as_str()),
        ("Gid:", want_ids.as_str()),
        ("NoNewPrivs:", "1"),
        ("Seccomp:", "2"),
        ("Seccomp_filters:", filters.as_str()),
    ] {
        match field(k) {
            Some(v) if v == want => {}
            got => return Err(format!("status {k} {got:?}, expected {want:?}")),
        }
    }
    for k in ["CapInh:", "CapPrm:", "CapEff:", "CapBnd:", "CapAmb:"] {
        match field(k) {
            Some(v) if v.bytes().all(|c| c == b'0') => {}
            got => return Err(format!("status {k} {got:?}, expected all zero")),
        }
    }
    Ok(())
}

/// Make the directories init uses for episodes (root 0700) and prompts (root 0755).
pub fn make_dirs() -> std::io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(EPISODES_DIR)?;
    std::fs::set_permissions(EPISODES_DIR, std::fs::Permissions::from_mode(0o700))?;
    std::fs::DirBuilder::new().recursive(true).mode(0o755).create(PROMPT_DIR)?;
    std::fs::set_permissions(PROMPT_DIR, std::fs::Permissions::from_mode(0o755))?;
    Ok(())
}

/// The limits an episode leaf gets, for the tests and the world role.
#[allow(dead_code)]
pub fn limits_of(s: &Settings) -> Limits {
    Limits::new(s.mem_mib, s.pids, &s.cpu_quota.as_cgroup())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::facts::Budget;
    use std::collections::BTreeMap;

    fn settings(pairs: &[(&str, &str)]) -> Settings {
        let mut all = vec![
            ("OPENSWARM_AGENT", "a"),
            ("OPENSWARM_MEM_MIB", "512"),
            ("OPENSWARM_CPU_QUOTA", "50000 100000"),
            ("OPENSWARM_PIDS", "256"),
            ("OPENSWARM_WORK_MIB", "128"),
            ("OPENSWARM_TMP_MIB", "64"),
            ("OPENSWARM_EPISODES", "2"),
        ];
        all.extend_from_slice(pairs);
        let env =
            crate::settings::from_env(all.iter().map(|(k, v)| (k.to_string(), v.to_string())))
                .unwrap();
        Settings::resolve(BTreeMap::new(), env).unwrap()
    }

    fn manifest() -> Manifest {
        Manifest::parse(
            format!(r#"{{"v":1,"arch":"{}","rows":{{"swarm":{{"path":"/usr/local/bin/swarm","sha256":"{}"}}}}}}"#, crate::manifest::ARCH, "a".repeat(64))
                .as_bytes(),
        )
        .unwrap()
    }

    #[test]
    fn prototype_confinement_does_not_create_an_episode_cgroup_or_report_counters() {
        let s = settings(&[
            ("OPENSWARM_TRANSPORT", "unix:/edge.sock"),
            ("OPENSWARM_DOCKER_PROTOTYPE", "1"),
        ]);
        let c = Confinement::create(&s, Path::new("/nonexistent-prototype-cgroup"), 1).unwrap();
        assert!(matches!(c, Confinement::DockerUidCohort));
        assert_eq!(c.observe(), None);
        assert!(c.remove().is_ok());
    }

    #[test]
    fn prototype_output_completion_propagates_failures_and_bounds_waiting() {
        let ok = std::thread::spawn(|| Ok(()));
        assert_eq!(finish_output(vec![Ok(ok)], Duration::from_secs(1)), Ok(()));
        let bad = std::thread::spawn(|| Err("disk full".into()));
        assert_eq!(finish_output(vec![Ok(bad)], Duration::from_secs(1)), Err("disk full".into()));
        assert!(finish_output(
            vec![Err(std::io::Error::other("no threads"))],
            Duration::from_secs(1)
        )
        .unwrap_err()
        .contains("no threads"));
        let (release, wait) = std::sync::mpsc::channel();
        let (done, complete) = std::sync::mpsc::channel();
        let stuck = std::thread::spawn(move || {
            let _ = wait.recv();
            let _ = done.send(());
            Ok(())
        });
        let result = finish_output(vec![Ok(stuck)], Duration::ZERO);
        release.send(()).unwrap();
        complete.recv_timeout(Duration::from_secs(1)).unwrap();
        assert_eq!(result, Err("output did not drain within the deadline".into()));
    }

    fn service(pairs: &[(&str, &str)]) -> Arc<Service> {
        Arc::new(Service::new(
            Arc::new(settings(pairs)),
            Arc::new(manifest()),
            Facts::new(Budget::default()),
            PathBuf::from("/nonexistent"),
        ))
    }

    #[test]
    fn admission_is_ordered_and_bound_to_the_recipe() {
        let svc = service(&[]);
        assert_eq!(
            svc.admit("scripted", 1),
            Err(Refused("not ready: the probes have not passed".into()))
        );
        svc.ready.store(true, Ordering::SeqCst);
        assert_eq!(svc.admit("scripted", 1), Ok(Launch::Scripted));
        assert_eq!(
            svc.admit("nanocodex", 1).unwrap_err().0,
            "launch \"nanocodex\" is not the recipe's (scripted)"
        );
        assert_eq!(svc.admit("sh", 1).unwrap_err().0, "unknown launch \"sh\"");
        assert_eq!(svc.admit("scripted", 2).unwrap_err().0, "episode 2: expected 1");
        assert_eq!(svc.admit("scripted", 0).unwrap_err().0, "episode 0: expected 1");
        svc.finish_for_test(Finished {
            n: 1,
            state: EpisodeState::Exited,
            exit_code: Some(0),
            signal: None,
            tail: String::new(),
            truncated: false,
            result_recorded: false,
        });
        assert_eq!(svc.admit("scripted", 1).unwrap_err().0, "episode 1: expected 2");
        assert_eq!(svc.admit("scripted", 2), Ok(Launch::Scripted));
        svc.finish_for_test(Finished {
            n: 2,
            state: EpisodeState::Exited,
            exit_code: Some(0),
            signal: None,
            tail: String::new(),
            truncated: false,
            result_recorded: false,
        });
        assert_eq!(svc.admit("scripted", 3).unwrap_err().0, "episode 3 is past the recipe's 2");
        svc.fail("facts overflow".into());
        assert!(svc.admit("scripted", 3).unwrap_err().0.starts_with("the run is ending"));
    }

    #[test]
    fn status_cancel_and_result_know_old_current_and_future_episodes() {
        let svc = service(&[]);
        assert_eq!(svc.status(1).unwrap_err().0, "episode 1 is not the current one");
        assert_eq!(svc.cancel(1).unwrap_err().0, "episode 1 is not running");
        assert_eq!(svc.result(1, "closed", 0).unwrap_err().0, "episode 1 has not finished");
        svc.finish_for_test(Finished {
            n: 1,
            state: EpisodeState::Deadline,
            exit_code: None,
            signal: Some(9),
            tail: "x".into(),
            truncated: true,
            result_recorded: false,
        });
        match svc.status(1).unwrap() {
            frame::Reply::State { episode, state, signal, truncated, .. } => {
                assert_eq!(
                    (episode, state, signal, truncated),
                    (1, EpisodeState::Deadline, Some(9), true)
                );
            }
            other => panic!("{other:?}"),
        }
        assert!(svc.status(2).is_err() && svc.status(0).is_err(), "future and old ids refuse");
        assert_eq!(svc.result(1, "closed", 3), Ok(()));
        assert_eq!(svc.result(1, "closed", 3).unwrap_err().0, "episode 1 already has a result");
        assert_eq!(svc.result(2, "closed", 3).unwrap_err().0, "episode 2 has not finished");
    }

    #[test]
    fn a_client_that_never_ran_is_named_and_ends_the_run() {
        use EpisodeState::*;
        assert_eq!(
            NotStarted::Missing("/usr/local/bin/nanocodex".into()).why(),
            "client missing: /usr/local/bin/nanocodex"
        );
        assert_eq!(NotStarted::from("fork: EAGAIN").why(), "client failed to start: fork: EAGAIN");
        // root measures only: an exit 127 is not an exec failure (that comes from the ready pipe)
        assert_eq!(never_ran(1, Exited, Some(127), None, 2), None, "127 with connections");
        assert_eq!(
            never_ran(1, Exited, Some(0), None, 0).as_deref(),
            Some("client made no connection in episode 1 (exit 0)")
        );
        assert_eq!(
            never_ran(1, Signaled, None, Some(11), 0).as_deref(),
            Some("client made no connection in episode 1 (signal 11)")
        );
        assert_eq!(never_ran(1, Exited, Some(0), None, 1), None, "it reached the edge");
        assert_eq!(never_ran(2, Exited, Some(0), None, 0), None, "only the first episode");
        for running in [Deadline, Cancelled, Oom] {
            assert_eq!(never_ran(1, running, None, Some(9), 0), None, "{running:?}");
        }

        let svc = service(&[]);
        svc.judge(1, Exited, Some(0), None, 4);
        assert_eq!((svc.client_failure(), svc.fatal()), (None, None));
        svc.judge(1, Exited, Some(0), None, 0);
        let why = "client made no connection in episode 1 (exit 0)".to_string();
        assert_eq!(svc.client_failure(), Some(why.clone()));
        assert_eq!(svc.fatal(), Some(why), "the control channel closes on it");
        svc.ready.store(true, Ordering::SeqCst);
        assert!(svc.admit("scripted", 2).unwrap_err().0.starts_with("the run is ending: client"));
    }

    #[test]
    fn an_agent_that_exits_1_at_once_is_reported_with_its_last_stderr_line() {
        // a real process that fails before any move, its output read as the supervisor reads it
        let t0 = Instant::now();
        let mut child = std::process::Command::new("/bin/sh")
            .args([
                "-c",
                "echo booting; echo 'warn: retrying' >&2; printf 'Error: 429 insufficient_quota: \
                 You have no credits remaining (key sk-dummy-0123-4567)\\n\\n' >&2; exit 1",
            ])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut c = Captured::default();
        for (stream, mut r) in [
            (0u8, Box::new(child.stdout.take().unwrap()) as Box<dyn std::io::Read>),
            (1u8, Box::new(child.stderr.take().unwrap())),
        ] {
            let mut buf = Vec::new();
            r.read_to_end(&mut buf).unwrap();
            c.take(stream, &buf, 1 << 20);
        }
        let code = child.wait().unwrap().code();
        let ms = t0.elapsed().as_millis() as u64;
        assert_eq!(code, Some(1));
        let svc = service(&[]);
        svc.report_agent_failure(1, EpisodeState::Exited, code, None, ms, &c.stderr_tail);
        let logs: Vec<String> = svc
            .facts
            .lines()
            .iter()
            .filter_map(|l| match Fact::parse_strict_clocked(l.trim_end().as_bytes()) {
                Ok((Fact::Log { line }, _)) => Some(line),
                _ => None,
            })
            .collect();
        assert_eq!(
            logs,
            [format!(
                "episode 1: agent failed: exit 1 after {ms} ms; last stderr: Error: 429 \
                 insufficient_quota: You have no credits remaining (key [redacted])"
            )]
        );
        // a clean exit, and the ends init itself caused, are not agent failures
        svc.report_agent_failure(2, EpisodeState::Exited, Some(0), None, 5, b"fine\n");
        for state in [EpisodeState::Deadline, EpisodeState::Cancelled, EpisodeState::Oom] {
            svc.report_agent_failure(2, state, None, Some(9), 5, b"x\n");
        }
        assert_eq!(svc.facts.lines().len(), 1);
        assert_eq!(
            (svc.fatal(), svc.client_failure()),
            (None, None),
            "a report, not the run's end"
        );
    }

    #[test]
    fn an_agent_failure_line_is_bounded_escaped_and_redacted() {
        use EpisodeState::*;
        assert_eq!(
            agent_failed(3, Signaled, None, Some(11), 7, b"").as_deref(),
            Some("episode 3: agent failed: signal 11 after 7 ms; no stderr")
        );
        assert_eq!(
            agent_failed(1, Exited, Some(2), None, 1, b"a\nb\xff\tc\r\n  \n").as_deref(),
            Some("episode 1: agent failed: exit 2 after 1 ms; last stderr: b\\xff\\x09c")
        );
        let long = [b"x".repeat(5000), b"\n".to_vec(), "é".repeat(400).into_bytes()].concat();
        let line = agent_failed(1, Exited, Some(1), None, 1, &long).unwrap();
        let said = line.split_once("last stderr: ").unwrap().1;
        assert_eq!(said.len(), FAILURE_STDERR_MAX);
        assert!(said.starts_with("\\xc3\\xa9") && said.is_ascii());
        let redact = |s: &str| String::from_utf8(redact_keys(s.as_bytes())).unwrap();
        assert_eq!(
            redact("Authorization: Bearer abc.def key=sk-proj-abcdefgh sk-short ok"),
            "Authorization: Bearer [redacted] [redacted] sk-short ok"
        );
        assert_eq!(redact("BEARER:\tabc x"), "BEARER:\t[redacted] x", "a colon and a tab");
        assert_eq!(redact("\"bearer\":\"abc\""), "\"bearer\":\"[redacted]\"");
        assert_eq!(redact("Bearer=abc then"), "[redacted] [redacted]", "glued, and the next");
        // Redaction and escaping come before the cut: the bound holds whatever grows the line,
        // and a key at the boundary is redacted whole, never left as a short fragment.
        let bearers = "bearer x ".repeat(200);
        let line = agent_failed(1, Exited, Some(1), None, 1, bearers.as_bytes()).unwrap();
        let said = line.split_once("last stderr: ").unwrap().1;
        assert_eq!(said.len(), FAILURE_STDERR_MAX);
        assert!(!said.contains(" x "), "{said}");
        let edge = format!("{}sk-abcd-efgh-ijkl", "y".repeat(FAILURE_STDERR_MAX - 5));
        let line = agent_failed(1, Exited, Some(1), None, 1, edge.as_bytes()).unwrap();
        let said = line.split_once("last stderr: ").unwrap().1;
        assert!(said.len() <= FAILURE_STDERR_MAX && !said.contains("sk-"), "{said}");
        let mut c = Captured::default();
        c.take(1, &vec![b'e'; 3 * STDERR_TAIL], 8);
        c.take(0, b"stdout is not stderr", 8);
        assert_eq!(c.stderr_tail.len(), STDERR_TAIL);
        assert!(c.stderr_tail.iter().all(|&b| b == b'e'));
    }

    #[test]
    fn output_accounting_caps_files_and_keeps_a_tail() {
        let mut c = Captured::default();
        assert_eq!(c.take(0, b"hello", 8), 5);
        assert_eq!(c.take(0, b"world!", 8), 3, "only 3 more bytes fit the cap");
        assert!(c.truncated);
        assert_eq!((c.stdout_bytes, c.stderr_bytes), (11, 0));
        assert_eq!(c.take(1, b"err", 8), 3);
        assert_eq!(c.tail, b"helloworld!err");
        let big = vec![b'x'; 3 * frame::TAIL];
        assert_eq!(c.take(0, &big, 1 << 30), big.len());
        assert_eq!(c.tail.len(), frame::TAIL);
        assert_eq!(truncation_marker(8), "\n[openswarm: truncated after 8 bytes]\n");
    }

    #[test]
    fn the_ready_gate_readback_is_strict() {
        let good = "Name:\tx\nUid:\t1000\t1000\t1000\t1000\nGid:\t1000\t1000\t1000\t1000\nCapInh:\t0000000000000000\n\
                    CapPrm:\t0000000000000000\nCapEff:\t0000000000000000\nCapBnd:\t0000000000000000\nCapAmb:\t0000000000000000\n\
                    NoNewPrivs:\t1\nSeccomp:\t2\nSeccomp_filters:\t1\n";
        assert_eq!(check_status(good, 1000), Ok(()));
        let stacked = good.replace("Seccomp_filters:\t1", "Seccomp_filters:\t2");
        assert_eq!(check_status_with_filters(&stacked, 1000, 2), Ok(()));
        assert!(check_status_with_filters(&stacked, 1000, 3).is_err());
        assert!(check_status(&good.replace("Seccomp:\t2", "Seccomp:\t0"), 1000)
            .unwrap_err()
            .contains("Seccomp:"));
        assert!(check_status(&good.replace("Seccomp_filters:\t1", "Seccomp_filters:\t2"), 1000)
            .unwrap_err()
            .contains("Seccomp_filters"));
        assert!(check_status(
            &good.replace("CapBnd:\t0000000000000000", "CapBnd:\t000001ffffffffff"),
            1000
        )
        .unwrap_err()
        .contains("CapBnd"));
        assert!(check_status(
            &good.replace("Uid:\t1000\t1000\t1000\t1000", "Uid:\t1000\t1000\t0\t1000"),
            1000
        )
        .unwrap_err()
        .contains("Uid"));
        assert!(check_status(good, 1001).is_err());
        assert_eq!(limits_of(&settings(&[])).memory_max, "536870912");
    }
}
