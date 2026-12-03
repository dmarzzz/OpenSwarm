//! `swarm run`: the episode loop (uid runner). It self-hardens (`sys::self_harden`), connects to
//! init's control channel, waits for the world to open, and for each episode builds the prompt from
//! the view, asks init to start the pinned client (`start-episode`), waits for init's `status` to
//! report the end, and relays its own judgment (`episode-result`). Between episodes it blocks on
//! `swarm wait` (no model spend). It never launches a client itself and never writes a fact: root's
//! `Fact::Episode` is the trusted record; this loop's stdout is advisory only.
//!
//! It exits 0 only for the clean ends ([`Stop::Clean`]: episodes spent, closed, budget spent,
//! world gone). Anything else is [`Stop::Failed`] and a non-zero exit, a client that never ran
//! (SPEC §5.3 rule 2) included: init refuses its start with `client missing: …` or `client failed
//! to start: …`, or, when its first episode made no connection to the edge, ends the run and
//! closes control.

use crate::{
    cli::Cmd,
    control::Control,
    edge::{Edge, Reply},
    frame::{self, Reply as CtrlReply, Request},
    prompt::{self, Kind, WAKE_TOPICS},
};
use openswarm_proto::EpisodeState;
use serde_json::{json, Value};
use std::time::{Duration, Instant};

/// What a spent model budget looks like in the client's output tail (the gateway's 429 error code).
const BUDGET_MARKERS: &[&str] = &["budget_exhausted", "budget exhausted"];

#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    pub agent: String,
    pub client: String,
    /// For the `scripted` client: the policy. `hostile` is its own pinned launch.
    pub policy: String,
    pub episodes: u32,
    pub episode_timeout: Duration,
    /// The edge as the runner reaches it: `OPENSWARM_EDGE`, `http://127.0.0.1:4000` in a guest.
    pub edge: String,
}

impl Config {
    pub fn from_env(get: impl Fn(&str) -> Option<String>) -> Result<Config, String> {
        let n = |k: &str, d: u64| -> Result<u64, String> {
            get(k).map_or(Ok(d), |v| v.parse().map_err(|_| format!("{k} = {v:?} is not a number")))
        };
        let client = get("OPENSWARM_CLIENT").unwrap_or_else(|| "scripted".into());
        if !["scripted", "nanocodex", "command"].contains(&client.as_str()) {
            return Err(format!("unknown client {client:?}"));
        }
        let agent = get("OPENSWARM_AGENT").ok_or("no OPENSWARM_AGENT")?;
        Ok(Config {
            agent: agent.rsplit('/').next().unwrap_or(&agent).to_string(),
            client,
            policy: get("OPENSWARM_POLICY").unwrap_or_else(|| "greedy".into()),
            episodes: n("OPENSWARM_EPISODES", 12)? as u32,
            episode_timeout: Duration::from_secs(n("OPENSWARM_EPISODE_TIMEOUT_S", 24 * 3600)?),
            edge: get("OPENSWARM_EDGE")
                .unwrap_or_else(|| format!("http://{}", openswarm_proto::GUEST_EDGE_ADDR)),
        })
    }

    /// The launch id init must start for this recipe (mirrors `swarm-init`'s
    /// `Launch::of_settings`).
    pub fn launch(&self) -> &'static str {
        match (self.client.as_str(), self.policy.as_str()) {
            ("nanocodex", _) => "nanocodex",
            ("command", _) => "command",
            (_, "hostile") => "hostile",
            _ => "scripted",
        }
    }

    /// Whether this client needs a prompt built from the view (model and template clients do;
    /// scripted does not).
    pub fn needs_prompt(&self) -> bool {
        matches!(self.client.as_str(), "nanocodex" | "command")
    }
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

/// How the loop stopped: the line it prints and its exit status.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stop {
    /// Episodes spent, closed, budget spent, world gone: exit 0.
    Clean(String),
    /// Anything else: the run did not do what it was asked. Exit [`Stop::FAILED`].
    Failed(String),
}

impl Stop {
    /// The exit status of a failed runner.
    pub const FAILED: i32 = 1;

    pub fn why(&self) -> &str {
        match self {
            Stop::Clean(w) | Stop::Failed(w) => w,
        }
    }

