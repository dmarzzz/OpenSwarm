//! Normalizing merged record lines into `openswarm.events/1` events (SPEC §5).
//!
//! | file | line | event | `via` |
//! |---|---|---|---|
//! | `plan.json` or synthesized | | `run.plan` | `lifecycle` |
//! | `public/lifecycle.jsonl` (native, N1) | an agent's `state` change | `vm.state starting / stopped / failed` (with `why`) | `lifecycle` |
//! | | an agent's `fact` | as the same fact in `facts.jsonl` below (a `log` fact without its text maps to nothing) | `facts-socket` |
//! | | a world guest's `state` change | `svc.state {svc: world or replay, state: up / exited / failed}` | `lifecycle` |
//! | `services.jsonl` | `{svc, state, code?}` | `svc.state` | `lifecycle` |
//! | `facts.jsonl` | `probe` | `probe {name, ok, detail?}` | `facts-socket` |
//! | | `probe` named `clock` (the orchestrator's, G1) | `probe`, labelled host | `lifecycle` |
//! | | `timing` boot / ready / runner-start / runner-exit | `vm.state` booted / `vm.state ready` (one per VM, the host's ms, `guestMs`) / `vm.state running` + `agent.episode {n: 1, started}` / `agent.episode {n: 1, ended}` | `facts-socket` |
//! | | `done` / `survivors` | `agent.done {why}` / `agent.survivors {n}` | `facts-socket` |
//! | | `host` (a line the host wrote about the guest) | `agent.log {text}`, labelled host | `lifecycle` |
//! | | `episode` (P4) | none itself: every episode's facts join the runner-exit `ended` episode as `exit`, `signal`, `episodes`, `durationMs`, `cpuUs`, `memoryPeakBytes`, `oomKills`, `why` | |
//! | | `prototype-episode` | `agent.episode.result`: one result per launch; totals join the runner-exit `ended` episode without per-episode cgroup claims | `facts-socket` |
//! | | `log` | `agent.log {text}` (not in SPEC §5.3; clients ignore it) | `facts-socket` |
//! | `timings.jsonl` | host starting or start (one per VM), ready, stopped | `vm.state starting` (once), none (its ms rides on the guest's ready), `vm.state stopped` | `timings:host` |
//! | `probes.jsonl` | `agent: "host"` | `probe {name, ok, detail?, svc: "host"}` | `lifecycle` |
//! | `inputs.jsonl` | `act` | `world.act {n, verb, ok?, why?, preview}`; `src.req` from the input's `req` | `inputs` |
//! | `public/world/actions.jsonl` (native, N3) | `act` without its body | `world.act {n, verb}`, no preview (LIVE_API §11) | `inputs` |
//! | `events.jsonl` | `task.post` open, msg, round, other | `world.open`, `world.msg`, `world.round`, `world.post` | `events` |
//! | | `score` | `world.score`, internal: folded into `world.standings`, never streamed | `events` |
//! | `stats.jsonl` | | `world.stats` | `events` |
//! | `calls.jsonl` (P5) | `dispatched` | `model.call {phase: dispatched}` | `spend` |
//! | `public/calls.jsonl` (native, N4) | `phase: settled` or `refused` | as the `spend.jsonl` line below | `spend` |
//! | `spend.jsonl` | basis `refused` / any other | `model.call {phase: refused}` / `{phase: settled}` | `spend` |
//! | `replay.json` appearing | | `run.replay`, internal: becomes `run.phase replay` | `collector` |
//! | `access.jsonl` | any path but the model routes (`/v1/...`) | `edge.request {method, path, status, ms}` | `access` |
//! | `final.json` | | `world.closed` | `events` |
//! | `manifest.json` + `replay.json` | `stops`, `hostStops`, outcome | `vm.state stopped` and `svc.state exited` not already said, then `run.sealed` | `timings:host`, `lifecycle` |
//! | `public/seal.json` (native, N2) | outcome, `verdict {match, by: witness}` | `run.sealed` (the verdict `by` the Witness) | `lifecycle` |
//!
//! Skipped as duplicates: the guest lines of `timings.jsonl` (the host's copies of the guest
//! timing facts), `probes.jsonl`'s guest probes (the same as the facts'), the `ready` fact (the
//! same as the `ready` timing fact), and the `open` input (the world's open event says it).
//!
//! Every agent name is `agent-N` (a `local/` namespace is stripped, also from a request id in the
//! old `local/agent-N-K` spelling; the canonical spelling is `agent-N-K`, SPEC §3.2), and `slot`
//! is the plan's. `src` carries the source's own numbers unchanged: the world's `n` and `seq`, an
//! input's `seq`, the edge's `req`, the gateway's `call`, a lifecycle receipt's `seq` as
//! `sequence`. Every event also names its record as `src.file` (relative to the run directory),
//! and one whose source has no number of its own for its line (see [`LINE_NUMBERS`]) carries
//! `src.line` (1-based, every physical line counted; 1 for a whole document), so every event
//! points at the record line it came from ([`locate`]). Free text is scrubbed of
//! paths and addresses and capped at 256 bytes, an action preview at 96. Nothing else of a line is
//! copied: no request body, socket, path or key.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::{
    event::{self, agent_name, cap, Event, Via, PREVIEW_CAP},
    fold,
    merge::Line,
    plan::{self, Plan},
    source::{Layout, Source},
};

/// The normalizer's state: slots, action counts and the world's open time. Serializes for
/// restarts.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Normalizer {
    slots: BTreeMap<String, u64>,
    acts: BTreeMap<String, u64>,
    open_t: Option<i64>,
    stopped: std::collections::BTreeSet<String>,
    svc_ended: std::collections::BTreeSet<String>,
    services_seen: bool,
    starting: std::collections::BTreeSet<String>,
    ready: std::collections::BTreeSet<String>,
    host_ready_ms: BTreeMap<String, i64>,
    /// P4's episode facts per agent, until the runner's exit ends the episode. A state saved
    /// before this field (the old `p4` map) is ignored on restart: an episode pending then ends
    /// without its details rather than with wrong ones.
    #[serde(default)]
    dev: BTreeMap<String, DevEpisodes>,
    #[serde(default)]
    prototype: BTreeMap<String, PrototypeEpisodes>,
    /// The last lifecycle state seen per participant (native, N1), so a repeated state line (a
    /// fact under an unchanged state) says nothing about the state.
    #[serde(default)]
    native_state: BTreeMap<String, String>,
    #[serde(skip)]
    extra: Vec<Event>,
    /// Lines that mapped to no event, per file (duplicates and unknown kinds).
    pub skipped: BTreeMap<Source, u64>,
}

/// Docker's runner can execute several episodes. Keep their totals across collector restarts,
/// separately from P4's single dev episode, without inventing per-episode resource measurements.
#[derive(Debug, Default, Serialize, Deserialize)]
struct PrototypeEpisodes {
    count: u64,
    ms: u64,
    stdout_bytes: u64,
    stderr_bytes: u64,
    truncated: bool,
    exit: Option<i64>,
    signal: Option<i64>,
    agent_procs: Option<u64>,
}

impl PrototypeEpisodes {
    fn observe(&mut self, v: &Value) {
        self.count = self.count.saturating_add(1);
        self.ms = self.ms.saturating_add(v["ms"].as_u64().unwrap_or(0));
        self.stdout_bytes =
            self.stdout_bytes.saturating_add(v["stdout_bytes"].as_u64().unwrap_or(0));
        self.stderr_bytes =
            self.stderr_bytes.saturating_add(v["stderr_bytes"].as_u64().unwrap_or(0));
        self.truncated |= v["truncated"].as_bool().unwrap_or(false);
        // An absent exit on a later signalled episode must clear an earlier successful exit.
        self.exit = v["exit_code"].as_i64();
        self.signal = v["signal"].as_i64();
        self.agent_procs = v["agent_procs"].as_u64();
    }

    fn finish(self, e: Event) -> Event {
        e.with("scope", "runner")
            .with("episodes", self.count)
            .with("ms", self.ms)
            .with("stdoutBytes", self.stdout_bytes)
            .with("stderrBytes", self.stderr_bytes)
            .with("truncated", self.truncated)
            .with_opt("exit", self.exit)
            .with_opt("signal", self.signal)
            .with_opt("agentProcs", self.agent_procs)
            .with("resourceScope", "container")
    }
}

