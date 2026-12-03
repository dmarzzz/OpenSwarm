//! `swarm rehearse`: the host rehearsal episode loop for the trusted, explicitly unsandboxed
//! `process` provider (SPEC §3.3). This is the runner as it stood before the control channel
//! (canonical `d54b2ee`): it waits for the world to open; then up to `episodes` times builds the
//! prompt, launches the client itself with a timeout, and blocks on `wait` (no model spend) until
//! something of the agent's changes. Stop on closed, episodes spent, budget spent or world gone.
//! The last line on stdout says why; the exit status is 0 for those four ends and non-zero for any
//! other ([`Stop`]), a client that never ran included (SPEC §5.3 rule 2): missing from the image,
//! failed to start, or a first episode that exited before any world call (the `swarm` tool marks
//! each world call it makes, [`Edge::called_file`]). Client output goes to a capped log in
//! `$HOME/.openswarm`, never to the facts channel.
//!
//! Trust: this module runs only as trusted scripted code on the operator's own host, where the
//! `process` provider already declares "no isolation". It does not self-harden, needs no
//! `swarm-init` control channel and never produces a security result; the native `swarm run` is
//! the confined guest runner and has no fallback to this loop. Only the explicit `rehearse`
//! command reaches it.

use crate::{
    cli::Cmd,
    edge::{Edge, Reply},
    prompt::{self, Kind, WAKE_TOPICS},
    runner::Stop,
};
use serde_json::{json, Value};
use std::{
    fs::{File, OpenOptions},
    io::{Read, Write},
    os::unix::process::CommandExt,
    path::Path,
    process::{Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, Mutex,
    },
    time::{Duration, Instant},
};

const CLIENT_LOG_CAP: u64 = 16 * 1024 * 1024;
/// How much of the latest client output is kept in memory to look for [`BUDGET_MARKERS`].
const TAIL: usize = 8192;
const NANOCODEX: &str = "/usr/local/bin/nanocodex";
/// What a spent model budget looks like in the client's log (the gateway's 429 error code).
const BUDGET_MARKERS: &[&str] = &["budget_exhausted", "budget exhausted"];
/// How long a finished client's output may keep draining. A process that escaped the episode's
/// group can hold the pipes open forever; past this the copiers are abandoned and anything they
/// read later is dropped.
const DRAIN_GRACE: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    pub agent: String,
    pub client: String,
    /// For the `scripted` client: the policy. `hostile` runs `swarm attack` once instead of
    /// playing stub moves.
    pub policy: String,
    pub model: Option<String>,
    pub thinking: String,
    pub episodes: u32,
    pub episode_timeout: Duration,
    pub command: Vec<String>,
    /// The agent's working directory: `$HOME`, `/work` in a guest (the `process` provider gives
    /// each agent its own).
    pub work: String,
    /// The edge as the client reaches it: `OPENSWARM_EDGE`, `http://127.0.0.1:4000` in a guest.
    pub edge: String,
}

impl Config {
    pub fn from_env(get: impl Fn(&str) -> Option<String>) -> Result<Config, String> {
        let n = |k: &str, d: u64| -> Result<u64, String> {
            get(k).map_or(Ok(d), |v| v.parse().map_err(|_| format!("{k} = {v:?} is not a number")))
        };
        let client = get("OPENSWARM_CLIENT").unwrap_or_else(|| "scripted".into());
        let command: Vec<String> = match get("OPENSWARM_COMMAND") {
            Some(c) => serde_json::from_str(&c).map_err(|e| format!("OPENSWARM_COMMAND: {e}"))?,
            None => vec![],
        };
        match client.as_str() {
            "scripted" | "nanocodex" => {}
            "command" if !command.is_empty() => {}
            "command" => return Err("client command needs OPENSWARM_COMMAND".into()),
            c => return Err(format!("unknown client {c:?}")),
        }
        let agent = get("OPENSWARM_AGENT").ok_or("no OPENSWARM_AGENT")?;
        Ok(Config {
            agent: agent.rsplit('/').next().unwrap_or(&agent).to_string(),
            client,
            policy: get("OPENSWARM_POLICY").unwrap_or_else(|| "greedy".into()),
            model: get("OPENSWARM_MODEL"),
            thinking: get("OPENSWARM_THINKING").unwrap_or_else(|| "low".into()),
            episodes: n("OPENSWARM_EPISODES", 12)? as u32,
            episode_timeout: Duration::from_secs(n("OPENSWARM_EPISODE_TIMEOUT_S", 24 * 3600)?),
            command,
            work: get("HOME").filter(|h| h.starts_with('/')).unwrap_or_else(|| "/work".into()),
            edge: get("OPENSWARM_EDGE")
                .unwrap_or_else(|| format!("http://{}", openswarm_proto::GUEST_EDGE_ADDR)),
        })
    }

