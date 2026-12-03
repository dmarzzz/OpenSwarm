//! The sequencer: one thread owns the engine. Requests reach it as jobs on a channel; it stamps
//! every input with the server's monotonic clock, keeps the timers, holds actions that are early
//! for their rate, parks and wakes waits, writes the logs and the final state, and samples the
//! stats.
//!
//! The engine's world may block (a world program answers within 5 s), so this is an OS thread, not
//! an async task; between jobs it sleeps until the next deadline (a timer, a held action, a wait's
//! timeout, the next broadcast or stats sample).

use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    io::{BufWriter, Write as _},
    path::PathBuf,
    sync::{
        atomic::{AtomicU64, AtomicU8, AtomicUsize, Ordering},
        mpsc::{Receiver, RecvTimeoutError, Sender},
        Arc, Mutex, RwLock,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use bytes::Bytes;
use openswarm_engine::{Engine, State, PAGE};
use openswarm_proto::TOPICS;
use serde_json::{json, Map, Value};
use tokio::sync::oneshot;

use crate::{
    log::{write_atomic, EventLog, Fatal, Feed},
    state::StateRecord,
};

/// An action early for its rate by at most this much is held, then applied, rather than refused (as
/// the lab's arena).
pub const HOLD_MS: i64 = 6_000;
/// Waits one agent may have parked at once.
pub const MAX_WAITS: usize = 2;
/// The longest a wait parks.
pub const MAX_WAIT_MS: u64 = 25_000;
/// Wakes for everyone (`*`) are delivered at most this often; wakes for one agent or team, and the
/// open and the close, at once.
pub const BROADCAST_EVERY: Duration = Duration::from_millis(250);
/// How often a line goes to `stats.jsonl`.
pub const STATS_EVERY: Duration = Duration::from_secs(2);

/// What `say` does, for the rules.
const SAY: &str =
    r#"{"a":"say","to":"team" | "public" | "agent-N","text":"..."} sends a short message"#;

/// A reply: HTTP status and JSON body.
pub type Reply = (u16, Value);

/// Work for the engine's thread.
pub type Job = Box<dyn FnOnce(&mut Core) + Send>;

/// The server's clock: arena time is whole ms of a monotonic clock since start plus the wall-clock
/// epoch offset at start (recorded in `config.json` as `clock.epochMs`), so input times never go
/// backwards and still read as dates.
#[derive(Debug, Clone, Copy)]
pub struct Clock {
    start: Instant,
    epoch_ms: i64,
}

impl Clock {
    /// A clock starting now.
    pub fn start() -> Clock {
        let epoch_ms =
            SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64);
        Clock { start: Instant::now(), epoch_ms }
    }

    /// The epoch offset (arena time at start).
    pub fn epoch_ms(&self) -> i64 {
        self.epoch_ms
    }

    /// Arena time now.
    pub fn now(&self) -> i64 {
        self.epoch_ms + self.start.elapsed().as_millis() as i64
    }

    /// The instant at which arena time reaches `t`.
    pub fn at(&self, t: i64) -> Instant {
        self.start + Duration::from_millis((t - self.epoch_ms).max(0) as u64)
    }
}

/// What every listener may read without asking the engine's thread.
pub struct Shared {
    /// The world's name.
    pub task: String,
    /// The game's agents.
    pub agents: BTreeSet<String>,
    /// 0 waiting, 1 open, 2 closed.
    state: AtomicU8,
    cursor: AtomicU64,
    seq: AtomicU64,
    /// Requests on the agent socket (stats).
    pub requests: AtomicU64,
    /// Open connections on every listener (the stop waits for them to drain).
    pub connections: AtomicUsize,
    final_json: RwLock<Option<Bytes>>,
    /// The events, for the observer.
    pub feed: Arc<Feed>,
    /// Each agent's last `score` event: `(score, rank)`.
    scores: RwLock<BTreeMap<String, (Value, i64)>>,
}