/// P4's runner can launch the client several times (`episode` facts n = 1, 2, ...) before the
/// runner exits. The one `agent.episode ended` carries all of them: the last episode's exit, the
/// summed client time and CPU, and the highest cgroup memory peak. The runner-exit's own `ms`
/// (the runner's wall time) is kept; the episodes' time is `durationMs`.
#[derive(Debug, Default, Serialize, Deserialize)]
struct DevEpisodes {
    count: u64,
    ms: u64,
    cpu_us: Option<u64>,
    peak_bytes: Option<u64>,
    oom_kills: Option<u64>,
    exit: Option<i64>,
    signal: Option<i64>,
    why: Option<String>,
}

impl DevEpisodes {
    fn observe(&mut self, v: &Value) {
        let sum = |acc: Option<u64>, x: Option<u64>| match (acc, x) {
            (Some(a), Some(b)) => Some(a.saturating_add(b)),
            (a, b) => a.or(b),
        };
        self.count = self.count.saturating_add(1);
        self.ms = self.ms.saturating_add(v["ms"].as_u64().unwrap_or(0));
        // the guest reports CPU time in microseconds (`cpu_usec`): no conversion
        self.cpu_us = sum(self.cpu_us, v["cpu_usec"].as_u64());
        self.peak_bytes = match (self.peak_bytes, v["peak_mem_bytes"].as_u64()) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        };
        self.oom_kills = sum(self.oom_kills, v["oom_kills"].as_u64());
        // the latest episode decides: a signalled last episode has no exit code, whatever came
        // before it
        self.exit = v["exit_code"].as_i64();
        self.signal = v["signal"].as_i64();
        if let Some(w) = v["why"].as_str() {
            self.why = Some(event::text(w));
        }
    }

    fn finish(self, e: Event) -> Event {
        e.with("exit", self.exit)
            .with_opt("signal", self.signal)
            .with("episodes", self.count)
            .with("durationMs", self.ms)
            .with_opt("cpuUs", self.cpu_us)
            .with_opt("memoryPeakBytes", self.peak_bytes)
            .with_opt("oomKills", self.oom_kills)
            .with_opt("why", self.why)
    }
}

impl Normalizer {
    /// `run.plan`, and the slots it assigns.
    pub fn plan(&mut self, p: &Plan, t: i64) -> Event {
        self.slots = p.slots().into_iter().collect();
        let mut e = Event::new("run.plan", t, Via::Lifecycle);
        e.data = plan::fields(p);
        event::scrub_event(&mut e);
        e
    }

    /// The events one line maps to (none, one, or for the seal two).
    pub fn line(&mut self, l: &Line) -> Vec<Event> {
        if l.src == Source::Manifest {
            let mut out = self.seal(l);
            out.iter_mut().for_each(event::scrub_event);
            return out;
        }
        let out = match l.src {
            Source::Lifecycle => self.lifecycle(l),
            Source::Services => self.service(l),
            Source::Facts => self.fact(l),
            Source::Timings => self.timing(l),
            Source::Probes => self.host_probe(l),
            Source::Inputs => self.input(l),
            Source::Events => self.world(l),
            Source::State => Some(state_line(l)),
            Source::Stats => Some(stats(l)),
            Source::Calls => self.call(l),
            Source::Spend => self.spend(l),
            Source::Access => self.access(l),
            Source::Final => Some(closed(l)),
            Source::Replay => Some(Event::new("run.replay", l.t, Via::Collector)),
            Source::Manifest => None,
        };
        match out {
            Some(e) => {
                let mut v = vec![e];
                v.append(&mut self.extra);
                // a state line goes to the fold whole, and the fold scrubs what it streams
                v.iter_mut().filter(|e| e.kind != fold::STATE_LINE).for_each(event::scrub_event);
                v
            }
            None => {
                *self.skipped.entry(l.src).or_default() += 1;
                Vec::new()
            }
        }
    }

    /// The plan's slot for `agent`.
    pub fn slot(&self, agent: &str) -> Option<u64> {
        self.slots.get(agent).copied()
    }

    fn agent(&self, e: &mut Event, raw: Option<&str>) {
        if let Some(a) = raw.and_then(agent_name) {
            e.slot = self.slots.get(&a).copied();
            e.agent = Some(a);
        }
    }

    /// The seal: until P2 and P3 say so themselves, `vm.state stopped` for every sandbox the
    /// manifest's `stops` proved stopped and `svc.state exited` for every `hostStops` entry, each
    /// only when no timings or services line already said it; then `run.sealed`.
    fn seal(&mut self, l: &Line) -> Vec<Event> {
        let m = &l.v["manifest"];
        let mut out = Vec::new();
        for s in m["stops"].as_array().map(Vec::as_slice).unwrap_or_default() {
            let sandbox = s["sandbox"].as_str().unwrap_or_default();
            let parts: Vec<&str> = sandbox.rsplitn(3, '-').collect();
            if parts.len() < 2 || parts[1] != "agent" {
                continue;
            }
            let agent = format!("agent-{}", parts[0]);
            if self.stopped.insert(agent.clone()) {
                let mut e = Event::new("vm.state", l.t, Via::TimingsHost).with("state", "stopped");
                e.from_seal = true;
                self.agent(&mut e, Some(&agent));
                out.push(e);
            }
        }
        // P3's services.jsonl, when the run has one, is the only source of service states
        let host_stops = if self.services_seen {
            &[][..]
        } else {
            m["hostStops"].as_array().map(Vec::as_slice).unwrap_or_default()
        };
        for h in host_stops {
            let Some((svc, rest)) = h.as_str().and_then(|h| h.split_once(':')) else { continue };
            let svc = svc.trim();
            if !self.svc_ended.insert(svc.to_string()) {
                continue;
            }
            let code = rest
                .split_once("exit status:")
                .and_then(|(_, c)| c.trim().trim_end_matches(')').trim().parse::<i64>().ok());
            let signal = rest
                .split_once("signal:")
                .map(|(_, sig)| sig.trim().trim_end_matches(')').trim().to_string());
            let mut e = Event::new("svc.state", l.t, Via::Lifecycle)
                .with("svc", cap(svc, 64))
                .with("state", "exited")
                .with_opt("code", code)
                .with_opt("signal", signal.map(|x| cap(&x, 32)));
            e.from_seal = true;
            out.push(e);
        }
        out.push(sealed(l));
        out
    }

    /// One line of a native run's `public/lifecycle.jsonl` (N1): a root receipt without guest text.
    /// An agent's state change is a `vm.state` (`starting`, `stopped`, `failed`; `registered`,
    /// `running` and `stopping` say nothing a fact does not say better), its fact maps as the same
    /// fact of `facts.jsonl` would, and a world guest's state change is a `svc.state` of `world`
    /// or `replay`. A line that changes no state and carries no fact maps to nothing.
    fn lifecycle(&mut self, l: &Line) -> Option<Event> {
        let v = &l.v;
        let role = v["role"].as_str()?;
        let participant = v["participant"].as_str().unwrap_or(role);
        let state = v["state"].as_str().unwrap_or_default();
        let changed = self.native_state.get(participant).map(String::as_str) != Some(state);
        self.native_state.insert(participant.to_string(), state.to_string());
        let failure = v["failure"].as_str().map(|f| cap(f, 64));
        match role {
            "agent" => {
                let agent = agent_name(participant)?;
                let mut out: Option<Event> = None;
                if changed {
                    let kind = match state {
                        "starting" => Some("starting"),
                        "stopped" => Some("stopped"),
                        "failed" => Some("failed"),
                        _ => None,
                    };
                    if let Some(k) = kind {
                        if k == "stopped" {
                            self.stopped.insert(agent.clone());
                        }
                        let mut e = Event::new("vm.state", l.t, Via::Lifecycle)
                            .with("state", k)
                            .with_opt("why", failure.filter(|_| k == "failed"));
                        self.agent(&mut e, Some(&agent));
                        out = Some(e);
                    }
                }
                if let Some(f) = v["fact"].as_object() {
                    let mut fv = Value::Object(f.clone());
                    fv["agent"] = Value::from(agent.as_str());
                    let fl = Line {
                        src: Source::Facts,
                        idx: l.idx,
                        pos: l.pos,
                        v: fv,
                        t: l.t,
                        how: l.how,
                    };
                    if let Some(e) = self.fact(&fl) {
                        match out.take() {
                            Some(first) => {
                                out = Some(first);
                                self.extra.insert(0, e);
                            }
                            None => out = Some(e),
                        }
                    }
                }
                out
            }
            "live_world" | "replay_world" => {
                if !changed {
                    return None;
                }
                let svc = if role == "live_world" { "world" } else { "replay" };
                let state = match state {
                    "running" => "up",
                    "stopped" => "exited",
                    "failed" => "failed",
                    _ => return None,
                };
                if matches!(state, "exited" | "failed") {
                    self.svc_ended.insert(svc.to_string());
                }
                Some(
                    Event::new("svc.state", l.t, Via::Lifecycle)
                        .with("svc", svc)
                        .with("state", state)
                        .with_opt("why", failure.filter(|_| state == "failed")),
                )
            }
            _ => None,
        }
    }

