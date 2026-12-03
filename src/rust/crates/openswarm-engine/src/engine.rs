//! The engine: budgets, rates, channels, timers, the input log and the event stream, around one
//! world. A port of the lab's `tasks/engine.py` with the same semantics, operation for operation.
//!
//! Pure and deterministic: no clock, no file. The caller passes the arena time of every input
//! (whole ms) and receives the input records and events through [`Sinks`], in order, on its own
//! thread. Feeding the stored inputs to a fresh engine with the same config reproduces every event
//! and every score ([`crate::replay`]).

use std::{
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet, BinaryHeap},
    sync::{Arc, Mutex},
};

use openswarm_proto::{Event, Input};
use serde_json::{json, Map, Value};

use crate::{
    channels::{sanitise, Channels},
    config::expand,
    frames::{self, Offer, Throttle},
    py::{py_float_of, py_int, py_repr_str, py_str, round1, take_chars, truthy},
    world::{ActOutcome, Effect, StateAnswer, Wake, World, WorldError, WorldInfo, WorldResult},
    EngineError,
};

/// Most keys an action body may have.
pub const MAX_BODY_KEYS: usize = 8;
/// Messages a view shows (the newest); [`Engine::messages`] pages the whole inbox.
pub const PREVIEW: usize = 10;
/// Messages per page by default ...
pub const PAGE: i64 = 50;
/// ... and at most.
pub const PAGE_MAX: i64 = 200;
/// Text per page at most (a page always holds at least one message).
pub const PAGE_CHARS: usize = 12000;
/// Keys of an accepted action's reply that the engine owns; a world's fields never replace them.
const REPLY_KEYS: &[&str] = &["ok", "actionsLeft", "cursor", "heldMs"];

/// The input sink could not make an input durable (a failed write, fsync or Witness
/// acknowledgment): the engine applies nothing for that input and refuses every later one. It
/// carries the message and, when it came from a typed error (the file log's `DurabilityError`, a
/// Witness's `WitnessError`), that error as its `source()`, so a sink is `|i|
/// log.append(i).map_err(SinkError::from_error)` whatever the log is.
#[derive(Debug, Clone)]
pub struct SinkError {
    message: String,
    source: Option<Arc<dyn std::error::Error + Send + Sync + 'static>>,
}

impl SinkError {
    /// A sink error with a message only.
    pub fn new(message: impl Into<String>) -> SinkError {
        SinkError { message: message.into(), source: None }
    }

    /// A sink error from a typed error, kept as the `source()`.
    pub fn from_error(e: impl std::error::Error + Send + Sync + 'static) -> SinkError {
        SinkError { message: e.to_string(), source: Some(Arc::new(e)) }
    }

    /// The message.
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl PartialEq for SinkError {
    fn eq(&self, other: &Self) -> bool {
        self.message == other.message
    }
}

impl std::fmt::Display for SinkError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for SinkError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.source.as_deref().map(|e| e as &(dyn std::error::Error + 'static))
    }
}

/// An input the sink made durable, not yet committed to the engine's counters.
#[derive(Debug, Clone, Copy)]
struct Reserved {
    seq: u64,
    t: i64,
}

/// The input sink: called with every input record **before** it is applied; `Err` means the input
/// is not durable, and the engine then changes no state for it (the durable-append-before-apply
/// seam, ADR `src/docs/RUST_RECORDING.md` §6).
pub type InputSink = Box<dyn FnMut(&Input) -> Result<(), SinkError> + Send>;

/// The event sink: called with every event, in order: one at a time, except that the score
/// events of one score pass arrive together (one slice), so a durable sink can commit them at once.
pub type EventSink = Box<dyn FnMut(&[Event]) + Send>;

/// Where inputs and events go, in order, as they happen.
pub struct Sinks {
    /// The input sink ([`InputSink`]).
    pub on_input: InputSink,
    /// The event sink ([`EventSink`]).
    pub on_event: EventSink,
}

impl Sinks {
    /// Sinks that drop everything.
    pub fn none() -> Self {
        Sinks { on_input: Box::new(|_| Ok(())), on_event: Box::new(|_| {}) }
    }
}

/// Sinks that keep every input and event in memory (tests, replay).
#[derive(Clone, Default)]
pub struct Recorder {
    inputs: Arc<Mutex<Vec<Input>>>,
    events: Arc<Mutex<Vec<Event>>>,
}

impl Recorder {
    /// An empty recorder.
    pub fn new() -> Self {
        Self::default()
    }

    /// Sinks that append to this recorder.
    pub fn sinks(&self) -> Sinks {
        let (i, e) = (self.inputs.clone(), self.events.clone());
        Sinks {
            on_input: Box::new(move |r| {
                i.lock().unwrap_or_else(|p| p.into_inner()).push(r.clone());
                Ok(())
            }),
            on_event: Box::new(move |r| {
                e.lock().unwrap_or_else(|p| p.into_inner()).extend_from_slice(r)
            }),
        }
    }

    /// Every input so far.
    pub fn inputs(&self) -> Vec<Input> {
        self.inputs.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    /// Every event so far.
    pub fn events(&self) -> Vec<Event> {
        self.events.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }
}

/// Where the game is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    /// Not open yet.
    Waiting,
    /// Open: actions are applied.
    Open,
    /// Closed for good.
    Closed,
}

impl State {
    /// `waiting`, `open` or `closed`.
    pub fn as_str(self) -> &'static str {
        match self {
            State::Waiting => "waiting",
            State::Open => "open",
            State::Closed => "closed",
        }
    }
}

/// `{id: rank}`, 1 is best; equal scores share a rank (the rank of the first of them).
pub fn ranks(scores: &[(String, i64)]) -> BTreeMap<String, i64> {
    let mut order: Vec<i64> = scores.iter().map(|(_, v)| *v).collect();
    order.sort_unstable_by(|a, b| b.cmp(a));
    let mut first: BTreeMap<i64, i64> = BTreeMap::new();
    for (i, v) in order.iter().enumerate() {
        first.entry(*v).or_insert(i as i64 + 1);
    }
    scores.iter().map(|(a, v)| (a.clone(), first[v])).collect()
}

#[derive(Debug, Clone)]
struct AgentState {
    used: i64,
    refused: i64,
    said: i64,
    bucket: (f64, i64),
    say_bucket: (f64, i64),
    inbox: Vec<Arc<Value>>,
    inbox_n: Vec<i64>,
    delivered: i64,
    evicted: i64,
    first_action_ms: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum TimerKind {
    Close,
    Standings,
    Frame,
    World(String),
}

#[derive(Debug, Clone)]
struct Timer {
    due: i64,
    n: u64,
    kind: TimerKind,
    payload: Value,
}

impl PartialEq for Timer {
    fn eq(&self, o: &Self) -> bool {
        (self.due, self.n) == (o.due, o.n)
    }
}
impl Eq for Timer {}
impl PartialOrd for Timer {
    fn partial_cmp(&self, o: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(o))
    }
}
impl Ord for Timer {
    fn cmp(&self, o: &Self) -> std::cmp::Ordering {
        (self.due, self.n).cmp(&(o.due, o.n))
    }
}

/// `(scores in agent order, ranks, team scores, team ranks)`.
type Standing =
    (Vec<(String, i64)>, BTreeMap<String, i64>, BTreeMap<String, i64>, BTreeMap<String, i64>);