impl Shared {
    /// Shared state for a game of `agents` in world `task`.
    pub fn new(task: String, agents: BTreeSet<String>, feed: Arc<Feed>) -> Arc<Shared> {
        Arc::new(Shared {
            task,
            agents,
            state: AtomicU8::new(0),
            cursor: AtomicU64::new(0),
            seq: AtomicU64::new(0),
            requests: AtomicU64::new(0),
            connections: AtomicUsize::new(0),
            final_json: RwLock::new(None),
            feed,
            scores: RwLock::new(BTreeMap::new()),
        })
    }

    /// Note a `score` event (`{value, rank}` for its actor); the event sink calls this for every
    /// event.
    pub fn note_event(&self, e: &openswarm_proto::Event) {
        if e.kind != "score" || !self.agents.contains(&e.actor) {
            return;
        }
        let (Some(value), Some(rank)) =
            (e.data.get("value"), e.data.get("rank").and_then(Value::as_i64))
        else {
            return;
        };
        self.scores
            .write()
            .unwrap_or_else(|p| p.into_inner())
            .insert(e.actor.clone(), (value.clone(), rank));
    }

    /// `[{id, score, rank}]` sorted by rank, then id, as the score events last said (0 and rank 1
    /// before any).
    pub fn standings(&self) -> Vec<Value> {
        let scores = self.scores.read().unwrap_or_else(|p| p.into_inner());
        let mut rows: Vec<(i64, &String, Value)> = self
            .agents
            .iter()
            .map(|a| scores.get(a).map_or((1, a, json!(0.0)), |(v, r)| (*r, a, v.clone())))
            .collect();
        rows.sort_by(|x, y| (x.0, x.1).cmp(&(y.0, y.1)));
        rows.into_iter().map(|(r, a, v)| json!({"id": a, "score": v, "rank": r})).collect()
    }

    /// `waiting`, `open` or `closed`.
    pub fn state(&self) -> &'static str {
        match self.state.load(Ordering::Relaxed) {
            0 => "waiting",
            1 => "open",
            _ => "closed",
        }
    }

    /// Events so far.
    pub fn cursor(&self) -> u64 {
        self.cursor.load(Ordering::Relaxed)
    }

    /// Inputs so far.
    pub fn seq(&self) -> u64 {
        self.seq.load(Ordering::Relaxed)
    }

    /// `final.json` as written, once the game has closed.
    pub fn final_json(&self) -> Option<Bytes> {
        self.final_json.read().unwrap_or_else(|p| p.into_inner()).clone()
    }
}

/// The way into the engine's thread.
#[derive(Clone)]
pub struct Handle {
    tx: Sender<Job>,
}

impl Handle {
    /// Run `f` on the engine's thread and get its result; `None` if the thread has stopped.
    pub async fn call<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut Core) -> T + Send + 'static,
    ) -> Option<T> {
        self.defer(move |c, tx| {
            let _ = tx.send(f(c));
        })
        .await
    }

    /// Run `f` on the engine's thread; it answers through the sender, now or later (a held action,
    /// a parked wait).
    pub async fn defer<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut Core, oneshot::Sender<T>) + Send + 'static,
    ) -> Option<T> {
        let (tx, rx) = oneshot::channel();
        self.tx.send(Box::new(move |c| f(c, tx))).ok()?;
        rx.await.ok()
    }
}

/// What a wait asks for.
#[derive(Debug, Clone)]
pub struct WaitQuery {
    /// The event cursor to wait after (default: now).
    pub since: Option<u64>,
    /// Topics of [`TOPICS`], at least one.
    pub topics: Vec<String>,
    /// The agent's message cursor: `messages` is ready while a message after it is unread.
    pub since_msg: Option<i64>,
    /// How long to park, ≤ [`MAX_WAIT_MS`].
    pub timeout_ms: u64,
}

struct Waiter {
    since: u64,
    topics: Vec<String>,
    since_msg: Option<i64>,
    deadline: Instant,
    reply: oneshot::Sender<Reply>,
}