    fn service(&mut self, l: &Line) -> Option<Event> {
        let v = &l.v;
        self.services_seen = true;
        if matches!(v["state"].as_str(), Some("exited" | "failed")) &&
            let Some(svc) = v["svc"].as_str()
        {
            self.svc_ended.insert(svc.to_string());
        }
        Some(
            Event::new("svc.state", l.t, Via::Lifecycle)
                .with("svc", cap(v["svc"].as_str()?, 64))
                .with("state", cap(v["state"].as_str()?, 32))
                .with_opt("code", v["code"].as_i64()),
        )
    }

    fn fact(&mut self, l: &Line) -> Option<Event> {
        let v = &l.v;
        let mut e = match v["k"].as_str()? {
            "probe" if v["name"] == "clock" => {
                let mut e = probe(v, l.t, Via::Lifecycle);
                self.agent(&mut e, v["agent"].as_str());
                return Some(e);
            }
            "probe" => probe(v, l.t, Via::FactsSocket),
            // the runner starting is the VM running and the agent's one dev episode starting
            "timing" if v["phase"] == "runner-start" => {
                let mut ep = Event::new("agent.episode", l.t, Via::FactsSocket)
                    .with("n", 1)
                    .with("state", "started")
                    .with_opt("ms", v["ms"].as_i64());
                self.clocks(&mut ep, v);
                self.agent(&mut ep, v["agent"].as_str());
                self.extra.push(ep);
                Event::new("vm.state", l.t, Via::FactsSocket)
                    .with("state", "running")
                    .with("phase", "runner-start")
                    .with_opt("ms", v["ms"].as_i64())
            }
            // the runner's exit ends the episode; the P4 episode fact before it adds its details
            "timing" if v["phase"] == "runner-exit" => {
                let mut e = Event::new("agent.episode", l.t, Via::FactsSocket)
                    .with("n", 1)
                    .with("state", "ended")
                    .with_opt("ms", v["ms"].as_i64());
                let a = v["agent"].as_str().and_then(agent_name).unwrap_or_default();
                if let Some(episodes) = self.prototype.remove(&a) {
                    e = episodes.finish(e);
                }
                if let Some(episodes) = self.dev.remove(&a) {
                    e = episodes.finish(e);
                }
                e
            }
            "timing" if v["phase"] == "boot" => Event::new("vm.state", l.t, Via::FactsSocket)
                .with("state", "booted")
                .with("phase", "boot")
                .with_opt("ms", v["ms"].as_i64()),
            // one `ready` per VM: the guest's fact, carrying the host's ms (the host's ready timing
            // line is the same transition, read first at the same time and not streamed)
            "timing" if v["phase"] == "ready" => {
                let a = v["agent"].as_str().and_then(agent_name)?;
                if !self.ready.insert(a.clone()) {
                    return None;
                }
                Event::new("vm.state", l.t, Via::FactsSocket)
                    .with("state", "ready")
                    .with("phase", "ready")
                    .with_opt("ms", self.host_ready_ms.get(&a).copied())
                    .with_opt("guestMs", v["ms"].as_i64())
            }
            "timing" => return None,
            "done" => Event::new("agent.done", l.t, Via::FactsSocket)
                .with_opt("why", v["why"].as_str().map(event::text)),
            "survivors" => {
                Event::new("agent.survivors", l.t, Via::FactsSocket).with("n", v["n"].as_i64()?)
            }
            // the dev runner's own episode facts (P4: state "exited", exit code, memory) are not
            // further episodes: their exit, time, cpu, memory peak and why ride on the runner-exit
            // `ended` episode that follows them (see `DevEpisodes`)
            "episode" => {
                let a = v["agent"].as_str().and_then(agent_name)?;
                self.dev.entry(a).or_default().observe(v);
                return None;
            }
            "prototype-episode" => {
                let a = v["agent"].as_str().and_then(agent_name)?;
                self.prototype.entry(a).or_default().observe(v);
                // The stable runner start/end pair remains `agent.episode`; this additive kind
                // retains each launch's result and byte counts, including intermediate failures.
                Event::new("agent.episode.result", l.t, Via::FactsSocket)
                    .with_opt("n", v["n"].as_u64())
                    .with_opt("launch", v["launch"].as_str().map(event::text))
                    .with_opt("state", v["state"].as_str().map(|s| cap(s, 32)))
                    .with_opt("exit", v["exit_code"].as_i64())
                    .with_opt("signal", v["signal"].as_i64())
                    .with_opt("ms", v["ms"].as_u64())
                    .with_opt("stdoutBytes", v["stdout_bytes"].as_u64())
                    .with_opt("stderrBytes", v["stderr_bytes"].as_u64())
                    .with_opt("truncated", v["truncated"].as_bool())
                    .with_opt("agentProcs", v["agent_procs"].as_u64())
                    .with("resourceScope", "container")
            }
            "host" => {
                let mut e = Event::new("agent.log", l.t, Via::Lifecycle)
                    .with("text", event::text(v["line"].as_str().unwrap_or_default()));
                self.agent(&mut e, v["agent"].as_str());
                return Some(e);
            }
            // a native line keeps a log fact's byte count only: no text, no event
            "log" => Event::new("agent.log", l.t, Via::FactsSocket)
                .with("text", event::text(v["line"].as_str()?)),
            _ => return None,
        };
        self.clocks(&mut e, v);
        self.agent(&mut e, v["agent"].as_str());
        Some(e)
    }

    fn clocks(&self, e: &mut Event, v: &Value) {
        e.up = v["up"].as_i64();
        e.guest_t = v["guestT"].as_i64();
    }

    fn timing(&mut self, l: &Line) -> Option<Event> {
        let v = &l.v;
        if v["source"] != "host" {
            return None;
        }
        let agent = v["agent"].as_str().and_then(agent_name)?;
        let state = match v["phase"].as_str()? {
            // one `starting` per VM: P2's own line at the start, else the host `start` line
            // (written as the boot fact arrives, its ms the start's duration)
            "starting" | "start" => {
                if !self.starting.insert(agent) {
                    return None;
                }
                "starting"
            }
            // the guest's ready fact carries this ms; this line is not streamed itself
            "ready" => {
                if let Some(ms) = v["ms"].as_i64() {
                    self.host_ready_ms.insert(agent, ms);
                }
                return None;
            }
            "stopped" => {
                if !self.stopped.insert(agent) {
                    return None;
                }
                "stopped"
            }
            "failed" => "failed",
            _ => return None,
        };
        let mut e = Event::new("vm.state", l.t, Via::TimingsHost)
            .with("state", state)
            .with("phase", cap(v["phase"].as_str()?, 32))
            .with_opt("ms", v["ms"].as_i64())
            .with_opt("why", v["why"].as_str().map(event::text));
        self.agent(&mut e, v["agent"].as_str());
        Some(e)
    }