    pub fn code(&self) -> i32 {
        match self {
            Stop::Clean(_) => 0,
            Stop::Failed(_) => Stop::FAILED,
        }
    }

    /// The last line on stdout: `{"done":true,"why":…,"episodes":n}`, plus `"failed":true` for a
    /// failure.
    pub fn line(&self, episodes: u32) -> Value {
        let mut v = json!({"done": true, "why": self.why(), "episodes": episodes});
        if let Stop::Failed(_) = self {
            v["failed"] = json!(true);
        }
        v
    }

    /// Print [`Stop::line`] and return the exit status.
    pub fn finish(&self, episodes: u32) -> i32 {
        println!("{}", self.line(episodes));
        self.code()
    }
}

fn clean(why: &str) -> Stop {
    Stop::Clean(why.into())
}

#[derive(Debug, PartialEq, Eq)]
enum End {
    Budget,
    /// The episode ended some other way (exit, deadline); keep going.
    Other,
    /// Init refused or the control channel failed: the run stops with this reason.
    Control(String),
}

impl End {
    /// Whether the loop stops after this episode, and how.
    fn stop(self) -> Option<Stop> {
        match self {
            End::Budget => Some(clean("budget spent")),
            End::Other => None,
            End::Control(why) => Some(Stop::Failed(why)),
        }
    }
}

struct Runner {
    cfg: Config,
    edge: Edge,
    control: Control,
    gone: Gone,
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

/// How often an episode's wait looks at the world for its close.
const CLOSE_POLL: Duration = Duration::from_secs(2);

/// How long a 429 from the edge holds the next read back: the edge's own `retry-after` (1 s).
const REFUSED_BACKOFF: Duration = Duration::from_secs(1);

/// Read once: `Some(v)` for an answer (a refusal included), `None` for silence. `Err` when the
/// world is gone. A 429 (rate or connection limit) waits out the edge's `retry-after` before it
/// returns: the wake loop re-reads at once on any answer without a wake, and without the wait a
/// refused agent hammered its edge hundreds of times a second (mapint-real2).
fn read(edge: &Edge, gone: &mut Gone, cmd: &Cmd) -> Result<Option<Value>, ()> {
    match edge.call(cmd) {
        Reply::Ok(v) => {
            gone.answer();
            Ok(Some(v))
        }
        Reply::Refused(status, v) => {
            gone.answer();
            // a limit (429) or an unavailable world (5xx): wait before the loop asks again (map50g:
            // a world gone at 20:43:37 drew 26 rate-limited re-reads from the wake loop
            // within six seconds)
            if status == 429 || status >= 500 {
                std::thread::sleep(REFUSED_BACKOFF);
            }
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

/// How the budget marker reads in an episode's output tail (init escapes agent bytes to ASCII
/// before the reply).
fn tail_has_budget(tail: &str) -> bool {
    let t = tail.to_ascii_lowercase();
    BUDGET_MARKERS.iter().any(|m| t.contains(m))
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
                    let _ = read(&self.edge, &mut self.gone, &wait_cmd("open,closed", 25))
                        .map_err(|_| "world gone")?;
                }
            }
        }
    }

    /// Wait for episode `n` to end. Between short waits, ask the world: once it is closed the game
    /// is over, so ask init to cancel the episode (a neutral end) instead of leaving the client
    /// to fail on the closed world and the gateway's stopped admission (mapw12: nanocodex
    /// exited 1 after the close and failed the run).
    fn await_or_cancel_at_close(&mut self, n: u32, limit: Duration) -> Result<CtrlReply, String> {
        let deadline = Instant::now() + limit;
        let mut cancelled = false;
        loop {
            match self.control.await_episode(n, CLOSE_POLL) {
                Err(e) if e.contains("no end within") && Instant::now() < deadline => {
                    if !cancelled && self.world_closed() {
                        cancelled = true;
                        match self.control.call(&Request::Cancel { episode: n }) {
                            Ok(_) => {}
                            Err(e) => return Err(format!("episode {n}: cancel at the close: {e}")),
                        }
                    }
                }
                other => return other,
            }
        }
    }

    /// Whether the world reports itself closed (one view; anything else is "not known closed").
    fn world_closed(&self) -> bool {
        matches!(self.edge.call(&Cmd::View), Reply::Ok(v) if state(&v) == "closed")
    }