struct Held {
    due: i64,
    agent: String,
    body: Value,
    received: Instant,
    req: Option<String>,
    reply: oneshot::Sender<Reply>,
}

struct Stats {
    w: BufWriter<File>,
    next: Instant,
    last: Instant,
    requests: u64,
    acts: u64,
    waits: u64,
    views: u64,
    last_counts: (u64, u64, u64, u64, u64),
    act_us: Vec<u64>,
    lag_us: Vec<u64>,
}

/// The engine and everything around it on its thread. See the module docs.
pub struct Core {
    eng: Engine,
    clock: Clock,
    shared: Arc<Shared>,
    events: Arc<Mutex<EventLog>>,
    fatal: Fatal,
    out: PathBuf,
    team_members: BTreeMap<String, Vec<String>>,
    waiters: BTreeMap<String, Vec<Waiter>>,
    next_expiry: Option<Instant>,
    held: Vec<Held>,
    holding: BTreeSet<String>,
    broadcast_at: Option<Instant>,
    last_broadcast: Option<Instant>,
    final_at: Option<(u64, u64)>,
    seal: Option<SealSink>,
    sealed: bool,
    stats: Stats,
    stop: bool,
    state: Option<StateRecord>,
}

/// Seal at most once: a second final state (the record changed after the seal) is refused.
pub(crate) fn seal_once(
    seal: &mut SealSink,
    sealed: &mut bool,
    fin: &Value,
    reason: &str,
) -> Result<(), String> {
    let r = if *sealed {
        Err("the record changed after the Witness sealed it".to_string())
    } else {
        seal(fin, reason)
    };
    *sealed = true;
    r
}

/// Called once with the final document and the close reason before `final.json` is published
/// (the guest profile's Witness `seal`). An `Err` is the run's fatal error: no `final.json`.
pub type SealSink = Box<dyn FnMut(&Value, &str) -> Result<(), String> + Send>;

/// Where the core writes, and what it shares.
pub struct CoreParts {
    /// The engine, built with sinks into `events` and the input log.
    pub eng: Engine,
    /// The clock the inputs are stamped with.
    pub clock: Clock,
    /// Shared with the listeners.
    pub shared: Arc<Shared>,
    /// The event log the engine's event sink writes.
    pub events: Arc<Mutex<EventLog>>,
    /// Set by any sink that fails.
    pub fatal: Fatal,
    /// The run directory (`final.json`).
    pub out: PathBuf,
    /// `stats.jsonl`, opened.
    pub stats: File,
    /// The guest profile's seal; `None` elsewhere.
    pub seal: Option<SealSink>,
    /// The world state record, when the run records one ([`crate::state`]).
    pub state: Option<StateRecord>,
}

impl Core {
    /// The core and the handle that feeds it; run it with [`Core::run`] on its own thread.
    pub fn new(p: CoreParts) -> (Core, Handle, Receiver<Job>) {
        let (tx, rx) = std::sync::mpsc::channel();
        let team_members = p.eng.teams().iter().cloned().collect();
        let now = Instant::now();
        let core = Core {
            eng: p.eng,
            clock: p.clock,
            shared: p.shared,
            events: p.events,
            fatal: p.fatal,
            out: p.out,
            team_members,
            waiters: BTreeMap::new(),
            next_expiry: None,
            held: Vec::new(),
            holding: BTreeSet::new(),
            broadcast_at: None,
            last_broadcast: None,
            final_at: None,
            seal: p.seal,
            sealed: false,
            stats: Stats {
                w: BufWriter::new(p.stats),
                next: now + STATS_EVERY,
                last: now,
                requests: 0,
                acts: 0,
                waits: 0,
                views: 0,
                last_counts: (0, 0, 0, 0, 0),
                act_us: Vec::new(),
                lag_us: Vec::new(),
            },
            stop: false,
            state: p.state,
        };
        (core, Handle { tx }, rx)
    }