    fn host_probe(&self, l: &Line) -> Option<Event> {
        (l.v["agent"] == "host").then(|| probe(&l.v, l.t, Via::Lifecycle).with("svc", "host"))
    }

    fn input(&mut self, l: &Line) -> Option<Event> {
        let v = &l.v;
        if v["k"] == "open" {
            self.open_t.get_or_insert(l.t);
            return None;
        }
        if v["k"] != "act" {
            return None;
        }
        let agent = agent_name(v["agent"].as_str()?)?;
        let n = self.acts.entry(agent.clone()).or_default();
        *n += 1;
        // a native `actions.jsonl` line carries the verb as `a` and no body: no preview (LIVE_API
        // §11, native shows the verb and outcome only)
        let body = &v["body"];
        let verb = body["a"].as_str().or(v["a"].as_str()).unwrap_or("?");
        let mut e = Event::new("world.act", l.t, Via::Inputs)
            .with("n", *n)
            .with("verb", cap(verb, 32))
            .with_opt("ok", v["ok"].as_bool())
            .with_opt("why", v["why"].as_str().map(event::text))
            .with_opt("preview", body.is_object().then(|| preview(body)));
        e.g = self.open_t.map(|o| l.t - o);
        copy_src(&mut e, v, &["seq"]);
        if let Some(r) = v["req"].as_str().and_then(agent_name) {
            e.src.insert("req".into(), r.into());
        }
        self.agent(&mut e, Some(&agent));
        Some(e)
    }

    fn world(&self, l: &Line) -> Option<Event> {
        let v = &l.v;
        let d = &v["data"];
        let actor = v["actor"].as_str();
        let mut e = match v["kind"].as_str()? {
            "score" => Event::new("world.score", l.t, Via::Events)
                .with("score", d["value"].clone())
                .with("rank", d["rank"].clone()),
            "task.post" => match d["type"].as_str().unwrap_or_default() {
                "open" => {
                    let mut e = Event::new("world.open", l.t, Via::Events);
                    for k in ["task", "durationS", "budget", "channels", "params", "agents"] {
                        if !d[k].is_null() {
                            e = e.with(k, d[k].clone());
                        }
                    }
                    e
                }
                "msg" => Event::new("world.msg", l.t, Via::Events)
                    .with_opt("from", actor.and_then(agent_name))
                    .with("to", msg_to(d))
                    .with_opt("public", (d["channel"] == "public").then_some(true))
                    .with_opt("chars", d["chars"].as_i64()),
                "round" => Event::new("world.round", l.t, Via::Events)
                    .with_opt("n", d["round"].as_i64())
                    .with_opt("move", d["move"].as_str().map(event::text)),
                other => Event::new("world.post", l.t, Via::Events)
                    .with("type", cap(other, 32))
                    .with_opt("move", d["move"].as_str().map(event::text)),
            },
            other => Event::new("world.post", l.t, Via::Events).with("type", cap(other, 32)),
        };
        e.g = v["t"].as_i64();
        copy_src(&mut e, v, &["n", "seq"]);
        if let Some(a) = actor &&
            a.starts_with("agent-")
        {
            self.agent(&mut e, Some(a));
        }
        Some(e)
    }

    fn call(&self, l: &Line) -> Option<Event> {
        let v = &l.v;
        // a native `public/calls.jsonl` carries the settled and refused calls too (N4), each the
        // `spend.jsonl` line with its `phase`
        if matches!(v["phase"].as_str(), Some("settled" | "refused")) {
            return self.spend(l);
        }
        if v["phase"] != "dispatched" {
            return None;
        }
        let mut e = Event::new("model.call", l.t, Via::Spend)
            .with("phase", "dispatched")
            .with_opt("call", v["call"].as_u64())
            .with_opt("model", v["model"].as_str().map(|s| cap(s, 64)));
        src_req(&mut e, v);
        self.agent(&mut e, v["agent"].as_str());
        Some(e)
    }

    fn spend(&self, l: &Line) -> Option<Event> {
        let v = &l.v;
        let phase = if v["basis"] == "refused" { "refused" } else { "settled" };
        let model = v["model"].as_str().filter(|m| !m.is_empty()).map(|s| cap(s, 64));
        let mut e = Event::new("model.call", l.t, Via::Spend)
            .with("phase", phase)
            .with_opt("call", v["call"].as_u64())
            .with_opt("model", model)
            .with_opt("status", v["status"].as_i64())
            .with_opt("tokensIn", v["input_tokens"].as_i64())
            .with_opt("tokensOut", v["output_tokens"].as_i64())
            .with_opt("cached", v["cached_tokens"].as_i64())
            .with_opt("ms", v["ms"].as_i64());
        src_req(&mut e, v);
        self.agent(&mut e, v["agent"].as_str());
        Some(e)
    }

    fn access(&self, l: &Line) -> Option<Event> {
        let v = &l.v;
        let path = v["path"].as_str()?;
        let path = path.split('?').next().unwrap_or(path);
        if path.starts_with("/v1/") {
            return None;
        }
        let mut e = Event::new("edge.request", l.t, Via::Access)
            .with_opt("method", v["method"].as_str().map(|s| cap(s, 16)))
            .with("path", cap(path, 64))
            .with_opt("status", v["status"].as_i64())
            .with_opt("ms", v["ms"].as_i64());
        src_req(&mut e, v);
        self.agent(&mut e, v["agent"].as_str());
        Some(e)
    }
}

fn probe(v: &Value, t: i64, via: Via) -> Event {
    let ok = v["ok"].as_bool().unwrap_or(false);
    let e = Event::new("probe", t, via)
        .with("name", cap(v["name"].as_str().unwrap_or("?"), 64))
        .with("ok", ok);
    if ok {
        e
    } else {
        e.with_opt("detail", v["detail"].as_str().map(event::text))
    }
}

/// A world state record line, for the fold only ([`fold::STATE_LINE`], never streamed): its move
/// `n` as `src`, its kind, state (or why it was skipped) and digest as they are.
fn state_line(l: &Line) -> Event {
    let v = &l.v;
    let mut e = Event::new(fold::STATE_LINE, l.t, Via::Events);
    for k in ["kind", "state", "digest", "skipped"] {
        if let Some(x) = v.get(k) {
            e.data.insert(k.into(), x.clone());
        }
    }
    if let Some(n) = v["n"].as_u64() {
        e.src.insert("n".into(), n.into());
    }
    e.g = v["g"].as_i64();
    e
}

fn stats(l: &Line) -> Event {
    let v = &l.v;
    let mut e = Event::new("world.stats", l.t, Via::Events)
        .with_opt("state", v["state"].as_str().map(|s| cap(s, 16)));
    for (to, from) in [
        ("actS", "actionsPerS"),
        ("reqS", "requestsPerS"),
        ("actP95Ms", "actP95Ms"),
        ("lagP95Ms", "loopLagP95Ms"),
    ] {
        e = e.with_opt(to, v[from].as_f64());
    }
    e = e.with_opt("waiters", v["waiters"].as_i64());
    e.g = v["gameMs"].as_i64();
    e
}

fn closed(l: &Line) -> Event {
    let v = &l.v;
    let mut e = Event::new("world.closed", l.t, Via::Events)
        .with_opt("reason", v["closeReason"].as_str().map(event::text));
    for (to, from) in [
        ("unit", "unit"),
        ("scale", "scale"),
        ("scores", "scores"),
        ("ranks", "ranks"),
        ("acts", "actionsUsed"),
        ("refused", "actionsRefused"),
    ] {
        if !v[from].is_null() {
            e = e.with(to, v[from].clone());
        }
    }
    e.g = v["gameSeconds"].as_f64().map(|s| (s * 1000.0).round() as i64);
    e
}