    /// Where the runner keeps its state and the client log.
    fn state_dir(&self) -> String {
        format!("{}/.openswarm", self.work)
    }

    fn base_url(&self) -> String {
        format!("{}/v1", self.edge.trim_end_matches('/'))
    }
}

/// nanocodex as the lab runs it (note.md §10.1 at the repository root), checked against the pinned
/// release's flags. `--local` first: invoked as `nanocodex`, `run` is the managed (hosted) client,
/// which rejects `--api-key`; `--local` selects the local agent tree whose `run` takes the flags
/// below.
pub fn nanocodex_argv(cfg: &Config, prompt: &str) -> Result<Vec<String>, String> {
    let model = cfg.model.as_deref().ok_or("client nanocodex needs a model (agents.model)")?;
    let mut a: Vec<String> = [
        NANOCODEX,
        "--local",
        "run",
        "--api-key",
        "openswarm-guest-has-no-key",
        "--api-base-url",
        &cfg.base_url(),
        "--responses-transport",
        "https",
        "--model",
        model,
        "--thinking",
        &cfg.thinking,
        "--cwd",
        &cfg.work,
        "--mcp-defaults",
        "false",
        "--mcp-codex-config",
        "false",
        "--browser=none",
        "--image-generation",
        "false",
        "--subagents",
        "false",
        "--web-search",
        "false",
        "--rollouts",
        "false",
        "--memory",
        "false",
        "--store-responses",
        "false",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    a.push(prompt.into());
    Ok(a)
}

/// The argv of one model-client episode: nanocodex (which must be at `nanocodex`) or the command
/// template. `Err` names a client that cannot start: `client missing: …`, `client failed to
/// start: …`.
pub fn client_argv(
    cfg: &Config,
    nanocodex: &Path,
    prompt: &str,
    prompt_file: &str,
    episode: u32,
) -> Result<Vec<String>, String> {
    if cfg.client != "nanocodex" {
        return Ok(fill_template(&cfg.command, cfg, prompt, prompt_file, episode));
    }
    if !nanocodex.exists() {
        return Err(format!("client missing: {}", nanocodex.display()));
    }
    let mut a = nanocodex_argv(cfg, prompt).map_err(|e| format!("client failed to start: {e}"))?;
    a[0] = nanocodex.display().to_string();
    Ok(a)
}

/// Why `argv0` did not start: a path that is not there is a missing client.
fn spawn_failure(argv0: &str, e: &std::io::Error) -> String {
    if e.kind() == std::io::ErrorKind::NotFound {
        format!("client missing: {argv0}")
    } else {
        format!("client failed to start: {argv0}: {e}")
    }
}

/// A first episode whose client exited by itself without one world call never played.
fn no_world_call(n: u32, end: &EpisodeEnd, called: bool) -> Option<String> {
    match end {
        EpisodeEnd::Exited(status) if n == 1 && !called => {
            Some(format!("client made no world call in episode 1 ({status})"))
        }
        _ => None,
    }
}

/// Fill a `command` template: `{prompt}`, `{prompt_file}`, `{model}`, `{base_url}`, `{api_key}`,
/// `{cwd}`, `{agent}`, `{episode}`. Each argument stays one argument (no shell).
pub fn fill_template(
    t: &[String],
    cfg: &Config,
    prompt: &str,
    prompt_file: &str,
    episode: u32,
) -> Vec<String> {
    t.iter()
        .map(|a| {
            a.replace("{prompt_file}", prompt_file)
                .replace("{model}", cfg.model.as_deref().unwrap_or(""))
                .replace("{base_url}", &cfg.base_url())
                .replace("{api_key}", "openswarm-guest-has-no-key")
                .replace("{cwd}", &cfg.work)
                .replace("{agent}", &cfg.agent)
                .replace("{episode}", &episode.to_string())
                // last, so a prompt that contains "{model}" is not expanded
                .replace("{prompt}", prompt)
        })
        .collect()
}

/// The lab's "world gone" rule: give up after `reads` failed reads in a row once `quiet` has passed
/// since the last answer (`first` if the world has never answered).
pub struct Gone {
    failed: u32,
    answered: bool,
    heard: Instant,
    reads: u32,
    quiet: Duration,
    first: Duration,
}

impl Gone {
    pub fn new(reads: u32, quiet: Duration, first: Duration) -> Gone {
        Gone { failed: 0, answered: false, heard: Instant::now(), reads, quiet, first }
    }
    pub fn answer(&mut self) {
        self.failed = 0;
        self.answered = true;
        self.heard = Instant::now();
    }
    /// One failed read at `now`; true when it is time to give up.
    pub fn fail(&mut self, now: Instant) -> bool {
        self.failed += 1;
        let limit = if self.answered { self.quiet } else { self.first };
        self.failed >= self.reads && now.duration_since(self.heard) >= limit
    }
}

/// The client log, shared by the threads that copy a client's stdout and stderr; it stops growing
/// at the cap. The last [`TAIL`] bytes written are also kept in memory: the client runs as the same
/// uid and may replace the file on disk (a huge file, a symlink to `/dev/zero`), so the runner
/// never reads it back.
#[derive(Clone)]
struct Log(Arc<Mutex<LogState>>);

struct LogState {
    file: Option<File>,
    left: u64,
    tail: Vec<u8>,
}

impl Log {
    fn open(state_dir: &str) -> Log {
        let _ = std::fs::create_dir_all(state_dir);
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(format!("{state_dir}/client.log"))
            .ok();
        Log::new(file)
    }
    fn new(file: Option<File>) -> Log {
        Log(Arc::new(Mutex::new(LogState {
            file,
            left: CLIENT_LOG_CAP,
            tail: Vec::with_capacity(2 * TAIL),
        })))
    }
    fn write(&self, b: &[u8]) {
        let mut g = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let n = (b.len() as u64).min(g.left) as usize;
        if n > 0 {
            if let Some(f) = g.file.as_mut() {
                let _ = f.write_all(&b[..n]);
            }
            g.left -= n as u64;
        }
        g.tail.extend_from_slice(&b[b.len().saturating_sub(TAIL)..]);
        let over = g.tail.len().saturating_sub(TAIL);
        g.tail.drain(..over);
    }
    fn line(&self, s: &str) {
        self.write(format!("[swarm rehearse] {s}\n").as_bytes());
    }
    /// Copy `r` into the log on a thread until end of file or until `c` is abandoned.
    fn copy_from(&self, mut r: impl Read + Send + 'static, c: &mut Copiers) {
        let (log, stop, done) = (self.clone(), c.stop.clone(), c.tx.clone());
        c.n += 1;
        std::thread::spawn(move || {
            let mut buf = [0u8; 8192];
            while let Ok(n) = r.read(&mut buf) {
                if n == 0 || stop.load(Ordering::SeqCst) {
                    break;
                }
                log.write(&buf[..n]);
            }
            let _ = done.send(());
        });
    }
    /// Whether the latest output says the model budget is spent.
    fn tail_has_budget_marker(&self) -> bool {
        let g = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let tail = String::from_utf8_lossy(&g.tail).to_ascii_lowercase();
        BUDGET_MARKERS.iter().any(|m| tail.contains(m))
    }
}

/// The output copiers of one client run.
struct Copiers {
    n: usize,
    stop: Arc<AtomicBool>,
    tx: mpsc::Sender<()>,
    rx: mpsc::Receiver<()>,
}

impl Copiers {
    fn new() -> Copiers {
        let (tx, rx) = mpsc::channel();
        Copiers { n: 0, stop: Arc::new(AtomicBool::new(false)), tx, rx }
    }
    /// Wait up to `grace` for every copier to reach end of file, then abandon the rest: a blocked
    /// copier thread is left behind (it holds only a pipe's read end) and drops whatever it
    /// reads later. Returns how many were abandoned. Never blocks longer than `grace`, whoever
    /// holds the write ends.
    fn finish(&self, grace: Duration) -> usize {
        let until = Instant::now() + grace;
        let mut left = self.n;
        while left > 0 {
            match self.rx.recv_timeout(until.saturating_duration_since(Instant::now())) {
                Ok(()) => left -= 1,
                Err(_) => break,
            }
        }
        self.stop.store(true, Ordering::SeqCst);
        left
    }
}

#[derive(Debug, PartialEq, Eq)]
enum EpisodeEnd {
    Closed,
    Gone,
    Budget,
    /// The client exited by itself, with this status.
    Exited(String),
    /// The episode ended some other way (its deadline, a lost wait).
    Other,
    /// The client never ran: the run stops with this reason.
    Failed(String),
}

struct Runner {
    cfg: Config,
    edge: Edge,
    gone: Gone,
    log: Log,
}

/// Read once: `Some(v)` for an answer (a refusal included), `None` for silence. `Err` when the
/// world is gone.
fn read(edge: &Edge, gone: &mut Gone, cmd: &Cmd) -> Result<Option<Value>, ()> {
    match edge.call(cmd) {
        Reply::Ok(v) | Reply::Refused(_, v) => {
            gone.answer();
            Ok(Some(v))
        }
        Reply::Silent(_) => {
            if gone.fail(Instant::now()) {
                return Err(());
            }
            std::thread::sleep(Duration::from_secs(1));
            Ok(None)
        }
    }
}

fn state(v: &Value) -> &str {
    v.get("state").and_then(Value::as_str).unwrap_or("")
}

fn ready(v: &Value) -> Vec<String> {
    v.get("ready")
        .and_then(Value::as_array)
        .map_or(vec![], |a| a.iter().filter_map(|t| Some(t.as_str()?.into())).collect())
}

fn wait_cmd(topics: &str, timeout_s: u64) -> Cmd {
    Cmd::Wait {
        topics: topics.split(',').map(String::from).collect(),
        timeout_s: timeout_s.clamp(1, crate::cli::MAX_WAIT_S),
        since: None,
    }
}

impl Runner {
    /// Block until the world opens. `Err(why)` if it closes first or is gone.
    fn wait_open(&mut self) -> Result<(), String> {
        loop {
            let Some(v) = read(&self.edge, &mut self.gone, &Cmd::View).map_err(|_| "world gone")?
            else {
                continue
            };
            match state(&v) {
                "open" => return Ok(()),
                "closed" => return Err("closed before it opened".into()),
                _ => {
                    // Not open yet (or a refusal): one parked wait, no polling.
                    let _ = read(&self.edge, &mut self.gone, &wait_cmd("open,closed", 25))
                        .map_err(|_| "world gone")?;
                }
            }
        }
    }

    fn scripted(&mut self, deadline: Instant) -> EpisodeEnd {
        let mut moves = 0u64;
        let end = loop {
            if Instant::now() >= deadline {
                break EpisodeEnd::Other;
            }
            let v = match read(&self.edge, &mut self.gone, &Cmd::View) {
                Err(()) => break EpisodeEnd::Gone,
                Ok(None) => continue,
                Ok(Some(v)) => v,
            };
            if state(&v) == "closed" {
                break EpisodeEnd::Closed;
            }
            if let Some(m) = v.get("stubMove").filter(|m| m.is_object()) {
                match self.edge.call(&Cmd::Act(m.clone())) {
                    Reply::Ok(r) => {
                        moves += 1;
                        self.log.line(&format!("played {m} -> {r}"));
                    }
                    Reply::Refused(st, r) => self.log.line(&format!("refused {m} ({st}): {r}")),
                    Reply::Silent(e) => self.log.line(&format!("no answer to {m}: {e}")),
                }
            }
            let left = deadline.saturating_duration_since(Instant::now()).as_secs();
            match read(&self.edge, &mut self.gone, &wait_cmd(WAKE_TOPICS, left.min(25))) {
                Err(()) => break EpisodeEnd::Gone,
                Ok(Some(w)) if ready(&w).iter().any(|t| t == "closed") => break EpisodeEnd::Closed,
                _ => {}
            }
        };
        self.log.line(&format!("scripted client played {moves} moves"));
        end
    }

    /// The hostile scripted agent (T12): run `swarm attack` once, then wait quietly until the world
    /// closes, so the honest agents finish their game. Every refused attempt is in the client
    /// log, `access.jsonl` and `events.jsonl`.
    fn hostile(&mut self) -> (Stop, u32) {
        let exe = std::env::current_exe()
            .map_or_else(|_| "swarm".to_string(), |p| p.to_string_lossy().into_owned());
        self.log.line("hostile policy: running swarm attack");
        let deadline = Instant::now() + self.cfg.episode_timeout;
        let end = self.subprocess(vec![exe, "attack".into()], deadline);
        self.log.line("hostile attack finished; waiting for the world to close");
        match end {
            EpisodeEnd::Gone => return (clean("world gone"), 1),
            EpisodeEnd::Failed(why) => return (Stop::Failed(why), 1),
            _ => {}
        }
        loop {
            match read(&self.edge, &mut self.gone, &wait_cmd("closed", 25)) {
                Err(()) => return (clean("world gone"), 1),
                Ok(Some(w)) if ready(&w).iter().any(|t| t == "closed") => {
                    return (clean("closed"), 1)
                }
                Ok(Some(_)) | Ok(None) => {
                    if let Ok(Some(v)) = read(&self.edge, &mut self.gone, &Cmd::View) &&
                        state(&v) == "closed"
                    {
                        return (clean("closed"), 1);
                    }
                }
            }
        }
    }

    fn subprocess(&mut self, argv: Vec<String>, deadline: Instant) -> EpisodeEnd {
        let mut cmd = Command::new(&argv[0]);
        cmd.args(&argv[1..])
            .current_dir(&self.cfg.work)
            .env("CODEX_HOME", format!("{}/codex-home", self.cfg.state_dir()))
            .env("NANOCODEX_COMPUTER", "none")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0);
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                let why = spawn_failure(&argv[0], &e);
                self.log.line(&why);
                return EpisodeEnd::Failed(why);
            }
        };
        let pgid = child.id();
        let mut copiers = Copiers::new();
        if let Some(o) = child.stdout.take() {
            self.log.copy_from(o, &mut copiers);
        }
        if let Some(e) = child.stderr.take() {
            self.log.copy_from(e, &mut copiers);
        }
        let (status, exited) = loop {
            match child.try_wait() {
                Ok(Some(st)) => break (format!("{st}"), true),
                Ok(None) if Instant::now() >= deadline => break ("timed out".into(), false),
                Ok(None) => std::thread::sleep(Duration::from_millis(100)),
                Err(e) => break (format!("wait: {e}"), false),
            }
        };
        // The whole group goes, finished or not: nothing of an episode outlives it.
        crate::rehearsal_sys::kill_group(pgid);
        let _ = child.wait();
        // Bounded: a process that left the group may still hold the pipes (swarm-init's cohort kill
        // gets it later).
        let abandoned = copiers.finish(DRAIN_GRACE);
        self.log.line(&format!("client {status}"));
        if abandoned > 0 {
            self.log.line(&format!(
                "{abandoned} output pipes still open after the client exited; stopped reading them"
            ));
        }
        if self.log.tail_has_budget_marker() {
            EpisodeEnd::Budget
        } else if exited {
            EpisodeEnd::Exited(status)
        } else {
            EpisodeEnd::Other
        }
    }

    /// One model-client episode: the prompt, the argv, the client; a first episode is also judged
    /// for a world call.
    fn client_episode(
        &mut self,
        n: u32,
        rules: &Value,
        view: &Value,
        woke: &[String],
        deadline: Instant,
    ) -> EpisodeEnd {
        let kind = if n == 1 { Kind::First } else { Kind::Continue(woke) };
        let p = prompt::build(kind, &self.cfg.agent, rules, view);
        let pf = format!("{}/prompt.md", self.cfg.state_dir());
        let _ = std::fs::write(&pf, &p);
        let argv = match client_argv(&self.cfg, Path::new(NANOCODEX), &p, &pf, n) {
            Ok(a) => a,
            Err(why) => {
                self.log.line(&why);
                return EpisodeEnd::Failed(why);
            }
        };
        let called = self.edge.called_file();
        // a marker left from before must go, or a client that never plays would pass
        if n == 1 &&
            let Err(e) = std::fs::remove_file(&called) &&
            e.kind() != std::io::ErrorKind::NotFound
        {
            let why =
                format!("the world-call marker {} could not be cleared: {e}", called.display());
            self.log.line(&why);
            return EpisodeEnd::Failed(why);
        }
        let end = self.subprocess(argv, deadline);
        match no_world_call(n, &end, called.exists()) {
            Some(why) => {
                self.log.line(&why);
                EpisodeEnd::Failed(why)
            }
            None => end,
        }
    }

    fn episodes(&mut self) -> (Stop, u32) {
        if let Err(why) = self.wait_open() {
            return (Stop::Clean(why), 0);
        }
        let rules = loop {
            match read(&self.edge, &mut self.gone, &Cmd::Rules) {
                Err(()) => return (clean("world gone"), 0),
                Ok(Some(r)) => break r,
                Ok(None) => continue,
            }
        };
        if self.cfg.client == "scripted" && self.cfg.policy == "hostile" {
            return self.hostile();
        }
        let mut woke: Vec<String> = vec![];
        let mut n = 0;
        while n < self.cfg.episodes {
            let view = match read(&self.edge, &mut self.gone, &Cmd::View) {
                Err(()) => return (clean("world gone"), n),
                Ok(None) => continue,
                Ok(Some(v)) => v,
            };
            if state(&view) == "closed" {
                return (clean("closed"), n);
            }
            n += 1;
            let deadline = Instant::now() + self.cfg.episode_timeout;
            self.log.line(&format!("episode {n} starts"));
            let end = match self.cfg.client.as_str() {
                "scripted" => self.scripted(deadline),
                _ => self.client_episode(n, &rules, &view, &woke, deadline),
            };
            match end {
                EpisodeEnd::Closed => return (clean("closed"), n),
                EpisodeEnd::Gone => return (clean("world gone"), n),
                EpisodeEnd::Budget => return (clean("budget spent"), n),
                EpisodeEnd::Failed(why) => return (Stop::Failed(why), n),
                EpisodeEnd::Exited(_) | EpisodeEnd::Other => {}
            }
            if n >= self.cfg.episodes {
                break;
            }
            // Between episodes: block (no model call) until something of this agent's changes or
            // the world closes.
            woke = loop {
                match read(&self.edge, &mut self.gone, &wait_cmd(WAKE_TOPICS, 25)) {
                    Err(()) => return (clean("world gone"), n),
                    Ok(Some(w)) => {
                        let r = ready(&w);
                        if r.iter().any(|t| t == "closed") {
                            return (clean("closed"), n);
                        }
                        if !r.is_empty() {
                            break r;
                        }
                    }
                    Ok(None) => {}
                }
            };
        }
        (clean("episodes spent"), n)
    }
}