    /// Serve jobs until a stop (SIGTERM), every handle is gone, or a log fails (the error).
    pub fn run(mut self, rx: Receiver<Job>) -> Result<(), String> {
        loop {
            self.housekeeping();
            if let Some(e) = self.fatal.lock().unwrap_or_else(|p| p.into_inner()).clone() {
                return Err(e);
            }
            if self.stop {
                return Ok(());
            }
            let job = match self.deadline() {
                None => match rx.recv() {
                    Ok(j) => j,
                    Err(_) => return Ok(()),
                },
                Some(d) => {
                    let now = Instant::now();
                    if d <= now {
                        continue;
                    }
                    match rx.recv_timeout(d - now) {
                        Ok(j) => j,
                        Err(RecvTimeoutError::Timeout) => {
                            self.stats.lag_us.push(
                                Instant::now().saturating_duration_since(d).as_micros() as u64,
                            );
                            continue;
                        }
                        Err(RecvTimeoutError::Disconnected) => return Ok(()),
                    }
                }
            };
            self.housekeeping();
            job(&mut self);
        }
    }

    fn deadline(&self) -> Option<Instant> {
        let timer = self.eng.next_timer().map(|t| self.clock.at(t));
        let held = self.held.iter().map(|h| h.due).min().map(|t| self.clock.at(t));
        [timer, held, self.broadcast_at, self.next_expiry, Some(self.stats.next)]
            .into_iter()
            .flatten()
            .min()
    }

    /// Everything due: timers, held actions, wakes, broadcasts, expired waits, the final state, the
    /// logs, the stats.
    fn housekeeping(&mut self) {
        self.eng.advance(self.clock.now());
        if !self.held.is_empty() {
            let now = self.clock.now();
            let mut due: Vec<Held> = Vec::new();
            let mut i = 0;
            while i < self.held.len() {
                if self.held[i].due <= now {
                    due.push(self.held.remove(i))
                } else {
                    i += 1
                }
            }
            due.sort_by_key(|h| h.due);
            for h in due {
                self.holding.remove(&h.agent);
                self.apply_act(&h.agent, &h.body, h.received, h.req.as_deref(), true, h.reply);
            }
        }
        self.wakes();
        if self.broadcast_at.is_some_and(|at| at <= Instant::now()) {
            self.broadcast_at = None;
            self.last_broadcast = Some(Instant::now());
            self.sweep_all();
        }
        if self.next_expiry.is_some_and(|at| at <= Instant::now()) {
            self.expire();
        }
        // the close snapshot, before finalize reads the final state and seals the Witness
        if let Some(s) = self.state.as_mut() {
            s.at_close(&mut self.eng, self.clock.now());
        }
        self.finalize();
        self.flush();
        if Instant::now() >= self.stats.next {
            self.write_stats();
        }
        let state = match self.eng.state() {
            State::Waiting => 0,
            State::Open => 1,
            State::Closed => 2,
        };
        self.shared.state.store(state, Ordering::Relaxed);
        self.shared.cursor.store(self.eng.cursor(), Ordering::Relaxed);
        self.shared.seq.store(self.eng.seq(), Ordering::Relaxed);
    }

    fn flush(&mut self) {
        if let Err(e) = self.events.lock().unwrap_or_else(|p| p.into_inner()).flush() {
            self.fatal.lock().unwrap_or_else(|p| p.into_inner()).get_or_insert(e);
        }
        let done = self.eng.state() == State::Closed && self.final_at.is_some();
        self.shared.feed.notify(done);
    }