fn sealed(l: &Line) -> Event {
    let m = &l.v["manifest"];
    let r = &l.v["replay"];
    let o = &m["outcome"];
    // a native seal names its verdict's author (the Witness); the development manifest's is the
    // host replay
    let by = m["verdict"]["by"].as_str().map_or("host-replay", |b| {
        if b == "witness" {
            "witness"
        } else {
            "host-replay"
        }
    });
    let verdict = r["match"].as_bool().map(|m| json!({"match": m, "by": by}));
    Event::new("run.sealed", l.t, Via::Lifecycle)
        .with("ok", o["ok"].as_bool().unwrap_or(false))
        .with_opt("phase", o["phase"].as_str().map(|s| cap(s, 32)))
        .with("why", o["why"].as_str().map(event::text).map_or(Value::Null, Value::from))
        .with_opt("closeReason", o["closeReason"].as_str().map(event::text))
        .with_opt("wallMs", m["wallMs"].as_i64())
        .with("verdict", verdict.unwrap_or(Value::Null))
        .with("overlapped", Value::Null)
        .with(
            "digest",
            if l.v["strict"] == false {
                Value::Null
            } else {
                files_digest(m).map_or(Value::Null, Value::from)
            },
        )
}

/// The run's `digest` until the bundle lane: `sha256:<hex>` of the manifest's file table, one
/// line per record, `<name>\t<sha256>\n`, sorted by name (bytewise), where `<sha256>` is the
/// table's own string (`sha256:<hex>`). Sizes are absent from today's manifest, so only names
/// and digests enter. The table is `{name: "sha256:..."}`, or a list of `{name | path, sha256}`.
///
/// `None` (a null digest, never a wrong one) without a table, for an empty one, a name that is
/// empty or holds a tab, newline or NUL, an entry that is not `sha256:` and 64 lowercase hex, a
/// malformed entry, or a name twice (a list's duplicates here; an object's are refused by the
/// strict parse of the manifest, see [`source::read_seal`](crate::source::read_seal)).
pub fn files_digest(manifest: &Value) -> Option<String> {
    use sha2::{Digest as _, Sha256};
    let rows: Option<Vec<(String, String)>> = match &manifest["files"] {
        Value::Object(m) => {
            m.iter().map(|(k, v)| Some((k.clone(), v.as_str()?.to_string()))).collect()
        }
        Value::Array(a) => a
            .iter()
            .map(|f| {
                let name = f["name"].as_str().or(f["path"].as_str())?;
                Some((name.to_string(), f["sha256"].as_str()?.to_string()))
            })
            .collect(),
        _ => None,
    };
    let mut rows = rows?;
    let good_name = |n: &str| !n.is_empty() && !n.contains(['\t', '\n', '\r', '\0']);
    let good_digest = |d: &str| {
        d.strip_prefix("sha256:").is_some_and(|h| {
            h.len() == 64 && h.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        })
    };
    if rows.is_empty() || !rows.iter().all(|(n, d)| good_name(n) && good_digest(d)) {
        return None;
    }
    rows.sort();
    if rows.windows(2).any(|w| w[0].0 == w[1].0) {
        return None;
    }
    let mut h = Sha256::new();
    for (name, digest) in &rows {
        h.update(name.as_bytes());
        h.update(b"\t");
        h.update(digest.as_bytes());
        h.update(b"\n");
    }
    Some(format!("sha256:{}", hex::encode(h.finalize())))
}

/// An action's preview: its text when it has one, else its fields but the verb as compact JSON,
/// capped at [`PREVIEW_CAP`] bytes.
fn preview(body: &Value) -> String {
    if let Some(t) = body["text"].as_str() {
        return cap(t, PREVIEW_CAP);
    }
    let mut m: Map<String, Value> = body.as_object().cloned().unwrap_or_default();
    m.remove("a");
    cap(&Value::Object(m).to_string(), PREVIEW_CAP)
}

/// A message's recipients: the agent names it was delivered to (a broadcast also says
/// `public: true`).
fn msg_to(d: &Value) -> Value {
    let to = d["to"].as_array().map(Vec::as_slice).unwrap_or_default();
    Value::Array(
        to.iter()
            .take(event::MAX_ITEMS)
            .filter_map(|x| x.as_str().and_then(agent_name))
            .map(Value::from)
            .collect(),
    )
}

/// The `src` keys that name one record line in their source: the world's `n` (`events.jsonl`), an
/// input's `seq` (`inputs.jsonl`, `public/world/actions.jsonl`) and a lifecycle receipt's
/// `sequence`. `req` and the gateway's `call` each link one request or call across files and name
/// no line: a native `public/calls.jsonl` holds both the dispatched and the settled or refused
/// line of one call, so a model call always carries `line`.
pub const LINE_NUMBERS: [&str; 3] = ["n", "seq", "sequence"];

/// Point every event `l` mapped to at its record line (LIVE_API §5.1 `src`): `file`, relative to
/// the run directory, on every event; a lifecycle line's receipt `seq` as `sequence`; and `line`
/// (1-based) on an event that still has no [`LINE_NUMBERS`] key.
pub fn locate(events: &mut [Event], l: &Line, layout: Layout) {
    let Some(file) = l.src.path(std::path::Path::new(""), layout) else { return };
    let file = file.to_string_lossy().into_owned();
    let receipt = (l.src == Source::Lifecycle).then(|| l.v["seq"].as_u64()).flatten();
    for e in events {
        e.src.insert("file".into(), file.clone().into());
        if let Some(n) = receipt {
            e.src.entry("sequence").or_insert(n.into());
        }
        if !LINE_NUMBERS.iter().any(|k| e.src.contains_key(*k)) {
            e.src.insert("line".into(), (l.idx + 1).into());
        }
    }
}

fn copy_src(e: &mut Event, v: &Value, keys: &[&str]) {
    for k in keys {
        if let Some(n) = v[*k].as_u64() {
            e.src.insert((*k).to_string(), n.into());
        }
    }
}