/// The engine around one world. See the module docs.
pub struct Engine {
    config: Map<String, Value>,
    world: Box<dyn World>,
    info: WorldInfo,
    task: String,
    params: Map<String, Value>,
    agents: Vec<String>,
    index: BTreeMap<String, usize>,
    teams: Vec<(String, Vec<String>)>,
    team_of: BTreeMap<String, String>,
    seed: Value,
    sinks: Sinks,
    /// Events held while one `scoreEvents` effect emits, delivered to the sink together.
    batch: Option<Vec<Event>>,
    frames: Throttle,
    frame_timer_at: Option<i64>,
    frame_refused_said: bool,
    budget: Map<String, Value>,
    actions_budget: i64,
    per_second: f64,
    burst: f64,
    channels: Channels,
    duration_ms: i64,
    standings_ms: i64,
    state: State,
    opened: Option<i64>,
    last_t: i64,
    seq: u64,
    cursor: u64,
    timers: BinaryHeap<Reverse<Timer>>,
    timer_n: u64,
    per: Vec<AgentState>,
    msg_n: i64,
    changed: BTreeMap<(String, String), u64>,
    woken: BTreeSet<(String, String)>,
    last_scores: BTreeMap<String, (i64, i64)>,
    close_reason: Option<String>,
    closed_ms: Option<i64>,
    now: i64,
    standing: Option<(u64, Standing)>,
    failed: Option<String>,
    /// The input sink failed: no input is applied from then on.
    halted: Option<SinkError>,
    /// An input recorded (durable) but not yet committed: its `seq` is taken while the timers due
    /// before it fire.
    reserved: Option<u64>,
    good_scores: BTreeMap<String, i64>,
    final_cache: Option<Value>,
    /// Actions the world accepted: the world's move number `n` of its state record.
    moves: u64,
}

fn config_err(what: &str) -> EngineError {
    EngineError::Config(what.to_string())
}

impl Engine {
    /// A new engine for `config` (short forms are expanded) around `world`, which is greeted
    /// (`hello`) and set up. Fails on a bad config or a world that cannot say hello; a world
    /// that fails in `setup` leaves the game closed.
    pub fn new(
        config: &Value,
        mut world: Box<dyn World>,
        sinks: Sinks,
    ) -> Result<Engine, EngineError> {
        let config = expand(config)?;
        let agents: Vec<String> = config["agents"]
            .as_array()
            .map(|a| a.iter().map(py_str).collect())
            .ok_or_else(|| config_err("agents must be a list"))?;
        let mut index = BTreeMap::new();
        for (i, a) in agents.iter().enumerate() {
            index.entry(a.clone()).or_insert(i);
        }
        let mut teams: Vec<(String, Vec<String>)> = Vec::new();
        match config.get("teams") {
            None | Some(Value::Null) => {}
            Some(Value::Object(m)) => {
                for (t, members) in m {
                    let members = members
                        .as_array()
                        .ok_or_else(|| config_err("a team is a list of agent ids"))?
                        .iter()
                        .map(py_str)
                        .collect();
                    teams.push((t.clone(), members));
                }
            }
            Some(_) => return Err(config_err("teams must be an object, \"KxN\" or \"all\"")),
        }
        let mut team_of = BTreeMap::new();
        for (t, m) in &teams {
            for a in m {
                team_of.insert(a.clone(), t.clone());
            }
        }
        let info = world.hello(&config).map_err(|e| EngineError::World(e.0))?;
        if info.scale < 1 {
            return Err(EngineError::World("scale must be at least 1".into()));
        }
        let task = match config.get("task") {
            Some(v) if !v.is_null() => py_str(v),
            _ => info.name.clone(),
        };
        let mut params = info.defaults.clone();
        if let Some(Value::Object(p)) = config.get("params") {
            for (k, v) in p {
                params.insert(k.clone(), v.clone());
            }
        }
        let mut budget = info.budget.clone();
        if let Some(Value::Object(b)) = config.get("budget") {
            for (k, v) in b {
                budget.insert(k.clone(), v.clone());
            }
        }
        let actions_budget = budget
            .get("actions")
            .and_then(py_int)
            .ok_or_else(|| config_err("budget.actions must be a whole number"))?;
        let per_second = budget
            .get("perSecond")
            .and_then(py_float_of)
            .ok_or_else(|| config_err("budget.perSecond must be a number"))?;
        let burst = budget
            .get("burst")
            .and_then(py_float_of)
            .ok_or_else(|| config_err("budget.burst must be a number"))?;
        let mut channel_cfg = info.channels.clone();
        match config.get("channels") {
            None | Some(Value::Null) => {}
            Some(Value::Object(c)) => {
                for (k, v) in c {
                    channel_cfg.insert(k.clone(), v.clone());
                }
            }
            Some(_) => return Err(config_err("channels must be an object")),
        }
        let channels = Channels::new(Some(&Value::Object(channel_cfg)), &agents, &teams)?;
        let secs = |k: &str, d: f64| -> Result<i64, EngineError> {
            let s = match config.get(k) {
                None => d,
                Some(v) => {
                    py_float_of(v).ok_or_else(|| config_err(&format!("{k} must be a number")))?
                }
            };
            Ok((s * 1000.0) as i64)
        };
        let duration_ms = secs("durationS", 600.0)?;
        let standings_ms = secs("standingsEveryS", 10.0)?;
        let per = agents
            .iter()
            .map(|_| AgentState {
                used: 0,
                refused: 0,
                said: 0,
                bucket: (burst, 0),
                say_bucket: (channels.burst, 0),
                inbox: Vec::new(),
                inbox_n: Vec::new(),
                delivered: 0,
                evicted: 0,
                first_action_ms: None,
            })
            .collect();
        let seed = config.get("seed").cloned().unwrap_or(json!(0));
        let mut eng = Engine {
            world,
            info,
            task,
            params,
            index,
            teams,
            team_of,
            seed,
            sinks,
            batch: None,
            frames: Throttle::default(),
            frame_timer_at: None,
            frame_refused_said: false,
            budget,
            actions_budget,
            per_second,
            burst,
            channels,
            duration_ms,
            standings_ms,
            state: State::Waiting,
            opened: None,
            last_t: 0,
            seq: 0,
            cursor: 0,
            timers: BinaryHeap::new(),
            timer_n: 0,
            per,
            msg_n: 0,
            changed: BTreeMap::new(),
            woken: BTreeSet::new(),
            last_scores: BTreeMap::new(),
            close_reason: None,
            closed_ms: None,
            now: 0,
            standing: None,
            failed: None,
            halted: None,
            reserved: None,
            good_scores: agents.iter().map(|a| (a.clone(), 0)).collect(),
            final_cache: None,
            moves: 0,
            agents,
            config,
        };
        let r = eng.world.setup();
        eng.effects(r);
        if let Some(why) = eng.failed.clone() {
            eng.state = State::Closed;
            eng.close_reason = Some(format!("world failed: {why}"));
        }
        Ok(eng)
    }

    // --- world calls: a failure fails the world, and a failed world is never called again
    // ------------------------

    fn fail(&mut self, e: WorldError) {
        if self.failed.is_none() {
            self.failed = Some(take_chars(&e.0, 400));
        }
    }