    /// Write `final.json` once the game has closed, and again if anything after the close changed
    /// the record (a world that fails in a read after the close logs a `close` input, SPEC
    /// §4.3).
    fn finalize(&mut self) {
        if self.eng.state() != State::Closed ||
            self.final_at == Some((self.eng.seq(), self.eng.cursor()))
        {
            return;
        }
        // a record with an input that is not durable gets no terminal file: the run ends with that
        // failure
        if self.fatal.lock().unwrap_or_else(|p| p.into_inner()).is_some() {
            return;
        }
        let fin = self.eng.final_state();
        self.final_at = Some((self.eng.seq(), self.eng.cursor()));
        let mut bytes = serde_json::to_vec(&fin).unwrap_or_default();
        bytes.push(b'\n');
        // the events the final state counts are on disk (fsynced) before the final state is
        // published
        if let Err(e) = self.events.lock().unwrap_or_else(|p| p.into_inner()).sync() {
            self.fatal.lock().unwrap_or_else(|p| p.into_inner()).get_or_insert(e);
            return;
        }
        // the Witness seals before anything publishes the final state
        // FOLLOW-UP: a record changed after the seal (a read failing after the close) cannot be
        // sealed again; the Witness refuses a second seal, so that run fails rather than diverges.
        if let Some(seal) = self.seal.as_mut() {
            let reason = self.eng.close_reason().unwrap_or("").to_string();
            if let Err(e) = seal_once(seal, &mut self.sealed, &fin, &reason) {
                self.fatal.lock().unwrap_or_else(|p| p.into_inner()).get_or_insert(e);
                return;
            }
        }
        // the state record is whole before the final state says the run's record is
        if let Some(s) = self.state.as_mut() {
            s.finish();
        }
        if let Err(e) = write_atomic(&self.out.join("final.json"), &bytes) {
            self.fatal.lock().unwrap_or_else(|p| p.into_inner()).get_or_insert(e.to_string());
            return;
        }
        *self.shared.final_json.write().unwrap_or_else(|p| p.into_inner()) = Some(bytes.into());
    }

    // --- waits and wakes
    // -----------------------------------------------------------------------------------------

    fn wakes(&mut self) {
        let woken = self.eng.take_woken();
        if woken.is_empty() {
            return;
        }
        if woken.iter().any(|(w, t)| w == "*" && (t == "open" || t == "closed")) {
            self.sweep_all();
            return;
        }
        if woken.iter().any(|(w, _)| w == "*") && self.broadcast_at.is_none() {
            let now = Instant::now();
            self.broadcast_at =
                Some(self.last_broadcast.map_or(now, |l| (l + BROADCAST_EVERY).max(now)));
        }
        let mut agents: BTreeSet<String> = BTreeSet::new();
        for (who, _) in &woken {
            if let Some(m) = self.team_members.get(who) {
                agents.extend(m.iter().cloned());
            } else if self.waiters.contains_key(who) {
                agents.insert(who.clone());
            }
        }
        for a in agents {
            self.sweep(&a);
        }
    }

    fn sweep_all(&mut self) {
        let agents: Vec<String> = self.waiters.keys().cloned().collect();
        for a in agents {
            self.sweep(&a);
        }
    }

    fn sweep(&mut self, agent: &str) {
        let Some(list) = self.waiters.remove(agent) else { return };
        let mut keep = Vec::new();
        for w in list {
            if w.reply.is_closed() {
                continue;
            }
            let topics: Vec<&str> = w.topics.iter().map(String::as_str).collect();
            let hit = self.eng.wait_ready(agent, w.since, &topics, w.since_msg);
            if hit.is_empty() {
                keep.push(w);
            } else {
                let _ = w.reply.send((200, self.wait_answer(hit)));
            }
        }
        if !keep.is_empty() {
            self.waiters.insert(agent.to_string(), keep);
        }
    }

    fn expire(&mut self) {
        let now = Instant::now();
        let mut next: Option<Instant> = None;
        let agents: Vec<String> = self.waiters.keys().cloned().collect();
        for a in agents {
            let Some(list) = self.waiters.remove(&a) else { continue };
            let mut keep = Vec::new();
            for w in list {
                if w.reply.is_closed() {
                    continue;
                }
                if w.deadline <= now {
                    let _ = w.reply.send((200, self.wait_answer(Vec::new())));
                } else {
                    next = Some(next.map_or(w.deadline, |n| n.min(w.deadline)));
                    keep.push(w);
                }
            }
            if !keep.is_empty() {
                self.waiters.insert(a, keep);
            }
        }
        self.next_expiry = next;
    }