    /// Run one episode through init: start it, wait for its end, relay the result. Returns how the
    /// episode ended.
    fn episode(&mut self, n: u32, view: &Value, rules: &Value, woke: &[String]) -> End {
        let prompt = if self.cfg.needs_prompt() {
            let kind = if n == 1 { Kind::First } else { Kind::Continue(woke) };
            prompt::build(kind, &self.cfg.agent, rules, view)
        } else {
            String::new()
        };
        // Cap the prompt by its escaped size so the encoded frame always fits.
        let prompt = cap_prompt(&prompt);
        let start = Request::StartEpisode {
            launch: self.cfg.launch().into(),
            episode: n,
            prompt,
            woke: woke.to_vec(),
        };
        match self.control.call(&start) {
            Ok(CtrlReply::Started { .. }) => {}
            Ok(CtrlReply::Refused { why }) => {
                return End::Control(format!("episode {n} refused: {why}"))
            }
            Ok(other) => return End::Control(format!("episode {n}: unexpected {other:?}")),
            Err(e) => return End::Control(e),
        }
        let limit = self.cfg.episode_timeout + Duration::from_secs(30);
        let (end, why, moves) = match self.await_or_cancel_at_close(n, limit) {
            Ok(CtrlReply::State { state, output_tail, exit_code, signal, .. }) => {
                let budget = tail_has_budget(&output_tail);
                let end = match state {
                    _ if budget => End::Budget,
                    EpisodeState::ProofFailed => End::Control(format!("episode {n}: proof failed")),
                    _ => End::Other,
                };
                let why = format!("{state:?} exit {exit_code:?} signal {signal:?}");
                (end, why, 0)
            }
            Ok(other) => return End::Control(format!("episode {n}: unexpected {other:?}")),
            Err(e) => return End::Control(e),
        };
        if let End::Control(c) = &end {
            return End::Control(c.clone());
        }
        // Relay the runner's own judgment; init records it as Fact::Runner. A refusal here is not
        // fatal, a closed channel is: init ended the run (a client that made no connection in its
        // first episode, a facts overflow), and no further episode could start.
        match self.control.call(&Request::EpisodeResult { episode: n, why, moves }) {
            Err(e) => End::Control(e),
            Ok(_) => end,
        }
    }