    fn effects(&mut self, r: WorldResult<Vec<Effect>>) {
        match r {
            Ok(fx) => self.apply(fx),
            Err(e) => self.fail(e),
        }
    }

    fn apply(&mut self, fx: Vec<Effect>) {
        for e in fx {
            match e {
                Effect::Emit { actor, kind, data, wake } => {
                    self.emit(&actor, &kind, data, &wake, None);
                }
                Effect::Post { actor, type_, summary, data, wake } => {
                    self.post(&actor, &type_, &summary, data, &wake)
                }
                Effect::At { t, kind, payload } => self.at(t, TimerKind::World(kind), payload),
                Effect::ScoreEvents { who } => self.score_events(who.as_deref()),
                Effect::Frame { actor, frame } => self.emit_frame(&actor, &frame),
            }
        }
    }

    fn w_settle(&mut self, g: i64) {
        if self.failed.is_none() {
            let r = self.world.settle(g);
            self.effects(r);
        }
    }

    fn w_close(&mut self, g: i64) {
        if self.failed.is_none() {
            let r = self.world.close(g);
            self.effects(r);
        }
    }

    /// The world's scores in agent order (missing agents count 0); the last good ones once the
    /// world has failed.
    fn w_scores(&mut self) -> Vec<(String, i64)> {
        if self.failed.is_none() {
            match self.world.scores() {
                Ok(s) => match self.team_overflow(&s) {
                    // a team total must fit the engine's arithmetic: one that would not fails the
                    // world
                    Some(team) => self.fail(WorldError(format!(
                        "the scores of team {team} overflow a whole number"
                    ))),
                    None => {
                        for a in &self.agents {
                            self.good_scores.insert(a.clone(), s.get(a).copied().unwrap_or(0));
                        }
                    }
                },
                Err(e) => self.fail(e),
            }
        }
        self.agents
            .iter()
            .map(|a| (a.clone(), self.good_scores.get(a).copied().unwrap_or(0)))
            .collect()
    }

    /// Close the game if the world failed during the operation that just ran (a logged `close`
    /// input, so a replay whose world fails the same way, or a live run that recorded it,
    /// closes at the same point). A game already closed for another reason takes the failure as
    /// its reason, again with a logged `close` input (which a replay feeds back
    /// through [`Engine::close`]).
    fn close_if_failed(&mut self, t: i64) {
        let Some(why) = self.failed.clone() else { return };
        let why = format!("world failed: {why}");
        match self.state {
            State::Open => {
                let t = t.max(self.last_t);
                if self.input(t, "close", None, None, Some(&why)).is_err() {
                    return; // not recorded: nothing is applied; the server stops on the sink's
                            // failure
                }
                self.do_close(t, &why, false);
            }
            State::Waiting => {
                self.state = State::Closed;
                self.close_reason = Some(why);
            }
            State::Closed => {
                if self.close_reason.as_deref() != Some(why.as_str()) {
                    let t = t.max(self.last_t);
                    if self.input(t, "close", None, None, Some(&why)).is_err() {
                        return;
                    }
                    self.close_reason = Some(why);
                }
            }
        }
    }

    /// Run a read that may call the world; if the world fails in it, close the game (or take the
    /// failure as the closed game's reason) and run the read again, so the answer is the closed
    /// game's, not a stale one.
    fn read<T>(&mut self, t: i64, f: impl Fn(&mut Self) -> T) -> T {
        let was_ok = self.failed.is_none();
        let out = f(self);
        if was_ok && self.failed.is_some() {
            self.close_if_failed(t);
            return f(self);
        }
        out
    }

    // --- helpers a world uses (through effects)
    // ----------------------------------------------------------------------

    fn at(&mut self, game_ms: i64, kind: TimerKind, payload: Value) {
        self.timer_n += 1;
        self.timers.push(Reverse(Timer { due: game_ms, n: self.timer_n, kind, payload }));
    }

    fn emit(&mut self, actor: &str, kind: &str, data: Value, wake: &[Wake], reason: Option<&str>) {
        self.cursor += 1;
        let e = Event {
            n: self.cursor,
            seq: self.seq,
            t: self.now,
            actor: actor.to_string(),
            kind: kind.to_string(),
            data,
            reason: reason.filter(|r| !r.is_empty()).map(str::to_string),
        };
        for (who, topic) in wake {
            self.changed.insert((who.clone(), topic.clone()), self.cursor);
            self.woken.insert((who.clone(), topic.clone()));
        }
        match self.batch.as_mut() {
            Some(b) => b.push(e),
            None => (self.sinks.on_event)(std::slice::from_ref(&e)),
        }
    }

    fn post(
        &mut self,
        actor: &str,
        type_: &str,
        summary: &str,
        data: Map<String, Value>,
        wake: &[Wake],
    ) {
        let mut d = Map::new();
        d.insert("type".into(), type_.into());
        d.insert("move".into(), summary.into());
        for (k, v) in data {
            d.insert(k, v);
        }
        self.emit(actor, "task.post", Value::Object(d), wake, None);
    }

    fn emit_frame(&mut self, actor: &str, frame: &Value) {
        let why = match frames::check(frame) {
            Ok(clean) => match self.frames.offer(self.now, actor, clean.clone()) {
                Offer::Now => {
                    self.emit(actor, frames::KIND, clean, &[], None);
                    return;
                }
                Offer::Wait => {
                    self.frame_timer();
                    return;
                }
                Offer::Dropped(why) => why,
            },
            Err(why) => why,
        };
        if !self.frame_refused_said {
            self.frame_refused_said = true;
            let id = match frame {
                Value::Object(m) => py_str(m.get("id").unwrap_or(&Value::Null)),
                _ => String::new(),
            };
            self.emit(
                "arena",
                "task.frame.dropped",
                json!({"why": take_chars(&why, 200), "frameId": take_chars(&id, 64)}),
                &[],
                None,
            );
        }
    }

    fn frame_timer(&mut self) {
        if let Some(slot) = self.frames.slot() &&
            self.state == State::Open &&
            self.frame_timer_at != Some(slot)
        {
            self.frame_timer_at = Some(slot);
            self.at(slot, TimerKind::Frame, Value::Null);
        }
    }

    fn frames_due(&mut self, g: i64) {
        if self.frame_timer_at != Some(g) {
            return; // an older `_frame` timer, already replaced by a later slot
        }
        self.frame_timer_at = None;
        for (actor, frame) in self.frames.due(g) {
            self.emit(&actor, frames::KIND, frame, &[], None);
        }
        self.frame_timer();
    }

    fn score_events(&mut self, who: Option<&[String]>) {
        let scale = self.info.scale as f64;
        let scores = self.w_scores();
        let rk = ranks(&scores);
        let all: Vec<String>;
        let list: &[String] = match who {
            Some(w) => w,
            None => {
                all = self.agents.clone();
                &all
            }
        };
        // one slice for the sink: no world call happens between these events, and at 200 agents
        // one effect can emit 200 of them (#12)
        self.batch = Some(Vec::new());
        for a in list {
            let Some(i) = self.index.get(a).copied() else { continue };
            let (s, r) = (scores[i].1, rk[a]);
            if who.is_some() || self.last_scores.get(a) != Some(&(s, r)) {
                self.last_scores.insert(a.clone(), (s, r));
                self.emit(
                    a,
                    "score",
                    json!({"value": s as f64 / scale, "rank": r, "units": s}),
                    &[],
                    None,
                );
            }
        }
        if let Some(b) = self.batch.take() &&
            !b.is_empty()
        {
            (self.sinks.on_event)(&b);
        }
    }