    fn wait_answer(&self, ready: Vec<String>) -> Value {
        let timed_out = ready.is_empty();
        json!({"ok": true, "ready": ready, "cursor": self.eng.cursor(), "state": self.eng.state().as_str(),
               "timedOut": timed_out})
    }

    /// Answer a wait at once if one of its topics already changed, or park it (at most
    /// [`MAX_WAITS`] per agent: a third is 429).
    pub fn wait(&mut self, agent: &str, q: WaitQuery, reply: oneshot::Sender<Reply>) {
        self.stats.waits += 1;
        let mut topics = q.topics;
        if self.eng.state() == State::Waiting && !topics.iter().any(|t| t == "open") {
            topics.push("open".into());
        }
        let since = q.since.unwrap_or(self.eng.cursor());
        let refs: Vec<&str> = topics.iter().map(String::as_str).collect();
        let hit = self.eng.wait_ready(agent, since, &refs, q.since_msg);
        if !hit.is_empty() || q.timeout_ms == 0 {
            let _ = reply.send((200, self.wait_answer(hit)));
            return;
        }
        let list = self.waiters.entry(agent.to_string()).or_default();
        list.retain(|w| !w.reply.is_closed());
        if list.len() >= MAX_WAITS {
            let why = format!("you already have {MAX_WAITS} waits parked");
            let _ = reply.send((429, json!({"ok": false, "error": why})));
            if list.is_empty() {
                self.waiters.remove(agent);
            }
            return;
        }
        let deadline = Instant::now() + Duration::from_millis(q.timeout_ms.min(MAX_WAIT_MS));
        list.push(Waiter { since, topics, since_msg: q.since_msg, deadline, reply });
        self.next_expiry = Some(self.next_expiry.map_or(deadline, |n| n.min(deadline)));
    }

    // --- the agent API
    // ---------------------------------------------------------------------------------------------

    /// `GET /world/rules`.
    pub fn rules(&self, agent: &str) -> Value {
        let ch = self.eng.channels();
        let mut actions: Map<String, Value> =
            self.eng.actions().iter().map(|(k, v)| (k.clone(), Value::String(v.clone()))).collect();
        if ch.on {
            actions.insert("say".into(), SAY.into());
        }
        json!({
            "ok": true, "task": self.eng.info().name, "rules": self.eng.rules(), "actions": actions,
            "budget": self.eng.budget(), "channels": if ch.on { ch.terms() } else { Value::Null },
            "durationS": self.eng.duration_ms() as f64 / 1000.0,
            "youMayWrite": if ch.on { ch.describe(agent) } else { Vec::new() },
            "waitTopics": TOPICS,
        })
    }

    /// `GET /world/view`.
    pub fn view(&mut self, agent: &str, since_msg: Option<i64>) -> Value {
        self.stats.views += 1;
        if self.eng.state() == State::Closed {
            // After the close the Witness is sealed and records no further world-program call: a
            // view then would poison it ("begin refused: the Witness is sealed";
            // mapw14, an agent viewing seconds after the time limit). The game is over:
            // answer from the engine alone, without the world program.
            return json!({"you": agent, "state": "closed", "cursor": self.eng.cursor(),
                          "closeReason": self.eng.close_reason()});
        }
        Value::Object(self.eng.view(agent, self.clock.now(), since_msg))
    }

    /// `GET /world/messages`.
    pub fn messages(
        &self,
        agent: &str,
        since: i64,
        limit: Option<i64>,
        from: Option<&str>,
        channel: Option<&str>,
    ) -> Value {
        let mut page = self.eng.messages(agent, since, limit.unwrap_or(PAGE), from, channel);
        page["ok"] = json!(true);
        page["cursor"] = json!(self.eng.cursor());
        page
    }