fn clean(why: &str) -> Stop {
    Stop::Clean(why.into())
}

pub fn run() -> i32 {
    let cfg = match Config::from_env(|k| std::env::var(k).ok()) {
        Ok(c) => c,
        Err(e) => return Stop::Failed(format!("bad runner settings: {e}")).finish(0),
    };
    let edge = match Edge::from_env() {
        Ok(e) => e,
        Err(e) => return Stop::Failed(e).finish(0),
    };
    let gone = Gone::new(5, Duration::from_secs(20), Duration::from_secs(120));
    let log = Log::open(&cfg.state_dir());
    let mut r = Runner { cfg, edge, gone, log };
    println!(
        "{}",
        json!({"runner": "rehearsal", "client": r.cfg.client, "episodes": r.cfg.episodes})
    );
    let (stop, n) = r.episodes();
    r.log.line(&format!("done: {} after {n} episodes", stop.why()));
    stop.finish(n)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn cfg(pairs: &[(&str, &str)]) -> Result<Config, String> {
        let m: BTreeMap<String, String> =
            pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        Config::from_env(|k| m.get(k).cloned())
    }

    #[test]
    fn config_from_env() {
        let c = cfg(&[("OPENSWARM_AGENT", "local/agent-2")]).unwrap();
        assert_eq!((c.agent.as_str(), c.client.as_str(), c.episodes), ("agent-2", "scripted", 12));
        assert_eq!(
            cfg(&[("OPENSWARM_AGENT", "a"), ("OPENSWARM_CLIENT", "command")]),
            Err("client command needs OPENSWARM_COMMAND".into())
        );
        assert_eq!(
            cfg(&[("OPENSWARM_AGENT", "a"), ("OPENSWARM_EPISODES", "x")]),
            Err("OPENSWARM_EPISODES = \"x\" is not a number".into())
        );
        assert_eq!(cfg(&[]), Err("no OPENSWARM_AGENT".into()));
    }

    #[test]
    fn nanocodex_flags() {
        let mut c = cfg(&[("OPENSWARM_AGENT", "a"), ("OPENSWARM_CLIENT", "nanocodex")]).unwrap();
        assert_eq!(
            nanocodex_argv(&c, "p"),
            Err("client nanocodex needs a model (agents.model)".into())
        );
        c.model = Some("gpt-5.6-luna".into());
        let a = nanocodex_argv(&c, "the prompt").unwrap();
        assert_eq!(&a[..3], ["/usr/local/bin/nanocodex", "--local", "run"]);
        assert!(a.windows(2).any(|w| w == ["--api-base-url", "http://127.0.0.1:4000/v1"]));
        assert!(a.windows(2).any(|w| w == ["--api-key", "openswarm-guest-has-no-key"]));
        assert!(a.windows(2).any(|w| w == ["--model", "gpt-5.6-luna"]));
        assert!(a.windows(2).any(|w| w == ["--cwd", "/work"]));
        assert!(a.contains(&"--browser=none".to_string()));
        assert_eq!(a.last().unwrap(), "the prompt");
    }

    #[test]
    fn a_missing_or_unstartable_client_is_named() {
        let mut c = cfg(&[("OPENSWARM_AGENT", "a"), ("OPENSWARM_CLIENT", "nanocodex")]).unwrap();
        let absent = Path::new("/nonexistent/openswarm/nanocodex");
        assert_eq!(
            client_argv(&c, absent, "p", "/p", 1),
            Err("client missing: /nonexistent/openswarm/nanocodex".into())
        );
        let present = std::env::current_exe().unwrap();
        assert_eq!(
            client_argv(&c, &present, "p", "/p", 1),
            Err("client failed to start: client nanocodex needs a model (agents.model)".into())
        );
        c.model = Some("m".into());
        let a = client_argv(&c, &present, "p", "/p", 1).unwrap();
        assert_eq!(a[0], present.display().to_string());
        assert_eq!(a.last().unwrap(), "p");
        let gone = std::io::Error::from(std::io::ErrorKind::NotFound);
        assert_eq!(spawn_failure("/x/y", &gone), "client missing: /x/y");
        let denied = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        assert!(spawn_failure("/x/y", &denied).starts_with("client failed to start: /x/y: "));
    }

    /// A runner whose world is unreachable, working in a fresh directory.
    fn offline_runner(work: &Path) -> Runner {
        let mut c = cfg(&[
            ("OPENSWARM_AGENT", "a"),
            ("OPENSWARM_CLIENT", "command"),
            ("OPENSWARM_COMMAND", r#"["/bin/sh","-c","exit 0"]"#),
        ])
        .unwrap();
        c.work = work.display().to_string();
        Runner {
            edge: Edge {
                addr: "127.0.0.1:9".parse().unwrap(),
                cursor_file: work.join(".openswarm").join("cursor"),
            },
            cfg: c,
            gone: Gone::new(5, Duration::from_secs(20), Duration::from_secs(120)),
            log: Log::new(None),
        }
    }

    #[test]
    fn a_client_that_never_ran_fails_the_rehearsal() {
        let work = std::env::temp_dir().join(format!("osw-rehearse-{}", std::process::id()));
        std::fs::create_dir_all(work.join(".openswarm")).unwrap();
        let mut r = offline_runner(&work);
        let soon = Instant::now() + Duration::from_secs(20);
        assert_eq!(
            r.subprocess(vec!["/nonexistent/openswarm/client".into()], soon),
            EpisodeEnd::Failed("client missing: /nonexistent/openswarm/client".into())
        );
        let quiet = r.subprocess(vec!["/bin/sh".into(), "-c".into(), "exit 0".into()], soon);
        assert!(matches!(&quiet, EpisodeEnd::Exited(st) if st.contains('0')), "{quiet:?}");
        // the first episode of a command client that exits without a world call
        let (view, rules) = (json!({"state": "open"}), json!({}));
        let end = r.client_episode(1, &rules, &view, &[], soon);
        let EpisodeEnd::Failed(why) = end else { panic!("{end:?}") };
        assert!(why.starts_with("client made no world call in episode 1 ("), "{why}");
        // a later episode, or a first one with a world call marked, is not judged
        assert!(matches!(r.client_episode(2, &rules, &view, &[], soon), EpisodeEnd::Exited(_)));
        assert_eq!(no_world_call(1, &EpisodeEnd::Exited("exit status: 0".into()), true), None);
        assert_eq!(no_world_call(1, &EpisodeEnd::Other, false), None, "a deadline is not judged");
        // a stale marker that cannot be removed fails the first episode rather than passing it
        let called = r.edge.called_file();
        std::fs::create_dir_all(&called).unwrap();
        std::fs::write(called.join("x"), b"").unwrap();
        let EpisodeEnd::Failed(why) = r.client_episode(1, &rules, &view, &[], soon) else {
            panic!("a marker that stays must not pass")
        };
        assert!(why.starts_with("the world-call marker "), "{why}");
        std::fs::remove_dir_all(&work).unwrap();
    }

    #[test]
    fn templates_fill_without_a_shell() {
        let c = cfg(&[
            ("OPENSWARM_AGENT", "a"),
            ("OPENSWARM_MODEL", "m"),
            ("OPENSWARM_CLIENT", "command"),
            ("OPENSWARM_COMMAND", r#"["codex","exec","--model","{model}","{prompt}"]"#),
        ])
        .unwrap();
        let out = fill_template(&c.command, &c, "say {model}; rm -rf /", "/p", 3);
        assert_eq!(out, ["codex", "exec", "--model", "m", "say {model}; rm -rf /"]);
        assert_eq!(
            fill_template(&["{agent}-{episode}@{prompt_file}".into()], &c, "", "/p", 3),
            ["a-3@/p"]
        );
        let t = ["{base_url}".to_string(), "{cwd}".to_string()];
        assert_eq!(
            fill_template(&t, &c, "", "/p", 1),
            ["http://127.0.0.1:4000/v1", "/work"],
            "a guest's"
        );
        let host = cfg(&[
            ("OPENSWARM_AGENT", "a"),
            ("HOME", "/runs/x/agent-1"),
            ("OPENSWARM_EDGE", "http://127.0.0.1:41003"),
        ])
        .unwrap();
        assert_eq!(
            fill_template(&t, &host, "", "/p", 1),
            ["http://127.0.0.1:41003/v1", "/runs/x/agent-1"],
            "process"
        );
    }

    #[test]
    fn budget_marker_comes_from_the_bounded_tail_not_the_file() {
        let log = Log::new(None);
        assert!(!log.tail_has_budget_marker());
        log.write(b"error: 429 budget_exhausted\n");
        assert!(log.tail_has_budget_marker());
        log.write(&vec![b'x'; 3 * TAIL]);
        assert!(!log.tail_has_budget_marker(), "pushed out of the tail");
        assert_eq!(log.0.lock().unwrap().tail.len(), TAIL);
        log.write(b"Budget Exhausted");
        assert!(log.tail_has_budget_marker());
    }

    #[test]
    fn copiers_do_not_wait_for_an_escaped_writer() {
        let log = Log::new(None);
        let mut c = Copiers::new();
        let (done_r, mut done_w) = std::io::pipe().unwrap();
        let (held_r, mut held_w) = std::io::pipe().unwrap();
        log.copy_from(done_r, &mut c);
        log.copy_from(held_r, &mut c);
        done_w.write_all(b"finished\n").unwrap();
        drop(done_w);
        let t = Instant::now();
        assert_eq!(c.finish(Duration::from_millis(300)), 1, "the held pipe is abandoned");
        assert!(
            t.elapsed() < Duration::from_secs(2),
            "bounded by the grace, took {:?}",
            t.elapsed()
        );
        // `held_w` is still open (the escaped process); what it writes now is read once more and
        // dropped.
        held_w.write_all(b"budget_exhausted\n").unwrap();
        c.rx.recv_timeout(Duration::from_secs(5))
            .expect("the abandoned copier stops after its next read");
        let tail = String::from_utf8_lossy(&log.0.lock().unwrap().tail).into_owned();
        assert_eq!(tail, "finished\n");
        let mut c = Copiers::new();
        let (r, w) = std::io::pipe().unwrap();
        log.copy_from(r, &mut c);
        drop(w);
        assert_eq!(c.finish(Duration::from_secs(5)), 0);
    }

    #[test]
    fn gone_after_reads_and_quiet_time() {
        let mut g = Gone::new(3, Duration::from_secs(20), Duration::from_secs(120));
        let t = g.heard;
        assert!(!g.fail(t + Duration::from_secs(200)));
        assert!(!g.fail(t + Duration::from_secs(200)));
        assert!(g.fail(t + Duration::from_secs(200)), "never answered: 120 s");
        g.answer();
        let t = g.heard;
        for _ in 0..2 {
            assert!(!g.fail(t + Duration::from_secs(30)));
        }
        assert!(!g.fail(t + Duration::from_secs(19)), "three reads but not yet 20 s");
        assert!(g.fail(t + Duration::from_secs(21)));
    }
}