    /// The first team whose total of these scores does not fit an `i64`, if any.
    fn team_overflow(&self, scores: &BTreeMap<String, i64>) -> Option<String> {
        self.teams.iter().find_map(|(t, m)| {
            let total = m
                .iter()
                .try_fold(0i64, |acc, a| acc.checked_add(scores.get(a).copied().unwrap_or(0)));
            total.is_none().then(|| t.clone())
        })
    }

    /// Team totals. The scores were checked by [`Self::w_scores`] to fit; saturating keeps a panic
    /// impossible anyway.
    fn team_scores(&self, scores: &[(String, i64)]) -> BTreeMap<String, i64> {
        let by: BTreeMap<&str, i64> = scores.iter().map(|(a, s)| (a.as_str(), *s)).collect();
        self.teams
            .iter()
            .map(|(t, m)| {
                (
                    t.clone(),
                    m.iter().fold(0i64, |acc, a| {
                        acc.saturating_add(by.get(a.as_str()).copied().unwrap_or(0))
                    }),
                )
            })
            .collect()
    }

    fn scaled(&self, m: &BTreeMap<String, i64>) -> Map<String, Value> {
        m.iter().map(|(k, v)| (k.clone(), json!(*v as f64 / self.info.scale as f64))).collect()
    }

    // --- inputs
    // ------------------------------------------------------------------------------------------------------

    /// Record one input through the sink **before** anything is applied for it: the candidate
    /// record is built from the counters as they are, the sink makes it durable, and only then
    /// is it committed ([`Engine::commit`]). `Err`: the input is not durable; nothing changed
    /// and the engine is halted (every later input is refused the same way). A record made
    /// while another is reserved takes the next sequence number after it.
    fn record(
        &mut self,
        t: i64,
        kind: &str,
        agent: Option<&str>,
        body: Option<&Value>,
        why: Option<&str>,
        req: Option<&str>,
    ) -> Result<Reserved, SinkError> {
        if let Some(h) = &self.halted {
            return Err(SinkError::new(format!("not recorded (the engine is halted): {h}")));
        }
        let t = t.max(self.last_t);
        let seq = self.seq + 1 + u64::from(self.reserved.is_some());
        let rec = Input {
            seq,
            t,
            k: kind.to_string(),
            agent: agent.map(str::to_string),
            body: body.cloned(),
            why: why.filter(|w| !w.is_empty()).map(str::to_string),
            req: req.filter(|r| !r.is_empty()).map(str::to_string),
        };
        if let Err(e) = (self.sinks.on_input)(&rec) {
            self.halted = Some(e.clone());
            return Err(SinkError {
                message: format!("not recorded: {e}"),
                source: e.source.clone(),
            });
        }
        Ok(Reserved { seq, t })
    }

    /// Commit a recorded input: the counters move to it.
    fn commit(&mut self, r: Reserved) {
        self.last_t = self.last_t.max(r.t);
        self.seq = self.seq.max(r.seq);
        self.now = self.opened.map_or(0, |o| r.t - o);
    }

    /// Record and commit one input (no timers between). `Err` as [`Engine::record`].
    fn input(
        &mut self,
        t: i64,
        kind: &str,
        agent: Option<&str>,
        body: Option<&Value>,
        why: Option<&str>,
    ) -> Result<i64, SinkError> {
        let r = self.record(t, kind, agent, body, why, None)?;
        let t = r.t;
        self.commit(r);
        Ok(t)
    }

    /// Record an input, then fire the timers due before it (their events carry the sequence number
    /// before it, as the lab's engine orders them), then commit it. The timers thus apply only
    /// once the input that brought the engine to that time is durable (ADR
    /// `src/docs/RUST_RECORDING.md` §6). `Err` as [`Engine::record`].
    fn input_after_timers(
        &mut self,
        t: i64,
        kind: &str,
        agent: Option<&str>,
        body: Option<&Value>,
        why: Option<&str>,
        req: Option<&str>,
    ) -> Result<i64, SinkError> {
        let r = self.record(t, kind, agent, body, why, req)?;
        self.reserved = Some(r.seq);
        self.last_t = self.last_t.max(r.t);
        if self.state == State::Open {
            self.advance_inner(t);
        }
        self.reserved = None;
        let t = r.t;
        self.commit(r);
        Ok(t)
    }

    /// Why the engine refuses every input: the sink failed once (an input that was not made
    /// durable).
    pub fn halted(&self) -> Option<&SinkError> {
        self.halted.as_ref()
    }

    /// Open the game at arena time `t` (game time is `t - opened`). False if it is not waiting.
    pub fn open(&mut self, t: i64) -> bool {
        if self.state != State::Waiting {
            return false;
        }
        let t = t.max(self.last_t);
        // durable before applied: the open is recorded first, and nothing changes if it cannot be
        if self.input(t, "open", None, None, None).is_err() {
            return false;
        }
        self.opened = Some(t);
        self.now = 0;
        self.state = State::Open;
        self.at(self.duration_ms, TimerKind::Close, Value::Null);
        if self.standings_ms > 0 {
            self.at(self.standings_ms, TimerKind::Standings, Value::Null);
        }
        let data = json!({
            "type": "open", "move": "the game is open", "task": self.task, "agents": self.agents.len(),
            "teams": self.teams.len(), "durationS": self.duration_ms as f64 / 1000.0, "budget": self.budget,
            "channels": {"topology": self.channels.topology, "public": self.channels.public,
                         "messageBudget": self.channels.budget, "maxChars": self.channels.max_chars},
            "params": self.params, "seed": py_str(&self.seed),
        });
        self.emit("arena", "task.post", data, &[("*".into(), "open".into())], None);
        if self.failed.is_none() {
            let r = self.world.on_open(0);
            self.effects(r);
        }
        let all = self.agents.clone();
        self.score_events(Some(&all));
        self.close_if_failed(t);
        self.advance_inner(t);
        self.close_if_failed(t);
        true
    }

    /// Fire every timer due at or before arena time `t`.
    pub fn advance(&mut self, t: i64) {
        if self.halted.is_some() {
            return; // a halted engine does nothing further: no timer, no world call, no event
        }
        self.advance_inner(t);
        self.close_if_failed(t);
    }

    fn advance_inner(&mut self, t: i64) {
        if self.halted.is_some() {
            return; // a halted engine does nothing further: no timer, no world call, no event
        }
        let Some(opened) = self.opened.filter(|_| self.state == State::Open) else { return };
        let g = t - opened;
        while self.state == State::Open && self.timers.peek().is_some_and(|Reverse(x)| x.due <= g) {
            let Some(Reverse(timer)) = self.timers.pop() else { break };
            let due = timer.due;
            self.now = due;
            self.last_t = self.last_t.max(opened + due);
            match timer.kind {
                TimerKind::Close => self.do_close(opened + due, "time limit", true),
                TimerKind::Frame => self.frames_due(due),
                TimerKind::Standings => {
                    self.w_settle(due);
                    self.score_events(None);
                    if !self.teams.is_empty() {
                        let scores = self.w_scores();
                        let ts = self.team_scores(&scores);
                        let data = json!({"type": "teams", "move": "team standings", "scores": self.scaled(&ts)});
                        self.emit("arena", "task.post", data, &[], None);
                    }
                    self.at(due + self.standings_ms, TimerKind::Standings, Value::Null);
                }
                TimerKind::World(kind) => {
                    if self.failed.is_none() {
                        let r = self.world.on_timer(due, &kind, &timer.payload);
                        self.effects(r);
                    }
                }
            }
            // A world that failed on this timer closes the game here, before any later timer can
            // fire.
            self.close_if_failed(opened + due);
        }
        self.now = g.max(0);
    }