    /// `POST /world/act`: an action early for its rate by at most [`HOLD_MS`] is held until it
    /// passes, then applied (one held action per agent; another one meanwhile is applied, and
    /// refused for its rate, at once).
    pub fn act(
        &mut self,
        agent: &str,
        body: Value,
        received: Instant,
        req: Option<String>,
        reply: oneshot::Sender<Reply>,
    ) {
        if self.eng.state() == State::Open && body.is_object() && !self.holding.contains(agent) {
            let now = self.clock.now();
            let say = body.get("a").and_then(Value::as_str) == Some("say");
            let delay = self.eng.next_allowed(agent, now, say) - now;
            if delay > 0 && delay <= HOLD_MS {
                self.holding.insert(agent.to_string());
                self.held.push(Held {
                    due: now + delay,
                    agent: agent.to_string(),
                    body,
                    received,
                    req,
                    reply,
                });
                return;
            }
        }
        self.apply_act(agent, &body, received, req.as_deref(), false, reply);
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_act(
        &mut self,
        agent: &str,
        body: &Value,
        received: Instant,
        req: Option<&str>,
        held: bool,
        reply: oneshot::Sender<Reply>,
    ) {
        let t1 = Instant::now();
        self.stats.acts += 1;
        let mut out = if self.eng.state() == State::Closed {
            // nothing reaches the record after the close: final.json already counts every input
            json!({"ok": false, "error": "the game is closed", "cursor": self.eng.cursor()})
        } else {
            let out = self.eng.act_for(self.clock.now(), agent, body, req);
            if let Some(s) = self.state.as_mut() {
                s.after_act(&mut self.eng, self.clock.now());
            }
            out
        };
        // durable before acknowledged: an input the log could not fsync is never answered ok (the
        // server stops)
        let mut status = if out["ok"] == json!(true) { 200 } else { 400 };
        if let Err(e) = self.recorded() {
            out = json!({"ok": false, "error": e, "cursor": self.eng.cursor()});
            status = 500;
        }
        let held_ms =
            if held { t1.saturating_duration_since(received).as_millis() as u64 } else { 0 };
        out["heldMs"] = json!(held_ms);
        let start = if held { t1 } else { received };
        self.stats.act_us.push(Instant::now().saturating_duration_since(start).as_micros() as u64);
        let _ = reply.send((status, out));
    }

    /// `Err` once a log failed: the input just applied is not durable, so nothing may acknowledge
    /// it.
    fn recorded(&self) -> Result<(), String> {
        match self.fatal.lock().unwrap_or_else(|p| p.into_inner()).as_ref() {
            Some(e) => Err(format!("not recorded, the world server is stopping: {e}")),
            None => Ok(()),
        }
    }

    // --- control
    // -----------------------------------------------------------------------------------------------------

    /// `POST /control/open`.
    pub fn open(&mut self) -> Value {
        let opened = self.eng.open(self.clock.now());
        if let Some(s) = self.state.as_mut() {
            s.after_open(&mut self.eng, self.clock.now());
        }
        self.housekeeping();
        if let Err(e) = self.recorded() {
            return json!({"ok": false, "error": e, "opened": opened, "state": self.eng.state().as_str()});
        }
        json!({"ok": true, "opened": opened, "state": self.eng.state().as_str(), "cursor": self.eng.cursor()})
    }

    /// `POST /control/close`: close the game (if it is not closed yet), write `final.json` and
    /// flush the logs, then answer.
    pub fn close(&mut self, why: &str) -> Value {
        let was = self.eng.state();
        if was != State::Closed {
            self.eng.close(self.clock.now(), why);
        }
        self.housekeeping();
        // held actions are answered now, with the closed error, rather than when their rate would
        // have passed
        for h in std::mem::take(&mut self.held) {
            self.holding.remove(&h.agent);
            self.apply_act(&h.agent, &h.body, h.received, h.req.as_deref(), true, h.reply);
        }
        if let Err(e) = self.recorded() {
            return json!({"ok": false, "error": e, "closed": was != State::Closed, "state": self.eng.state().as_str(),
                          "closeReason": self.eng.close_reason()});
        }
        json!({"ok": true, "closed": was != State::Closed, "state": self.eng.state().as_str(),
               "closeReason": self.eng.close_reason(), "final": self.out.join("final.json")})
    }

    /// SIGTERM: close as [`Core::close`] does, then stop.
    pub fn stop(&mut self, why: &str) -> Value {
        let v = self.close(why);
        self.stop = true;
        v
    }

    /// `GET /control/state`.
    pub fn control_state(&self) -> Value {
        json!({
            "ok": true, "task": self.eng.info().name, "state": self.eng.state().as_str(), "inputs": self.eng.seq(),
            "events": self.eng.cursor(), "opened": self.eng.opened(), "gameMs": self.eng.now(),
            "closeReason": self.eng.close_reason(), "worldFailed": self.eng.failed(),
            "agents": self.eng.agents().len(), "waiters": self.waiters.values().map(Vec::len).sum::<usize>(),
            "held": self.held.len(), "clockEpochMs": self.clock.epoch_ms(),
        })
    }

    /// `GET /state` on the observer API: the engine summary and the standings, from the score
    /// events (never a call into the world: any local process may ask, and a world program's
    /// round trip would stall the sequencer).
    pub fn observer_state(&mut self) -> Value {
        let standings = self.shared.standings();
        let left = (self.eng.duration_ms() - self.eng.now()).max(0) as f64 / 1000.0;
        json!({
            "task": self.eng.info().name, "state": self.eng.state().as_str(), "inputs": self.eng.seq(),
            "events": self.eng.cursor(), "gameMs": self.eng.now(), "durationS": self.eng.duration_ms() as f64 / 1000.0,
            "secondsLeft": if self.eng.state() == State::Open { json!(left) } else { Value::Null },
            "agents": self.eng.agents(), "teams": self.team_members, "unit": self.eng.info().unit,
            "closeReason": self.eng.close_reason(), "worldFailed": self.eng.failed(), "standings": standings,
        })
    }

    // --- stats -------------------------------------------------------------------------------------------------------

    fn write_stats(&mut self) {
        let now = Instant::now();
        let s = &mut self.stats;
        let dt = now.duration_since(s.last).as_secs_f64().max(1e-3);
        s.requests = self.shared.requests.load(Ordering::Relaxed);
        let counts = (s.requests, s.acts, s.waits, s.views, self.eng.seq());
        let rate = |a: u64, b: u64| ((a - b) as f64 / dt * 10.0).round() / 10.0;
        let ms = |v: Option<u64>| v.map_or(0.0, |us| us as f64 / 1000.0);
        let line = json!({
            "t": self.clock.now(), "state": self.eng.state().as_str(), "gameMs": self.eng.now(),
            "requestsPerS": rate(counts.0, s.last_counts.0), "actionsPerS": rate(counts.1, s.last_counts.1),
            "waitsPerS": rate(counts.2, s.last_counts.2), "viewsPerS": rate(counts.3, s.last_counts.3),
            "inputsPerS": rate(counts.4, s.last_counts.4),
            "actP50Ms": ms(pct(&mut s.act_us, 0.5)), "actP95Ms": ms(pct(&mut s.act_us, 0.95)),
            "loopLagP95Ms": ms(pct(&mut s.lag_us, 0.95)), "loopLagMaxMs": ms(s.lag_us.iter().max().copied()),
            "waiters": self.waiters.values().map(Vec::len).sum::<usize>(), "held": self.held.len(),
            "inputs": self.eng.seq(), "events": self.eng.cursor(),
        });
        let ok = serde_json::to_writer(&mut s.w, &line).is_ok() &&
            s.w.write_all(b"\n").is_ok() &&
            s.w.flush().is_ok();
        if !ok {
            tracing::warn!("stats.jsonl: write failed");
        }
        s.last_counts = counts;
        s.act_us.clear();
        s.lag_us.clear();
        s.last = now;
        s.next = now + STATS_EVERY;
    }
}

fn pct(v: &mut [u64], q: f64) -> Option<u64> {
    if v.is_empty() {
        return None;
    }
    v.sort_unstable();
    Some(v[((q * v.len() as f64) as usize).min(v.len() - 1)])
}