    fn episodes(&mut self, rules: &Value) -> (Stop, u32) {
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
            if let Some(stop) = self.episode(n, &view, rules, &woke).stop() {
                return (stop, n);
            }
            if n >= self.cfg.episodes {
                break;
            }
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

/// Cap a prompt so its JSON-escaped form fits the control frame's prompt bound.
/// Cap a prompt by its **JSON-escaped** size (`docs/RUST_GUEST.md` §2): the view it carries is JSON
/// already and the rules string is unbounded, so quotes and backslashes can double on framing; a
/// raw-byte cap would let a 32 KiB prompt encode past [`frame::MAX_REQUEST`] and end the run.
fn cap_prompt(p: &str) -> String {
    let mut cut = p.len();
    loop {
        while !p.is_char_boundary(cut) {
            cut -= 1;
        }
        let s = &p[..cut];
        let escaped = serde_json::to_string(s).expect("a str always serialises").len();
        if escaped <= frame::MAX_PROMPT || cut == 0 {
            return s.to_string();
        }
        // shrink in proportion to the overshoot, always by at least one byte
        cut = (cut * frame::MAX_PROMPT / escaped).min(cut - 1);
    }
}

pub fn run() -> i32 {
    if let Err(e) = crate::sys::self_harden() {
        // Never run the loop unconfined: say why and stop. init's handshake would reject an
        // unfiltered runner anyway.
        return Stop::Failed(format!("self-harden: {e}")).finish(0);
    }
    let cfg = match Config::from_env(|k| std::env::var(k).ok()) {
        Ok(c) => c,
        Err(e) => return Stop::Failed(format!("bad runner settings: {e}")).finish(0),
    };
    let control = match Control::connect() {
        Ok(c) => c,
        Err(e) => return Stop::Failed(format!("control: {e}")).finish(0),
    };
    let edge = match Edge::from_env() {
        Ok(e) => e,
        Err(e) => return Stop::Failed(e).finish(0),
    };
    let gone = Gone::new(5, Duration::from_secs(20), Duration::from_secs(120));
    let mut r = Runner { cfg, edge, control, gone };
    println!(
        "{}",
        json!({"runner": "waiting", "client": r.cfg.client, "episodes": r.cfg.episodes})
    );
    // `wait_open` ends only when the world closed first or is gone: both clean.
    let (stop, n) = match r.wait_open() {
        Err(why) => (Stop::Clean(why), 0),
        Ok(()) => {
            let rules = loop {
                match read(&r.edge, &mut r.gone, &Cmd::Rules) {
                    Err(()) => break None,
                    Ok(Some(v)) => break Some(v),
                    Ok(None) => continue,
                }
            };
            match rules {
                None => (clean("world gone"), 0),
                Some(rules) => r.episodes(&rules),
            }
        }
    };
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
    fn config_and_launch_mapping() {
        let c = cfg(&[("OPENSWARM_AGENT", "local/agent-2")]).unwrap();
        assert_eq!((c.agent.as_str(), c.client.as_str(), c.episodes), ("agent-2", "scripted", 12));
        assert_eq!(c.launch(), "scripted");
        assert!(!c.needs_prompt());
        assert_eq!(
            cfg(&[("OPENSWARM_AGENT", "a"), ("OPENSWARM_POLICY", "hostile")]).unwrap().launch(),
            "hostile"
        );
        let nano = cfg(&[("OPENSWARM_AGENT", "a"), ("OPENSWARM_CLIENT", "nanocodex")]).unwrap();
        assert_eq!(nano.launch(), "nanocodex");
        assert!(nano.needs_prompt());
        assert_eq!(
            cfg(&[("OPENSWARM_AGENT", "a"), ("OPENSWARM_CLIENT", "command")]).unwrap().launch(),
            "command"
        );
        assert_eq!(
            cfg(&[("OPENSWARM_AGENT", "a"), ("OPENSWARM_CLIENT", "pirate")]).unwrap_err(),
            "unknown client \"pirate\""
        );
        assert_eq!(cfg(&[]).unwrap_err(), "no OPENSWARM_AGENT");
    }

    #[test]
    fn budget_marker_and_prompt_cap() {
        assert!(tail_has_budget("error: 429 Budget Exhausted"));
        assert!(tail_has_budget("budget_exhausted"));
        assert!(!tail_has_budget("all good"));
        assert_eq!(cap_prompt("short").len(), 5);
        assert!(cap_prompt(&"x".repeat(frame::MAX_PROMPT + 10)).len() <= frame::MAX_PROMPT);
        // the bound is on the escaped form: quotes and backslashes double under JSON
        for hostile in [
            "\"".repeat(frame::MAX_PROMPT),
            "\\".repeat(frame::MAX_PROMPT),
            "é\"".repeat(frame::MAX_PROMPT),
        ] {
            let capped = cap_prompt(&hostile);
            let escaped = serde_json::to_string(&capped).unwrap().len();
            assert!(escaped <= frame::MAX_PROMPT, "{escaped} escaped bytes");
            assert!(!capped.is_empty(), "something is kept");
            let req = Request::StartEpisode {
                launch: "nanocodex".into(),
                episode: 1,
                prompt: capped,
                woke: vec!["mine".into(); frame::MAX_WOKE],
            };
            assert!(
                serde_json::to_vec(&req).unwrap().len() + 4 <= frame::MAX_REQUEST,
                "the whole request frames"
            );
        }
    }

    /// A runner on one end of a socket pair, and a fake init on the other that answers each
    /// request with the next of `replies` and then closes the channel.
    fn runner_against(replies: Vec<CtrlReply>) -> (Runner, std::thread::JoinHandle<Vec<Request>>) {
        let (ours, theirs) = std::os::unix::net::UnixStream::pair().unwrap();
        let init = std::thread::spawn(move || {
            let mut conn = theirs;
            let mut seen = vec![];
            for reply in replies {
                let Ok(Some(b)) = frame::read_frame(&mut conn, frame::MAX_REQUEST) else { break };
                seen.push(frame::parse_request(&b).unwrap());
                let bytes = serde_json::to_vec(&reply).unwrap();
                frame::write_frame(&mut conn, &bytes, frame::MAX_REPLY).unwrap();
            }
            seen
        });
        let cfg = cfg(&[("OPENSWARM_AGENT", "a"), ("OPENSWARM_CLIENT", "nanocodex")]).unwrap();
        let r = Runner {
            cfg,
            edge: Edge {
                addr: "127.0.0.1:9".parse().unwrap(),
                cursor_file: "/nonexistent/cursor".into(),
            },
            control: Control::from_stream(ours).unwrap(),
            gone: Gone::new(5, Duration::from_secs(20), Duration::from_secs(120)),
        };
        (r, init)
    }

    /// An edge that refuses every connection with 429: the wake loop's reads are paced by the
    /// edge's retry-after, not a tight loop.
    #[test]
    fn a_refused_read_waits_out_the_retry_after() {
        for status in ["429 Too Many Requests", "502 Bad Gateway"] {
            refused_read_is_paced(status);
        }
    }

    fn refused_read_is_paced(status_line: &'static str) {
        use std::io::{Read as _, Write as _};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let served = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
        let count = served.clone();
        std::thread::spawn(move || {
            for c in l.incoming() {
                let Ok(mut c) = c else { continue };
                count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let _ = c.read(&mut [0u8; 1024]);
                let body = r#"{"error":"too many connections"}"#;
                let _ = c.write_all(
                    format!(
                        "HTTP/1.1 {status_line}\r\ncontent-type: application/json\r\n\
                         retry-after: 1\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                );
            }
        });
        let edge = Edge { addr, cursor_file: "/nonexistent/cursor".into() };
        let mut gone = Gone::new(5, Duration::from_secs(20), Duration::from_secs(120));
        let t0 = Instant::now();
        while t0.elapsed() < Duration::from_millis(1500) {
            assert!(matches!(read(&edge, &mut gone, &wait_cmd(WAKE_TOPICS, 25)), Ok(Some(_))));
        }
        let n = served.load(std::sync::atomic::Ordering::SeqCst);
        assert!(n <= 2, "{status_line}: {n} connections in 1.5 s: the refused read did not wait");
    }

    #[test]
    fn a_client_init_could_not_start_fails_the_runner() {
        let why = "client missing: no launch-manifest row \"nanocodex\"";
        let (mut r, init) = runner_against(vec![CtrlReply::Refused { why: why.into() }]);
        let end = r.episode(1, &json!({"state": "open"}), &json!({}), &[]);
        assert_eq!(end, End::Control(format!("episode 1 refused: {why}")));
        let stop = end.stop().unwrap();
        assert_eq!(stop, Stop::Failed(format!("episode 1 refused: {why}")));
        assert_eq!(stop.code(), Stop::FAILED);
        assert_eq!(stop.line(0)["failed"], true);
        assert!(matches!(&init.join().unwrap()[..], [Request::StartEpisode { episode: 1, .. }]));
    }

    #[test]
    fn a_slow_but_accepted_start_is_waited_for() {
        let (ours, theirs) = std::os::unix::net::UnixStream::pair().unwrap();
        let init = std::thread::spawn(move || {
            let mut conn = theirs;
            let b = frame::read_frame(&mut conn, frame::MAX_REQUEST).unwrap().unwrap();
            assert!(matches!(frame::parse_request(&b).unwrap(), Request::StartEpisode { .. }));
            // past the usual read timeout, within the ready and exec limits
            std::thread::sleep(frame::IO_TIMEOUT + Duration::from_millis(700));
            let bytes = serde_json::to_vec(&CtrlReply::Started { episode: 1 }).unwrap();
            frame::write_frame(&mut conn, &bytes, frame::MAX_REPLY).unwrap();
            conn
        });
        let mut c = Control::from_stream(ours).unwrap();
        let start = Request::StartEpisode {
            launch: "nanocodex".into(),
            episode: 1,
            prompt: String::new(),
            woke: vec![],
        };
        assert_eq!(c.call(&start), Ok(CtrlReply::Started { episode: 1 }));
        let _conn = init.join().unwrap();
        // other requests keep the usual bound
        let t = Instant::now();
        assert!(c.call(&Request::Status { episode: 1 }).unwrap_err().starts_with("control read"));
        assert!(t.elapsed() < crate::control::START_TIMEOUT, "{:?}", t.elapsed());
    }

    #[test]
    fn init_closing_control_after_the_first_episode_fails_the_runner() {
        // init judged the episode (no connection) and closed the channel after `status`
        let (mut r, init) = runner_against(vec![
            CtrlReply::Started { episode: 1 },
            CtrlReply::State {
                episode: 1,
                state: EpisodeState::Exited,
                exit_code: Some(0),
                signal: None,
                output_tail: String::new(),
                truncated: false,
            },
        ]);
        let end = r.episode(1, &json!({"state": "open"}), &json!({}), &[]);
        let Some(Stop::Failed(why)) = end.stop() else { panic!("a closed channel is a failure") };
        assert!(why.starts_with("control"), "{why}");
        init.join().unwrap();
    }

    /// The world closes while an episode runs: the runner sees it between waits and asks init to
    /// cancel the episode, which then ends Cancelled (a neutral end) instead of failing on the
    /// closed world (mapw12).
    #[test]
    fn a_running_episode_is_cancelled_when_the_world_closes() {
        use std::io::{Read as _, Write as _};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        std::thread::spawn(move || {
            for c in l.incoming() {
                let Ok(mut c) = c else { continue };
                let _ = c.read(&mut [0u8; 1024]);
                let body = r#"{"state":"closed"}"#;
                let _ = c.write_all(
                    format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\
                             connection: close\r\n\r\n{body}", body.len()).as_bytes(),
                );
            }
        });
        let (ours, theirs) = std::os::unix::net::UnixStream::pair().unwrap();
        let init = std::thread::spawn(move || {
            let mut conn = theirs;
            let mut cancelled = false;
            let mut seen = vec![];
            while let Ok(Some(b)) = frame::read_frame(&mut conn, frame::MAX_REQUEST) {
                let req = frame::parse_request(&b).unwrap();
                let reply = match &req {
                    Request::StartEpisode { episode, .. } => {
                        CtrlReply::Started { episode: *episode }
                    }
                    Request::Cancel { episode } => {
                        cancelled = true;
                        CtrlReply::Cancelled { episode: *episode }
                    }
                    Request::Status { episode } => CtrlReply::State {
                        episode: *episode,
                        state: if cancelled {
                            EpisodeState::Cancelled
                        } else {
                            EpisodeState::Running
                        },
                        exit_code: None,
                        signal: cancelled.then_some(15),
                        output_tail: String::new(),
                        truncated: false,
                    },
                    _ => CtrlReply::Recorded { episode: 1 },
                };
                seen.push(req);
                let bytes = serde_json::to_vec(&reply).unwrap();
                if frame::write_frame(&mut conn, &bytes, frame::MAX_REPLY).is_err() {
                    break;
                }
            }
            seen
        });
        let cfg = cfg(&[("OPENSWARM_AGENT", "a"), ("OPENSWARM_CLIENT", "nanocodex")]).unwrap();
        let mut r = Runner {
            cfg,
            edge: Edge { addr, cursor_file: "/nonexistent/cursor".into() },
            control: Control::from_stream(ours).unwrap(),
            gone: Gone::new(5, Duration::from_secs(20), Duration::from_secs(120)),
        };
        let t0 = Instant::now();
        let reply = r.await_or_cancel_at_close(1, Duration::from_secs(60)).unwrap();
        assert!(
            matches!(reply, CtrlReply::State { state: EpisodeState::Cancelled, .. }),
            "{reply:?}"
        );
        assert!(
            t0.elapsed() < Duration::from_secs(10),
            "cancelled at the close, not at the episode limit"
        );
        drop(r);
        let seen = init.join().unwrap();
        assert!(seen.iter().any(|q| matches!(q, Request::Cancel { episode: 1 })));
    }

    #[test]
    fn only_the_four_ends_are_clean() {
        assert_eq!(End::Other.stop(), None, "the loop goes on");
        assert_eq!(End::Budget.stop(), Some(clean("budget spent")));
        for why in ["episodes spent", "closed", "budget spent", "world gone"] {
            assert_eq!(clean(why).code(), 0);
            assert_eq!(clean(why).line(3), json!({"done": true, "why": why, "episodes": 3}));
        }
        assert_eq!(Stop::Failed("control: refused".into()).code(), 1);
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