    /// Arena time of the next due timer, if the game is open and one is scheduled.
    pub fn next_timer(&self) -> Option<i64> {
        match (self.state, self.opened, self.timers.peek()) {
            (State::Open, Some(o), Some(Reverse(x))) => Some(o + x.due),
            _ => None,
        }
    }

    /// Arena time at which this agent's next action (or message, with `say`) would pass its rate.
    pub fn next_allowed(&self, agent: &str, t: i64, say: bool) -> i64 {
        let (Some(opened), Some(i), State::Open) =
            (self.opened, self.index.get(agent).copied(), self.state)
        else {
            return t;
        };
        let g = t - opened;
        let p = &self.per[i];
        let (tokens, last) = if say { p.say_bucket } else { p.bucket };
        let (rate, burst) = if say {
            (self.channels.rate, self.channels.burst)
        } else {
            (self.per_second, self.burst)
        };
        let tokens = burst.min(tokens + (g - last) as f64 * rate / 1000.0);
        if tokens >= 1.0 || rate <= 0.0 {
            return t;
        }
        t + ((1.0 - tokens) * 1000.0 / rate) as i64 + 1
    }

    fn take(bucket: &mut (f64, i64), g: i64, rate: f64, burst: f64) -> bool {
        bucket.0 = burst.min(bucket.0 + (g - bucket.1) as f64 * rate / 1000.0);
        bucket.1 = g;
        if bucket.0 >= 1.0 {
            bucket.0 -= 1.0;
            true
        } else {
            false
        }
    }

    /// Apply one action now. Always returns a reply object with `ok`.
    pub fn act(&mut self, t: i64, agent: &str, body: &Value) -> Value {
        self.act_for(t, agent, body, None)
    }

    /// [`Engine::act`] for an action that arrived under the edge's request id `req`
    /// ([`openswarm_proto::request_id`]): the input records it, nothing else reads it.
    pub fn act_for(&mut self, t: i64, agent: &str, body: &Value, req: Option<&str>) -> Value {
        let reply = self.act_inner(t, agent, body, req);
        self.close_if_failed(t);
        reply
    }

    fn act_inner(&mut self, t: i64, agent: &str, body: &Value, req: Option<&str>) -> Value {
        let body = match body {
            Value::Object(m) if m.len() <= MAX_BODY_KEYS => m.clone(),
            _ => {
                let mut m = Map::new();
                m.insert("a".into(), Value::Null);
                m
            }
        };
        let action = body.get("a").cloned().unwrap_or(Value::Null);
        // durable before applied: the act is recorded first; the timers due before it fire only
        // then
        if let Err(e) = self.input_after_timers(
            t,
            "act",
            Some(agent),
            Some(&Value::Object(body.clone())),
            None,
            req,
        ) {
            // not durable: nothing is applied, no timer fired, no budget or bucket is touched, the
            // reply is never ok
            return json!({"ok": false, "error": e.to_string(), "cursor": self.cursor});
        }
        let g = self.now;
        let idx = self.index.get(agent).copied();
        let mut why: Option<String> = match (idx, self.state, &action) {
            (None, _, _) => Some("unknown agent".into()),
            (_, State::Waiting, _) => Some("the game has not opened yet; wait on \"open\"".into()),
            (_, State::Closed, _) => Some("the game is closed".into()),
            (_, _, a) if !a.is_string() => {
                Some("the body must be a JSON object with \"a\": the action name".into())
            }
            _ => None,
        };
        let name = action.as_str().unwrap_or_default().to_string();
        if let (None, Some(i)) = (&why, idx) {
            if name == "say" {
                return self.say(g, i, agent, &body);
            }
            if !self.info.actions.contains_key(&name) {
                let mut names: Vec<String> = self.info.actions.keys().cloned().collect();
                if self.channels.on {
                    names.push("say".into());
                }
                why = Some(format!(
                    "unknown action {}; actions: {}",
                    py_repr_str(&take_chars(&name, 24)),
                    names.join(", ")
                ));
            } else if self.per[i].used >= self.actions_budget {
                why = Some(format!("your action budget ({}) is spent", self.actions_budget));
            } else if !Self::take(&mut self.per[i].bucket, g, self.per_second, self.burst) {
                why = Some(format!(
                    "too fast: at most {} actions per second (burst {})",
                    py_str(&self.budget["perSecond"]),
                    py_str(&self.budget["burst"])
                ));
            } else if let Some(f) = &self.failed {
                why = Some(format!("the world has failed: {f}"));
            } else {
                match self.world.act(g, agent, &name, &body) {
                    Ok((ActOutcome::Accepted(out), fx)) => {
                        self.moves += 1;
                        self.apply(fx);
                        let p = &mut self.per[i];
                        p.used += 1;
                        p.first_action_ms.get_or_insert(g);
                        let mut reply = Map::new();
                        reply.insert("ok".into(), true.into());
                        reply.insert("actionsLeft".into(), (self.actions_budget - p.used).into());
                        for (k, v) in out {
                            if !REPLY_KEYS.contains(&k.as_str()) {
                                reply.insert(k, v);
                            }
                        }
                        reply.insert("cursor".into(), self.cursor.into());
                        return Value::Object(reply);
                    }
                    Ok((ActOutcome::Refused(r), fx)) => {
                        self.apply(fx);
                        why = Some(r);
                    }
                    Err(e) => {
                        self.fail(e);
                        why = Some(format!(
                            "the world has failed: {}",
                            self.failed.clone().unwrap_or_default()
                        ));
                    }
                }
            }
        }
        self.refuse(agent, &action, why.unwrap_or_default())
    }

    fn refuse(&mut self, agent: &str, action: &Value, why: String) -> Value {
        let idx = self.index.get(agent).copied();
        if let Some(i) = idx {
            self.per[i].refused += 1;
        }
        let type_ = if action.is_null() {
            Value::Null
        } else {
            Value::String(take_chars(&py_str(action), 24))
        };
        let so_far = idx.map_or(0, |i| self.per[i].refused);
        let actor = if idx.is_some() { agent } else { "arena" };
        self.emit(
            actor,
            "task.refused",
            json!({"type": type_, "why": why, "refusedSoFar": so_far}),
            &[],
            Some(&why),
        );
        json!({"ok": false, "error": why, "cursor": self.cursor})
    }