fn src_req(e: &mut Event, v: &Value) {
    if let Some(r) = v["request"].as_str().and_then(agent_name) {
        e.src.insert("req".into(), r.into());
    }
    if let Some(c) = v["call"].as_u64() {
        e.src.insert("call".into(), c.into());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::merge::{How, Pos};

    fn line(src: Source, t: i64, v: Value) -> Line {
        Line { src, idx: 0, pos: Pos::default(), v, t, how: How::Own }
    }

    fn norm() -> Normalizer {
        let mut n = Normalizer::default();
        let p = Plan {
            v: json!({"live": true, "agents": [{"agent": "agent-1", "slot": 1}, {"agent": "agent-2", "slot": 2}]}),
            t: Some(1),
        };
        let e = n.plan(&p, 1);
        assert_eq!((e.kind.as_str(), e.data["live"].as_bool()), ("run.plan", Some(true)));
        n
    }

    fn one(n: &mut Normalizer, src: Source, t: i64, v: Value) -> Value {
        let e = n.line(&line(src, t, v));
        assert_eq!(e.len(), 1, "{e:?}");
        e[0].to_json("r", "h")
    }

    /// A native `public/calls.jsonl` holds a call's dispatched line and its settled line; both
    /// events carry the same `call`, so each must point at its own line through `line`.
    #[test]
    fn one_native_call_points_at_each_of_its_lines() {
        let mut n = norm();
        let lines = [
            json!({"phase": "dispatched", "call": 7, "agent": "agent-1", "model": "m"}),
            json!({"phase": "settled", "basis": "usage", "call": 7, "agent": "agent-1", "model": "m"}),
        ];
        for (idx, v) in (0u64..).zip(lines) {
            let l = Line { idx, ..line(Source::Calls, 5, v) };
            let mut e = n.line(&l);
            locate(&mut e, &l, Layout::Native);
            assert_eq!(e.len(), 1, "{e:?}");
            assert_eq!(e[0].src.get("file").and_then(Value::as_str), Some("public/calls.jsonl"));
            assert_eq!(e[0].src.get("call").and_then(Value::as_u64), Some(7));
            assert_eq!(e[0].src.get("line").and_then(Value::as_u64), Some(idx + 1));
        }
    }

    #[test]
    fn facts() {
        let mut n = norm();
        let p = one(
            &mut n,
            Source::Facts,
            5,
            json!({"k": "probe", "name": "agent/no-dns", "ok": true,
            "detail": "1.1.1.1:443 refused", "agent": "agent-2", "atMs": 5}),
        );
        assert_eq!(p["kind"], "probe");
        assert_eq!((p["agent"].as_str(), p["slot"].as_u64()), (Some("agent-2"), Some(2)));
        assert_eq!(
            (p["via"].as_str(), p["claimed_origin"].as_str()),
            (Some("facts-socket"), Some("guest"))
        );
        assert!(p.get("detail").is_none(), "detail only when failed");
        let p = one(
            &mut n,
            Source::Facts,
            5,
            json!({"k": "probe", "name": "x", "ok": false,
            "detail": "/run/openswarm/facts.sock: open", "agent": "agent-2", "up": 9, "guestT": 10}),
        );
        assert_eq!(
            (p["detail"].as_str(), p["up"].as_i64(), p["guestT"].as_i64()),
            (Some("<path>: open"), Some(9), Some(10))
        );
        let c = one(
            &mut n,
            Source::Facts,
            5,
            json!({"k": "probe", "name": "clock", "ok": false,
            "detail": "fact without up/guestT", "agent": "agent-1"}),
        );
        assert_eq!(
            (c["claimed_origin"].as_str(), c["agent"].as_str()),
            (Some("host"), Some("agent-1"))
        );
        // runner-start: the VM running and the one dev episode starting
        let v: Vec<Value> = n
            .line(&line(
                Source::Facts,
                5,
                json!({"k": "timing", "phase": "runner-start", "ms": 260, "agent": "agent-1"}),
            ))
            .iter()
            .map(|e| e.to_json("r", "h"))
            .collect();
        assert_eq!(
            v.iter()
                .map(|e| (e["kind"].as_str(), e["state"].as_str(), e["n"].as_i64()))
                .collect::<Vec<_>>(),
            [
                (Some("vm.state"), Some("running"), None),
                (Some("agent.episode"), Some("started"), Some(1))
            ]
        );
        // one ready per VM: the host's line is not streamed, its ms rides on the guest's fact
        assert!(n
            .line(&line(
                Source::Timings,
                6,
                json!({"agent": "agent-1", "source": "host", "phase": "ready", "ms": 5526})
            ))
            .is_empty());
        let r = one(
            &mut n,
            Source::Facts,
            6,
            json!({"k": "timing", "phase": "ready", "ms": 254, "agent": "agent-1"}),
        );
        assert_eq!(
            (r["state"].as_str(), r["ms"].as_i64(), r["guestMs"].as_i64()),
            (Some("ready"), Some(5526), Some(254))
        );
        assert!(n
            .line(&line(
                Source::Facts,
                7,
                json!({"k": "timing", "phase": "ready", "ms": 254, "agent": "agent-1"})
            ))
            .is_empty());
        // the dev runner's episode fact is not a second episode: it rides on the runner's exit
        assert!(n
            .line(&line(
                Source::Facts,
                8,
                json!({"k": "episode", "n": 1, "state": "exited", "exit_code": 0, "ms": 301411,
                    "cpu_usec": 3591702, "peak_mem_bytes": 36298752, "stdout_bytes": 9, "agent": "agent-1"})
            ))
            .is_empty());
        let x = one(
            &mut n,
            Source::Facts,
            9,
            json!({"k": "timing", "phase": "runner-exit", "ms": 302391, "agent": "agent-1"}),
        );
        assert_eq!(
            (
                x["state"].as_str(),
                x["n"].as_i64(),
                x["exit"].as_i64(),
                x["ms"].as_i64(),
                x["durationMs"].as_i64(),
                x["cpuUs"].as_i64(),
                x["memoryPeakBytes"].as_i64(),
                x.get("stdout_bytes")
            ),
            (
                Some("ended"),
                Some(1),
                Some(0),
                Some(302391),
                Some(301411),
                Some(3591702),
                Some(36298752),
                None
            )
        );
        let d = one(
            &mut n,
            Source::Facts,
            5,
            json!({"k": "done", "why": "runner exited 0", "agent": "local/agent-1"}),
        );
        assert_eq!(
            (d["kind"].as_str(), d["why"].as_str(), d["agent"].as_str()),
            (Some("agent.done"), Some("runner exited 0"), Some("agent-1"))
        );
        let s =
            one(&mut n, Source::Facts, 5, json!({"k": "survivors", "n": 0, "agent": "agent-1"}));
        assert_eq!((s["kind"].as_str(), s["n"].as_i64()), (Some("agent.survivors"), Some(0)));
        let h = one(
            &mut n,
            Source::Facts,
            5,
            json!({"k": "host", "line": "facts: bad line {\"up\":1}", "agent": "agent-1"}),
        );
        assert_eq!(
            (h["kind"].as_str(), h["claimed_origin"].as_str()),
            (Some("agent.log"), Some("host"))
        );
        let g = one(
            &mut n,
            Source::Facts,
            5,
            json!({"k": "log", "line": "x".repeat(400), "agent": "agent-1"}),
        );
        assert_eq!(g["text"].as_str().unwrap().len(), 256);
        assert!(n
            .line(&line(Source::Facts, 5, json!({"k": "ready", "agent": "agent-1"})))
            .is_empty());
    }

    #[test]
    fn dev_episode_facts_fold_into_the_runner_exit() {
        let mut n = norm();
        let start = json!({"k": "timing", "phase": "runner-start", "ms": 3, "agent": "agent-2"});
        assert_eq!(n.line(&line(Source::Facts, 1, start)).len(), 2);
        // three launches by one runner, as perf-jobs-6 recorded them; the last one signalled
        for (t, ep) in [
            (
                2,
                json!({"k": "episode", "n": 1, "state": "exited", "exit_code": 0, "ms": 1000,
                "cpu_usec": 500, "peak_mem_bytes": 24_301_568, "oom_kills": 0,
                "stdout_bytes": 9, "agent": "local/agent-2"}),
            ),
            (
                3,
                json!({"k": "episode", "n": 2, "state": "exited", "exit_code": 3, "ms": 200,
                "cpu_usec": 70, "peak_mem_bytes": 4_722_688, "oom_kills": 1, "agent": "agent-2"}),
            ),
            (
                4,
                json!({"k": "episode", "n": 3, "state": "signaled", "signal": 9, "ms": 50,
                "cpu_usec": 5, "peak_mem_bytes": 4_091_904, "oom_kills": 0, "agent": "agent-2"}),
            ),
        ] {
            assert!(n.line(&line(Source::Facts, t, ep)).is_empty());
        }
        // a restart between the facts and the runner's exit keeps them
        let mut n: Normalizer = serde_json::from_value(serde_json::to_value(&n).unwrap()).unwrap();
        let exit = json!({"k": "timing", "phase": "runner-exit", "ms": 1300, "agent": "agent-2"});
        let x = one(&mut n, Source::Facts, 5, exit);
        assert_eq!(
            (x["kind"].as_str(), x["state"].as_str()),
            (Some("agent.episode"), Some("ended"))
        );
        assert_eq!(
            [
                &x["exit"],
                &x["signal"],
                &x["episodes"],
                &x["ms"],
                &x["durationMs"],
                &x["cpuUs"],
                &x["memoryPeakBytes"],
                &x["oomKills"]
            ],
            [
                &Value::Null,
                &json!(9),
                &json!(3),
                &json!(1300),
                &json!(1250),
                &json!(575),
                &json!(24_301_568),
                &json!(1)
            ]
        );
        assert!(x.get("exit").is_some(), "a signalled end says exit null, not nothing");
        assert!(x.get("peakMemB").is_none() && x.get("stdoutBytes").is_none());
        // the facts are consumed: a second runner exit (never expected) claims nothing
        let again = json!({"k": "timing", "phase": "runner-exit", "ms": 1, "agent": "agent-2"});
        let y = one(&mut n, Source::Facts, 6, again);
        assert!(y.get("exit").is_none() && y.get("durationMs").is_none());
        // an agent with no episode fact ends with the runner's figures only
        let other = json!({"k": "timing", "phase": "runner-exit", "ms": 7, "agent": "agent-1"});
        let z = one(&mut n, Source::Facts, 7, other);
        assert!(z.get("exit").is_none() && z.get("memoryPeakBytes").is_none());
    }

    #[test]
    fn prototype_results_survive_multiple_episodes_and_collector_restart() {
        let mut n = norm();
        let first = one(
            &mut n,
            Source::Facts,
            10,
            json!({"k": "prototype-episode", "agent": "local/agent-1", "n": 1,
                "launch": "launch-1", "state": "exited", "exit_code": 7, "ms": 30,
                "stdout_bytes": 100, "stderr_bytes": 9, "truncated": true, "agent_procs": 0,
                "up": 100, "guestT": 1000}),
        );
        assert_eq!(first["kind"], "agent.episode.result");
        assert_eq!(first["n"], 1);
        assert_eq!(first["launch"], "launch-1");
        assert_eq!(first["state"], "exited");
        assert_eq!(first["exit"], 7);
        assert_eq!(first["stdoutBytes"], 100);
        assert_eq!(first["stderrBytes"], 9);
        assert_eq!(first["truncated"], true);
        assert_eq!(first["resourceScope"], "container");
        assert_eq!(first["agent"], "agent-1");
        assert_eq!(first["slot"], 1);
        assert_eq!(first["claimed_origin"], "guest");
        assert_eq!(first["up"], 100);
        assert_eq!(first["guestT"], 1000);
        let saved = serde_json::to_vec(&n).unwrap();
        let mut n: Normalizer = serde_json::from_slice(&saved).unwrap();
        let second = one(
            &mut n,
            Source::Facts,
            20,
            json!({"k": "prototype-episode", "agent": "agent-1", "n": 2,
                "launch": "launch-2", "state": "timed-out", "signal": 9, "ms": 70,
                "stdout_bytes": 50, "stderr_bytes": 3, "truncated": false, "agent_procs": 0}),
        );
        assert_eq!(second["kind"], "agent.episode.result");
        assert_eq!(second["n"], 2);
        assert_eq!(second["launch"], "launch-2");
        assert_eq!(second["stdoutBytes"], 50);
        assert_eq!(second["stderrBytes"], 3);
        assert_eq!(second["signal"], 9);
        assert!(second.get("exit").is_none());
        let summary = one(
            &mut n,
            Source::Facts,
            30,
            json!({"k": "timing", "agent": "agent-1", "phase": "runner-exit", "ms": 900}),
        );
        assert_eq!(summary["kind"], "agent.episode");
        assert_eq!(summary["state"], "ended");
        assert_eq!(summary["scope"], "runner");
        assert_eq!(summary["episodes"], 2);
        assert_eq!(summary["ms"], 100);
        assert_eq!(summary["stdoutBytes"], 150);
        assert_eq!(summary["stderrBytes"], 12);
        assert_eq!(summary["truncated"], true);
        assert_eq!(summary["signal"], 9);
        assert_eq!(summary["agentProcs"], 0);
        assert_eq!(summary["resourceScope"], "container");
        for e in [&first, &second, &summary] {
            assert!(e.get("cpuUs").is_none());
            assert!(e.get("peakMemB").is_none());
        }
        assert!(summary.get("exit").is_none(), "a signalled result clears the preceding exit");
        assert!(n.prototype.is_empty(), "the finished runner consumes its summary");
    }

    #[test]
    fn collector_cursor_without_prototype_state_remains_readable() {
        let mut saved = serde_json::to_value(norm()).unwrap();
        saved.as_object_mut().unwrap().remove("prototype");
        let n: Normalizer = serde_json::from_value(saved).unwrap();
        assert!(n.prototype.is_empty());
    }

    #[test]
    fn timings_services_and_host_probes() {
        let mut n = norm();
        let v = one(
            &mut n,
            Source::Timings,
            5,
            json!({"agent": "agent-1", "source": "host", "phase": "start", "ms": 4879}),
        );
        assert_eq!(
            (v["state"].as_str(), v["via"].as_str(), v["claimed_origin"].as_str()),
            (Some("starting"), Some("timings:host"), Some("host"))
        );
        assert!(n
            .line(&line(
                Source::Timings,
                5,
                json!({"agent": "agent-1", "source": "guest", "phase": "boot", "ms": 1})
            ))
            .is_empty());
        let s = one(
            &mut n,
            Source::Services,
            5,
            json!({"svc": "gateway", "state": "up", "pid": 77, "atMs": 5}),
        );
        assert_eq!(
            (s["svc"].as_str(), s["state"].as_str(), s.get("pid")),
            (Some("gateway"), Some("up"), None)
        );
        let p = one(
            &mut n,
            Source::Probes,
            5,
            json!({"agent": "host", "name": "host/gw", "ok": true, "detail": "GET /v1/models: 401"}),
        );
        assert_eq!((p["svc"].as_str(), p.get("agent")), (Some("host"), None));
        assert!(n
            .line(&line(Source::Probes, 5, json!({"agent": "agent-1", "name": "x", "ok": true})))
            .is_empty());
    }

    #[test]
    fn inputs_and_world_events() {
        let mut n = norm();
        assert!(n
            .line(&line(Source::Inputs, 100, json!({"seq": 1, "t": 100, "k": "open"})))
            .is_empty());
        let a = one(
            &mut n,
            Source::Inputs,
            150,
            json!({"seq": 2, "t": 150, "k": "act", "agent": "agent-2",
            "body": {"a": "say", "to": "public", "text": "y".repeat(200)}}),
        );
        assert_eq!(
            (a["kind"].as_str(), a["verb"].as_str(), a["n"].as_u64(), a["g"].as_i64()),
            (Some("world.act"), Some("say"), Some(1), Some(50))
        );
        assert_eq!(
            (a["src"]["seq"].as_u64(), a["claimed_origin"].as_str()),
            (Some(2), Some("guest"))
        );
        assert_eq!(a["preview"].as_str().unwrap().len(), 96);
        assert!(a["src"].get("req").is_none(), "an input without a request id gives none");
        let a = one(
            &mut n,
            Source::Inputs,
            160,
            json!({"seq": 3, "k": "act", "agent": "agent-2", "body": {"a": "contribute", "amount": 10},
                "req": "agent-2-7"}),
        );
        assert_eq!((a["n"].as_u64(), a["preview"].as_str()), (Some(2), Some("{\"amount\":10}")));
        assert_eq!(a["src"]["req"].as_str(), Some("agent-2-7"));
        let o = one(
            &mut n,
            Source::Events,
            100,
            json!({"n": 1, "seq": 1, "t": 0, "actor": "arena", "kind": "task.post",
            "data": {"type": "open", "task": "commons", "durationS": 300.0, "seed": "3"}}),
        );
        assert_eq!(
            (o["kind"].as_str(), o["g"].as_i64(), o["src"]["n"].as_u64(), o.get("agent")),
            (Some("world.open"), Some(0), Some(1), None)
        );
        assert!(o.get("seed").is_none());
        let m = one(
            &mut n,
            Source::Events,
            150,
            json!({"n": 7, "seq": 2, "t": 50, "actor": "agent-2", "kind": "task.post",
            "data": {"type": "msg", "channel": "public", "to": ["agent-1"], "text": "secret plans", "chars": 12}}),
        );
        assert_eq!(
            (
                m["kind"].as_str(),
                m["from"].as_str(),
                &m["to"],
                m["public"].as_bool(),
                m["chars"].as_i64()
            ),
            (Some("world.msg"), Some("agent-2"), &json!(["agent-1"]), Some(true), Some(12))
        );
        assert!(!m.to_string().contains("secret plans"), "a message's text is not streamed");
        let r = one(
            &mut n,
            Source::Events,
            150,
            json!({"n": 8, "seq": 2, "t": 50, "actor": "arena", "kind": "task.post",
            "data": {"type": "round", "round": 3, "move": "round 3"}}),
        );
        assert_eq!((r["kind"].as_str(), r["n"].as_i64()), (Some("world.round"), Some(3)));
        let s = one(
            &mut n,
            Source::Events,
            150,
            json!({"n": 9, "seq": 2, "t": 50, "actor": "agent-1", "kind": "score",
            "data": {"value": 4.0, "rank": 1, "units": 400}}),
        );
        assert_eq!(
            (s["kind"].as_str(), s["score"].as_f64(), s["agent"].as_str()),
            (Some("world.score"), Some(4.0), Some("agent-1"))
        );
    }

    #[test]
    fn model_calls_and_edge_requests() {
        let mut n = norm();
        let d = one(
            &mut n,
            Source::Calls,
            5,
            json!({"at_ms": 5, "t": 5, "agent": "local/agent-1", "request": "local/agent-1-9",
            "call": 4, "model": "m", "phase": "dispatched", "usd_reserved": 0.01, "est_in": 1, "est_out": 2}),
        );
        assert_eq!(
            (d["phase"].as_str(), d["src"]["req"].as_str(), d["src"]["call"].as_u64()),
            (Some("dispatched"), Some("agent-1-9"), Some(4))
        );
        assert!(d.get("usdReserved").is_none());
        let s = one(
            &mut n,
            Source::Spend,
            9,
            json!({"at_ms": 5, "agent": "local/agent-1", "request": "local/agent-1-9",
            "route": "/v1/responses", "model": "m", "status": 200, "input_tokens": 10, "output_tokens": 2,
            "cached_tokens": 1, "usd": 0.001, "basis": "usage", "ms": 4}),
        );
        assert_eq!(
            (
                s["phase"].as_str(),
                s["tokensIn"].as_i64(),
                s["tokensOut"].as_i64(),
                s["cached"].as_i64(),
                s["status"].as_i64(),
                s["claimed_origin"].as_str()
            ),
            (Some("settled"), Some(10), Some(2), Some(1), Some(200), Some("host"))
        );
        assert!(s.get("usd").is_none());
        assert!(s.get("route").is_none());
        let r = one(
            &mut n,
            Source::Spend,
            9,
            json!({"at_ms": 5, "agent": "", "request": "", "model": "", "status": 401, "basis": "refused", "ms": 0}),
        );
        assert_eq!(
            (r["phase"].as_str(), r.get("agent"), r.get("model")),
            (Some("refused"), None, None)
        );
        let a = one(
            &mut n,
            Source::Access,
            5,
            json!({"at_ms": 5, "agent": "local/agent-3", "request": "local/agent-3-1",
            "method": "GET", "path": "/world/view?x=1", "status": 200, "ms": 0, "bytes_in": 9}),
        );
        assert_eq!(
            (a["path"].as_str(), a["src"]["req"].as_str(), a.get("bytes_in")),
            (Some("/world/view"), Some("agent-3-1"), None)
        );
        assert!(n
            .line(&line(
                Source::Access,
                5,
                json!({"at_ms": 5, "path": "/v1/responses", "status": 200})
            ))
            .is_empty());
    }

    #[test]
    fn the_seal_says_what_p2_and_p3_did_not() {
        let mut n = norm();
        // agent-2's stop is already in timings; no services.jsonl (pre-P3)
        one(
            &mut n,
            Source::Timings,
            5,
            json!({"agent": "agent-2", "source": "host", "phase": "stopped", "atMs": 5}),
        );
        let m = json!({"manifest": {"outcome": {"ok": true}, "stops": [
                {"sandbox": "os-run-1-agent-1", "checks": ["/private/tmp/x.sock: removed"]},
                {"sandbox": "os-run-1-agent-2"}],
            "hostStops": ["edge: stopped (exit status: 0)", "gateway: stopped (signal: 15 (SIGTERM))",
                "world: stopped (signal: 15 (SIGTERM))"]}, "replay": null});
        let out: Vec<Value> =
            n.line(&line(Source::Manifest, 9, m)).iter().map(|e| e.to_json("r", "h")).collect();
        let got: Vec<(String, Option<&str>, Option<&str>)> = out
            .iter()
            .map(|e| {
                (
                    e["kind"].as_str().unwrap().to_string(),
                    e["agent"].as_str().or(e["svc"].as_str()),
                    e["state"].as_str(),
                )
            })
            .collect();
        assert_eq!(
            got,
            [
                ("vm.state".to_string(), Some("agent-1"), Some("stopped")),
                ("svc.state".to_string(), Some("edge"), Some("exited")),
                ("svc.state".to_string(), Some("gateway"), Some("exited")),
                ("svc.state".to_string(), Some("world"), Some("exited")),
                ("run.sealed".to_string(), None, None),
            ]
        );
        assert_eq!(
            (out[1]["code"].as_i64(), out[2]["signal"].as_str()),
            (Some(0), Some("15 (SIGTERM"))
        );
        // with services.jsonl (P3), it is the only source of service states
        let mut n = norm();
        one(&mut n, Source::Services, 5, json!({"svc": "world", "state": "up", "atMs": 5}));
        let m = json!({"manifest": {"outcome": {"ok": true}, "hostStops": ["edge: stopped (exit status: 0)"]}});
        let kinds: Vec<String> =
            n.line(&line(Source::Manifest, 9, m)).into_iter().map(|e| e.kind).collect();
        assert_eq!(kinds, ["run.sealed"]);
    }

    #[test]
    fn the_digest_is_over_the_sorted_file_table() {
        let (a, b) =
            ("sha256:".to_string() + &"1".repeat(64), "sha256:".to_string() + &"2".repeat(64));
        let m = json!({"files": {"b.jsonl": b, "a.json": a}});
        let want = {
            use sha2::{Digest as _, Sha256};
            let text = format!("a.json\t{a}\nb.jsonl\t{b}\n");
            format!("sha256:{}", hex::encode(Sha256::digest(text.as_bytes())))
        };
        assert_eq!(files_digest(&m).as_deref(), Some(want.as_str()));
        let list =
            json!({"files": [{"name": "b.jsonl", "sha256": b}, {"path": "a.json", "sha256": a}]});
        assert_eq!(files_digest(&list), files_digest(&m));
        // gaps: null, never a wrong digest
        for bad in [
            json!({}),
            json!({"files": {}}),
            json!({"files": {"a\tb": a}}),
            json!({"files": {"a\nb": a}}),
            json!({"files": {"a": "sha256:xyz"}}),
            json!({"files": {"a": 7}}),
            json!({"files": [{"name": "a", "sha256": a}, {"name": "a", "sha256": b}]}),
            json!({"files": [{"name": "a"}]}),
            json!({"files": "a"}),
        ] {
            assert_eq!(files_digest(&bad), None, "{bad}");
        }
    }

    #[test]
    fn stats_final_and_seal() {
        let mut n = norm();
        let s = one(
            &mut n,
            Source::Stats,
            5,
            json!({"t": 5, "state": "open", "gameMs": 243, "requestsPerS": 19.9,
            "actionsPerS": 0.0, "actP95Ms": 0.1, "loopLagP95Ms": 5.0, "waiters": 0}),
        );
        assert_eq!(
            (s["kind"].as_str(), s["g"].as_i64(), s["reqS"].as_f64(), s["lagP95Ms"].as_f64()),
            (Some("world.stats"), Some(243), Some(19.9), Some(5.0))
        );
        let c = one(
            &mut n,
            Source::Final,
            5,
            json!({"closeReason": "time limit", "gameSeconds": 300.0, "unit": "tokens",
            "scale": 100, "scores": {"agent-1": 3}, "ranks": {"agent-1": 1}, "actionsUsed": {"agent-1": 2}, "actionsRefused": {"agent-1": 0}}),
        );
        assert_eq!(
            (
                c["kind"].as_str(),
                c["reason"].as_str(),
                c["g"].as_i64(),
                c["acts"]["agent-1"].as_i64()
            ),
            (Some("world.closed"), Some("time limit"), Some(300_000), Some(2))
        );
        let m = one(
            &mut n,
            Source::Manifest,
            5,
            json!({"manifest": {"wallMs": 9, "outcome": {"ok": true, "phase": "done", "why": null,
            "closeReason": "time limit"}, "observer": "127.0.0.1:63577"}, "replay": {"match": true, "world": ["/x/uv"]}}),
        );
        assert_eq!(
            (
                m["kind"].as_str(),
                m["ok"].as_bool(),
                m["verdict"]["match"].as_bool(),
                m["verdict"]["by"].as_str()
            ),
            (Some("run.sealed"), Some(true), Some(true), Some("host-replay"))
        );
        let text = m.to_string();
        assert!(!text.contains("127.0.0.1") && !text.contains("/x/uv"), "{text}");
    }
}