    fn say(&mut self, g: i64, i: usize, agent: &str, body: &Map<String, Value>) -> Value {
        let say = json!("say");
        if !self.channels.on {
            return self.refuse(agent, &say, "there are no channels in this game".into());
        }
        if self.per[i].said >= self.channels.budget {
            let why = format!("your message budget ({}) is spent", self.channels.budget);
            return self.refuse(agent, &say, why);
        }
        let text = sanitise(
            body.get("text").and_then(Value::as_str).unwrap_or_default(),
            self.channels.max_chars,
        );
        if text.is_empty() {
            return self.refuse(
                agent,
                &say,
                "a message needs \"text\" with some plain characters".into(),
            );
        }
        let to = body.get("to").and_then(Value::as_str).unwrap_or_default();
        let (channel, recipients) = match self.channels.route(agent, to) {
            Ok(r) => r,
            Err(why) => return self.refuse(agent, &say, why),
        };
        let (rate, burst) = (self.channels.rate, self.channels.burst);
        if !Self::take(&mut self.per[i].say_bucket, g, rate, burst) {
            let why = format!(
                "too fast: at most one message every {} seconds (burst {})",
                fmt_g(1.0 / rate),
                burst as i64
            );
            return self.refuse(agent, &say, why);
        }
        self.per[i].said += 1;
        self.msg_n += 1;
        let msg = Arc::new(
            json!({"n": self.msg_n, "from": agent, "channel": channel, "untrustedText": text}),
        );
        let mut dropped = 0;
        let keep = self.channels.keep;
        for r in &recipients {
            let Some(j) = self.index.get(r).copied() else { continue };
            let p = &mut self.per[j];
            p.inbox.push(msg.clone());
            p.inbox_n.push(self.msg_n);
            p.delivered += 1;
            if keep.is_some_and(|k| p.inbox.len() > k) {
                p.inbox.remove(0);
                p.inbox_n.remove(0);
                p.evicted += 1;
                dropped += 1;
            }
        }
        let left = self.channels.budget - self.per[i].said;
        let to_v = if recipients.len() <= 12 {
            json!(recipients)
        } else {
            json!({"count": recipients.len()})
        };
        let wake: Vec<Wake> =
            recipients.iter().map(|r| (r.clone(), "messages".to_string())).collect();
        let data = json!({"type": "msg", "channel": channel, "to": to_v, "text": text, "chars": text.chars().count(),
                          "msg": self.msg_n, "messagesLeft": left});
        self.emit(agent, "task.post", data, &wake, None);
        if dropped > 0 {
            // loss is never silent: a declared inbox cap that drops messages says so in the record
            let evicted: i64 = self.per.iter().map(|p| p.evicted).sum();
            let data = json!({
                "type": "evicted",
                "move": format!("{} inbox{} full (cap {}): oldest message dropped", dropped,
                                if dropped == 1 { "" } else { "es" }, keep.unwrap_or(0)),
                "msg": self.msg_n, "agents": dropped, "messagesEvicted": evicted,
            });
            self.emit("arena", "task.post", data, &[], None);
        }
        json!({"ok": true, "delivered": recipients.len(), "messagesLeft": left, "cursor": self.cursor})
    }

    /// Close the game at arena time `t` (an operator's close, logged as an input). False if it was
    /// not open; a game still waiting is closed without an input. On a closed game, a reason
    /// `world failed: <why>` (a recorded failure after the close, fed back by a replay) fails
    /// the world and becomes the reason; any other reason does nothing.
    pub fn close(&mut self, t: i64, why: &str) -> bool {
        if self.state != State::Open {
            match self.state {
                State::Waiting => {
                    self.state = State::Closed;
                    self.close_reason = Some(why.to_string());
                }
                _ => {
                    if let Some(f) = why.strip_prefix("world failed: ") &&
                        self.failed.is_none()
                    {
                        self.fail(WorldError(f.to_string()));
                        self.close_if_failed(t);
                    }
                }
            }
            return false;
        }
        if self.halted.is_some() {
            return false; // a halted engine does nothing further
        }
        // the timers due before the close fire first (each a time-derived step; a failing one
        // records its own close input, gated): a close that arrives after the game ended is
        // not an input, as the lab's engine has it
        self.advance_inner(t);
        if self.state != State::Open {
            self.close_if_failed(t);
            return false;
        }
        if self.failed.is_some() {
            self.close_if_failed(t);
            return false;
        }
        // durable before applied: the close is recorded, then the world is told
        let Ok(t) = self.input(t, "close", None, None, Some(why)) else {
            return false;
        };
        self.do_close(t, why, true);
        true
    }

    /// Close the game. `log_failure`: a world that fails while closing logs a `close` input whose
    /// reason is the failure, as every world failure does (SPEC §4.3), even after an operator's
    /// close input; false only when the close is itself a failure's, already logged.
    fn do_close(&mut self, t: i64, why: &str, log_failure: bool) {
        let g = t - self.opened.unwrap_or(t);
        self.now = g;
        let was_ok = self.failed.is_none();
        let mut log_failure = log_failure && was_ok;
        self.w_settle(g);
        self.w_close(g);
        self.w_scores();
        let why = match &self.failed {
            Some(f) if was_ok => {
                let failed = format!("world failed: {f}");
                if log_failure {
                    // the world failed inside its own close: the failure is recorded as the close's
                    // reason; if that record cannot be made the engine is
                    // halted and the server stops (the close completes in
                    // memory only, nothing is published) and the reason stays the one that was
                    // recorded
                    log_failure = false;
                    match self.input(t, "close", None, None, Some(&failed)) {
                        Ok(_) => failed,
                        Err(_) => why.to_string(),
                    }
                } else {
                    failed
                }
            }
            _ => why.to_string(),
        };
        let why = why.as_str();
        for (actor, frame) in self.frames.flush(g) {
            self.emit(&actor, frames::KIND, frame, &[], None);
        }
        self.state = State::Closed;
        self.close_reason = Some(why.to_string());
        self.closed_ms = Some(g);
        let all = self.agents.clone();
        self.score_events(Some(&all));
        let standings: Vec<Value> = self.standings_inner().into_iter().take(10).collect();
        let scores = self.w_scores();
        let ts = self.team_scores(&scores);
        let teams = if ts.is_empty() { Value::Null } else { Value::Object(self.scaled(&ts)) };
        let data = json!({"type": "close", "move": format!("the game is closed: {why}"), "gameSeconds": g as f64 / 1000.0,
                          "standings": standings, "teams": teams});
        self.emit("arena", "task.post", data, &[("*".into(), "closed".into())], None);
        if let Some(f) = self.failed.as_ref().filter(|_| was_ok) {
            // The world answered settle and close but failed on a later read: the reason is still
            // the failure.
            let why = format!("world failed: {f}");
            if log_failure && self.input(t, "close", None, None, Some(&why)).is_err() {
                return; // not recorded: the close reason stays as it was; the server stops on the
                        // sink's failure
            }
            self.close_reason = Some(why);
        }
    }

    // --- reads ---------------------------------------------------------------------------------------------------------

    /// `[{id, score, rank}]` sorted by rank, then id. A world that fails to answer its scores
    /// closes the game.
    pub fn standings(&mut self) -> Vec<Value> {
        let t = self.last_t;
        self.read(t, Self::standings_inner)
    }

    fn standings_inner(&mut self) -> Vec<Value> {
        let scores = self.w_scores();
        let rk = ranks(&scores);
        let mut rows: Vec<(i64, String, i64)> =
            scores.iter().map(|(a, s)| (rk[a], a.clone(), *s)).collect();
        rows.sort();
        let scale = self.info.scale as f64;
        rows.into_iter()
            .map(|(r, a, s)| json!({"id": a, "score": s as f64 / scale, "rank": r}))
            .collect()
    }

    /// How many messages to this agent are numbered after `since` (a message cursor: the last `n`
    /// it read).
    pub fn unread(&self, agent: &str, since: i64) -> usize {
        let Some(&i) = self.index.get(agent) else { return 0 };
        let ns = &self.per[i].inbox_n;
        ns.len() - ns.partition_point(|n| *n <= since)
    }

    /// A page of this agent's inbox: the messages numbered after `since`, oldest first, optionally
    /// only those from one sender or on one channel (`team` matches every `team:<id>`).
    /// `{messages, more, next, unread, received, evicted}`: `next` is the `since` of the
    /// following page. Reads change nothing.
    pub fn messages(
        &self,
        agent: &str,
        since: i64,
        limit: i64,
        sender: Option<&str>,
        channel: Option<&str>,
    ) -> Value {
        let (box_, ns, delivered, evicted): (&[Arc<Value>], &[i64], i64, i64) =
            match self.index.get(agent) {
                Some(&i) => {
                    let p = &self.per[i];
                    (&p.inbox, &p.inbox_n, p.delivered, p.evicted)
                }
                None => (&[], &[], 0, 0),
            };
        let since = since.max(0);
        let limit = limit.clamp(1, PAGE_MAX) as usize;
        let start = ns.partition_point(|n| *n <= since);
        let (mut out, mut chars, mut next, mut more): (Vec<&Value>, usize, i64, bool) =
            (Vec::new(), 0, since, false);
        let sender = sender.filter(|s| !s.is_empty());
        let channel = channel.filter(|s| !s.is_empty());
        for m in &box_[start..] {
            let n = m["n"].as_i64().unwrap_or(0);
            let ch = m["channel"].as_str().unwrap_or_default();
            if sender.is_some_and(|s| m["from"].as_str() != Some(s)) ||
                channel.is_some_and(|c| ch != c && !(c == "team" && ch.starts_with("team:")))
            {
                next = n;
                continue;
            }
            let len = m["untrustedText"].as_str().map_or(0, |s| s.chars().count());
            if !out.is_empty() && (out.len() >= limit || chars + len > PAGE_CHARS) {
                more = true;
                break;
            }
            out.push(&**m);
            chars += len;
            next = n;
        }
        if more && let Some(last) = out.last() {
            next = last["n"].as_i64().unwrap_or(next);
        }
        let unread = ns.len() - ns.partition_point(|n| *n <= next);
        json!({"messages": out, "more": more, "next": next, "unread": unread, "received": delivered,
               "evicted": evicted})
    }

    fn standing(&mut self) -> Standing {
        if let Some((at, s)) = &self.standing &&
            *at == self.cursor
        {
            return s.clone();
        }
        let scores = self.w_scores();
        let rk = ranks(&scores);
        let ts = if self.teams.is_empty() { BTreeMap::new() } else { self.team_scores(&scores) };
        let tv: Vec<(String, i64)> = ts.iter().map(|(k, v)| (k.clone(), *v)).collect();
        let trk = ranks(&tv);
        let s = (scores, rk, ts, trk);
        self.standing = Some((self.cursor, s.clone()));
        s
    }

    /// The agent's whole view at arena time `t`. `since_msg` is the agent's message cursor: the
    /// view then says how many messages it has not read (`unread`); `messages` is only the
    /// newest [`PREVIEW`]. The world's own view is merged in, but never replaces a key the
    /// engine wrote. Reads change nothing (unless the world fails in the read, which closes the
    /// game).
    pub fn view(&mut self, agent: &str, t: i64, since_msg: Option<i64>) -> Map<String, Value> {
        self.read(t, |e| e.view_inner(agent, t, since_msg))
    }

    fn view_inner(&mut self, agent: &str, t: i64, since_msg: Option<i64>) -> Map<String, Value> {
        let mut g = self.opened.map_or(0, |o| (t - o).max(0));
        let mut v = Map::new();
        v.insert("you".into(), agent.into());
        v.insert("task".into(), self.task.clone().into());
        v.insert("state".into(), self.state.as_str().into());
        v.insert("cursor".into(), self.cursor.into());
        let Some(i) = self.index.get(agent).copied() else { return v };
        if self.state == State::Waiting {
            return v;
        }
        g = g.min(self.closed_ms.unwrap_or(g));
        let scale = self.info.scale as f64;
        v.insert(
            "secondsLeft".into(),
            json!(round1((self.duration_ms - g).max(0) as f64 / 1000.0)),
        );
        v.insert("actionsLeft".into(), (self.actions_budget - self.per[i].used).into());
        let (scores, rk, ts, trk) = self.standing();
        v.insert("score".into(), json!(scores[i].1 as f64 / scale));
        v.insert("rank".into(), rk[agent].into());
        v.insert("of".into(), self.agents.len().into());
        if let Some(team) = self.team_of.get(agent) &&
            !self.teams.is_empty()
        {
            let members = self
                .teams
                .iter()
                .find(|(id, _)| id == team)
                .map(|(_, m)| m.clone())
                .unwrap_or_default();
            v.insert(
                "team".into(),
                json!({"id": team, "members": members, "score": ts.get(team).copied().unwrap_or(0) as f64 / scale,
                       "rank": trk.get(team).copied().unwrap_or(0), "of": ts.len()}),
            );
        }
        if self.channels.on {
            let p = &self.per[i];
            v.insert("messagesLeft".into(), (self.channels.budget - p.said).into());
            let unread = self.unread(agent, since_msg.unwrap_or(0));
            v.insert("unread".into(), unread.into());
            let from = p.inbox.len().saturating_sub(PREVIEW);
            v.insert(
                "messages".into(),
                Value::Array(p.inbox[from..].iter().map(|m| (**m).clone()).collect()),
            );
            if unread > PREVIEW || p.evicted > 0 {
                let mut note =
                    format!("messages shows the newest {PREVIEW} only; arena messages prints every unread one");
                if p.evicted > 0 {
                    note.push_str(&format!(" ({} dropped by the inbox cap)", p.evicted));
                }
                v.insert("messagesNote".into(), note.into());
            }
            v.insert("youMayWrite".into(), json!(self.channels.describe(agent)));
            v.insert("writeTo".into(), json!(self.channels.targets(agent)));
        }
        let own = if let Some(f) = &self.failed {
            let mut m = Map::new();
            m.insert("worldFailed".into(), f.clone().into());
            m
        } else {
            match self.world.view(g, agent) {
                Ok(m) => m,
                Err(e) => {
                    self.fail(e);
                    Map::new()
                }
            }
        };
        for (k, x) in own {
            if !v.contains_key(&k) {
                v.insert(k, x);
            }
        }
        if truthy(self.config.get("stubMoves")) && self.state == State::Open {
            let policy = self
                .config
                .get("policies")
                .and_then(|p| p.get(agent))
                .and_then(Value::as_str)
                .unwrap_or("greedy")
                .to_string();
            let mv = if self.failed.is_some() {
                None
            } else {
                match self.world.stub(g, agent, &v, &policy) {
                    Ok(m) => m,
                    Err(e) => {
                        self.fail(e);
                        None
                    }
                }
            };
            v.insert("stubMove".into(), mv.unwrap_or(Value::Null));
        }
        v
    }

    /// The topics (of those asked) that changed after event cursor `since`; empty means keep
    /// waiting. With a message cursor `since_msg`, `messages` is ready while any message after
    /// it is unread. A closed game always adds `closed`.
    pub fn wait_ready(
        &self,
        agent: &str,
        since: u64,
        topics: &[&str],
        since_msg: Option<i64>,
    ) -> Vec<String> {
        let team = self.team_of.get(agent).map(String::as_str);
        let mut hit: Vec<String> = Vec::new();
        for &topic in topics {
            let who: Vec<&str> = if topic != "team" {
                [Some(agent), Some("*"), team].into_iter().flatten().collect()
            } else {
                team.into_iter().collect()
            };
            let changed = who.iter().any(|w| {
                self.changed.get(&(w.to_string(), topic.to_string())).copied().unwrap_or(0) > since
            });
            if changed ||
                (topic == "messages" && since_msg.is_some_and(|s| self.unread(agent, s) > 0))
            {
                hit.push(topic.to_string());
            }
        }
        if self.state == State::Closed && !hit.iter().any(|h| h == "closed") {
            hit.push("closed".into());
        }
        hit
    }

    /// The final state: scores, ranks, books and the world's own figures (`task_final`), as the
    /// lab's `final()`. A world that fails to answer closes the game first, or, on a closed
    /// game, makes the failure its reason (so the final state says why).
    pub fn final_state(&mut self) -> Value {
        let t = self.last_t;
        self.read(t, Self::final_inner)
    }

    fn final_inner(&mut self) -> Value {
        let scores = self.w_scores();
        let rk = ranks(&scores);
        let task_final = if let Some(f) = &self.final_cache {
            f.clone()
        } else if self.failed.is_some() {
            json!({})
        } else {
            match self.world.final_state() {
                Ok(f) => {
                    if self.state == State::Closed {
                        self.final_cache = Some(f.clone());
                    }
                    f
                }
                Err(e) => {
                    self.fail(e);
                    json!({})
                }
            }
        };
        let per = |f: &dyn Fn(&AgentState) -> i64| -> Map<String, Value> {
            self.agents.iter().zip(&self.per).map(|(a, p)| (a.clone(), f(p).into())).collect()
        };
        let first: Map<String, Value> = self
            .agents
            .iter()
            .zip(&self.per)
            .filter_map(|(a, p)| p.first_action_ms.map(|g| (a.clone(), g.into())))
            .collect();
        let mut out = json!({
            "task": self.task, "state": self.state.as_str(), "closeReason": self.close_reason,
            "gameSeconds": self.closed_ms.unwrap_or(0) as f64 / 1000.0, "unit": self.info.unit, "scale": self.info.scale,
            "scores": scores.iter().map(|(a, s)| (a.clone(), json!(s))).collect::<Map<_, _>>(),
            "ranks": rk, "actionsUsed": per(&|p| p.used), "actionsRefused": per(&|p| p.refused),
            "messagesSent": per(&|p| p.said), "firstActionMs": first, "messagesDelivered": per(&|p| p.delivered),
            "messagesEvicted": per(&|p| p.evicted), "inboxCap": self.channels.keep, "budget": self.budget,
            "inputs": self.seq, "events": self.cursor, "task_final": task_final,
        });
        if !self.teams.is_empty() {
            let ts = self.team_scores(&scores);
            let tv: Vec<(String, i64)> = ts.iter().map(|(k, v)| (k.clone(), *v)).collect();
            out["teamScores"] = json!(ts);
            out["teamRanks"] = json!(ranks(&tv));
        }
        if let Some(f) = &self.failed {
            out["worldFailed"] = json!(f);
        }
        out
    }

    // --- accessors
    // ---------------------------------------------------------------------------------------------------

    /// The expanded config.
    pub fn config(&self) -> &Map<String, Value> {
        &self.config
    }
    /// The world's metadata.
    pub fn info(&self) -> &WorldInfo {
        &self.info
    }
    /// The world's rules.
    pub fn rules(&self) -> &str {
        &self.info.rules
    }
    /// The world's actions (`say` is the engine's own and is not listed).
    pub fn actions(&self) -> &BTreeMap<String, String> {
        &self.info.actions
    }
    /// The parameters in force (the world's defaults with the config's `params` over them).
    pub fn params(&self) -> &Map<String, Value> {
        &self.params
    }
    /// The per-agent budget in force.
    pub fn budget(&self) -> &Map<String, Value> {
        &self.budget
    }
    /// The channels.
    pub fn channels(&self) -> &Channels {
        &self.channels
    }
    /// The agents, in config order.
    pub fn agents(&self) -> &[String] {
        &self.agents
    }
    /// `[(team, members)]` in config order.
    pub fn teams(&self) -> &[(String, Vec<String>)] {
        &self.teams
    }
    /// The game's state.
    pub fn state(&self) -> State {
        self.state
    }
    /// Arena time of the opening.
    pub fn opened(&self) -> Option<i64> {
        self.opened
    }
    /// The game's length in ms.
    pub fn duration_ms(&self) -> i64 {
        self.duration_ms
    }
    /// Events emitted so far (an agent's wait resumes from a cursor).
    pub fn cursor(&self) -> u64 {
        self.cursor
    }
    /// Inputs applied so far.
    pub fn seq(&self) -> u64 {
        self.seq
    }

    /// Actions the world has accepted so far: the move number `n` its state record is keyed by.
    /// A refused action, a `say` and a timer are not moves.
    pub fn moves(&self) -> u64 {
        self.moves
    }

    /// The world's state now ([`World::state`]), for the record, at most `max_bytes` bytes of
    /// compact JSON. Never fails the game: a world error answers [`StateAnswer::Skipped`], and a
    /// world that has failed, or an engine whose input log failed, answers [`StateAnswer::None`]
    /// without a call.
    pub fn world_state(&mut self, max_bytes: usize) -> StateAnswer {
        if self.failed.is_some() || self.halted.is_some() {
            return StateAnswer::None;
        }
        match self.world.state(max_bytes) {
            Ok(a) => a,
            Err(e) => StateAnswer::Skipped {
                why: format!("world error: {}", take_chars(&e.0, 200)),
                bytes: None,
            },
        }
    }

    /// The change the last accepted action made ([`World::take_diff`]), taken once.
    pub fn take_diff(&mut self) -> StateAnswer {
        self.world.take_diff()
    }
    /// The current game time in ms.
    pub fn now(&self) -> i64 {
        self.now
    }
    /// Why the game closed.
    pub fn close_reason(&self) -> Option<&str> {
        self.close_reason.as_deref()
    }
    /// Why the world failed, if it did.
    pub fn failed(&self) -> Option<&str> {
        self.failed.as_deref()
    }
    /// The `(who, topic)` pairs woken since the last call, sorted; the world server wakes those
    /// waits.
    pub fn take_woken(&mut self) -> BTreeSet<(String, String)> {
        std::mem::take(&mut self.woken)
    }
}

/// Python's `'%g' % x` for the few values the engine formats (the message rate).
fn fmt_g(x: f64) -> String {
    if x.fract() == 0.0 && x.abs() < 1e16 {
        format!("{}", x as i64)
    } else {
        format!("{x}")
    }
}
