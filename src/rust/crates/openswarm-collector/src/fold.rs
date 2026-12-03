//! Folding the kinds that run hot (SPEC §4, "Folding"), in windows of source time, so the stream
//! stays under 250 events/s per run however large the swarm.
//!
//! | kind | passes through | above that |
//! |---|---|---|
//! | `world.act` | 100 per 250 ms window | one `world.acts {window, agents: {agent: {verb: n}}, folded: {agent: n}}` per window |
//! | `edge.request` | 50 per 1 s window | one `edge.rate {window, agents: {agent: {req, p95Ms}}, folded: {agent: n}}` per window |
//! | `world.score` | never | `world.standings {ranks: [{agent, value, rank}]}`, the full table, at most every 250 ms and only on change |
//! | world state record lines ([`STATE_LINE`]) | never | `world.state {n, digest, state}`, the state at the newest move, at most once a second and only on change |
//!
//! An aggregate is emitted only for a window that overflowed, and it describes the **whole**
//! window: `agents` counts every action (or request, with its `p95Ms`) in it, the passed-through
//! ones included, so a chart reads one number per window. `folded` counts, per agent, only those
//! not passed through, and `n` their sum, so a reducer adds `n` (or `folded`) to the events it saw
//! and counts nothing twice.
//!
//! Windows are aligned to source time (`t` divided by the window). A window is closed by the first
//! event or flush at a later window, and its aggregate takes the time of the last event folded into
//! it. An event older than the open window (a late line) counts in the open window. Standings are
//! emitted once time moves past the last score update, so the scores of one world step land in
//! one table.
//!
//! The world state is folded the same way: each record line (a snapshot, or a diff applied to the
//! state held) updates the state at the newest move, and `world.state` carries it at most once a
//! second ([`STATE_MS`]). Its `state` is scrubbed like any copied value and present only while it
//! is at most [`STATE_EVENT_MAX`] bytes (else `stateBytes` says how large it is); `digest` is the
//! snapshot's when no diff came after it. A skipped diff leaves no state until the next snapshot
//! (`gap` says why); a skipped snapshot changes nothing, since the diff at its move came first.
//! The exact state at any move is the provider's `/state?at=n`.
//!
//! An aggregate carries the `src` of the last event folded into its window, and standings the
//! `src` of the last score that changed them, so each points at a record line it summarizes.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha2::{Digest as _, Sha256};

use crate::event::{self, Event, Via};

/// The world.act window, ms.
pub const ACT_WINDOW_MS: i64 = 250;
/// `world.act` events passed through per 250 ms window (as ruled).
pub const ACT_PASS: u64 = 100;
/// The edge.request window, ms.
pub const EDGE_WINDOW_MS: i64 = 1_000;
/// `edge.request` events passed through per window: 50/s.
pub const EDGE_PASS: u64 = 50;
/// The least time between two `world.standings`: 4 Hz.
pub const STANDINGS_MS: i64 = 250;
/// The kind the normalizer gives a world state record line: folded here, never streamed.
pub const STATE_LINE: &str = "world.state.line";
/// The least time between two `world.state`: 1 Hz.
pub const STATE_MS: i64 = 1_000;
/// The largest state a `world.state` carries, in bytes of compact JSON; the fold holds no larger
/// one (its whole state is saved in the collector's cursor after every batch).
pub const STATE_EVENT_MAX: usize = 16 * 1024;

/// The world state at the newest move, as the record lines built it.
#[derive(Debug, Default, Serialize, Deserialize)]
struct WorldState {
    /// The newest move a line named.
    n: Option<u64>,
    g: Option<i64>,
    /// The state, while it is known and small enough.
    state: Option<Value>,
    /// Its size when it is too large to hold.
    bytes: Option<usize>,
    /// The snapshot's digest while no diff came after it.
    digest: Option<String>,
    /// Why there is no state (a skipped diff), until the next snapshot.
    gap: Option<String>,
    /// A line arrived at this time and was not yet streamed.
    dirty: Option<i64>,
    last: Option<i64>,
    /// What the last `world.state` said: `(n, digest or a hash of the state)`.
    emitted: Option<(u64, String)>,
    /// The `src` of the last line that changed the state (its file and move).
    #[serde(default)]
    src: Map<String, Value>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct ActWindow {
    idx: Option<i64>,
    passed: u64,
    last_t: i64,
    agents: BTreeMap<String, BTreeMap<String, u64>>,
    folded: BTreeMap<String, u64>,
    #[serde(default)]
    last_src: Map<String, Value>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct EdgeWindow {
    idx: Option<i64>,
    passed: u64,
    last_t: i64,
    agents: BTreeMap<String, Vec<i64>>,
    folded: BTreeMap<String, u64>,
    #[serde(default)]
    last_src: Map<String, Value>,
}

/// The fold's state. Serializes for restarts.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Fold {
    act: ActWindow,
    edge: EdgeWindow,
    table: BTreeMap<String, (Value, Value)>,
    emitted: BTreeMap<String, (Value, Value)>,
    dirty: Option<(i64, Option<i64>)>,
    last_standings: Option<i64>,
    #[serde(default)]
    world: WorldState,
    #[serde(default)]
    score_src: Map<String, Value>,
}

impl Fold {
    /// Fold one event: what to stream, in order (any closed window first).
    pub fn push(&mut self, e: Event) -> Vec<Event> {
        let mut out = Vec::new();
        if e.kind == "run.sealed" {
            self.flush(None, &mut out);
            out.push(e);
            return out;
        }
        self.tick(e.t, &mut out);
        match e.kind.as_str() {
            STATE_LINE => self.state_line(&e),
            "world.score" => {
                if let Some(a) = &e.agent {
                    let s = e.data.get("score").cloned().unwrap_or(Value::Null);
                    let r = e.data.get("rank").cloned().unwrap_or(Value::Null);
                    self.table.insert(a.clone(), (s, r));
                    self.dirty = Some((e.t, e.g));
                    self.score_src = e.src.clone();
                }
            }
            "world.act" => {
                let w = &mut self.act;
                if w.idx.is_none() {
                    w.idx = Some(e.t.div_euclid(ACT_WINDOW_MS));
                }
                let agent = e.agent.clone().unwrap_or_default();
                let verb = e.data.get("verb").and_then(Value::as_str).unwrap_or("?").to_string();
                *w.agents.entry(agent.clone()).or_default().entry(verb).or_default() += 1;
                w.last_t = w.last_t.max(e.t);
                if w.passed < ACT_PASS {
                    w.passed += 1;
                    out.push(e);
                } else {
                    *w.folded.entry(agent).or_default() += 1;
                    w.last_src = e.src;
                }
            }
            "edge.request" => {
                let w = &mut self.edge;
                if w.idx.is_none() {
                    w.idx = Some(e.t.div_euclid(EDGE_WINDOW_MS));
                }
                let agent = e.agent.clone().unwrap_or_default();
                let ms = e.data.get("ms").and_then(Value::as_i64).unwrap_or(0);
                w.agents.entry(agent.clone()).or_default().push(ms);
                w.last_t = w.last_t.max(e.t);
                if w.passed < EDGE_PASS {
                    w.passed += 1;
                    out.push(e);
                } else {
                    *w.folded.entry(agent).or_default() += 1;
                    w.last_src = e.src;
                }
            }
            _ => out.push(e),
        }
        out
    }

    /// Close what time `now` has passed (`None`: everything, at seal).
    pub fn flush(&mut self, now: Option<i64>, out: &mut Vec<Event>) {
        match now {
            Some(t) => self.tick(t, out),
            None => {
                self.close_act(out);
                self.close_edge(out);
                if let Some((t, g)) = self.dirty {
                    let at = self.last_standings.map_or(t, |l| t.max(l + STANDINGS_MS));
                    self.standings(at, g, out);
                }
                if let Some(t) = self.world.dirty {
                    let at = self.world.last.map_or(t, |l| t.max(l + STATE_MS));
                    self.world_state(at, out);
                }
            }
        }
    }

    fn tick(&mut self, t: i64, out: &mut Vec<Event>) {
        if self.act.idx.is_some_and(|i| t.div_euclid(ACT_WINDOW_MS) > i) {
            self.close_act(out);
        }
        if self.edge.idx.is_some_and(|i| t.div_euclid(EDGE_WINDOW_MS) > i) {
            self.close_edge(out);
        }
        if let Some((dt, g)) = self.dirty &&
            t > dt &&
            self.last_standings.is_none_or(|l| t >= l + STANDINGS_MS)
        {
            let at = self.last_standings.map_or(dt, |l| dt.max(l + STANDINGS_MS));
            self.standings(at, g, out);
        }
        if let Some(dt) = self.world.dirty &&
            t > dt &&
            self.world.last.is_none_or(|l| t >= l + STATE_MS)
        {
            let at = self.world.last.map_or(dt, |l| dt.max(l + STATE_MS));
            self.world_state(at, out);
        }
    }

    /// One world state record line: the state at its move, from a snapshot or a diff applied to
    /// the state held.
    fn state_line(&mut self, e: &Event) {
        let w = &mut self.world;
        let n = e.src.get("n").and_then(Value::as_u64);
        let snapshot = e.data.get("kind").and_then(Value::as_str) == Some("snapshot");
        match (e.data.get("state"), snapshot) {
            (Some(s @ Value::Object(_)), true) => {
                let size = json_size(s);
                (w.state, w.bytes) = if size <= STATE_EVENT_MAX {
                    (Some(s.clone()), None)
                } else {
                    (None, Some(size))
                };
                w.digest = e.data.get("digest").and_then(Value::as_str).map(str::to_string);
                w.gap = None;
            }
            (Some(d @ Value::Object(_)), false) => {
                w.digest = None;
                if let Some(s) = w.state.as_mut() {
                    openswarm_json::merge_patch(s, d);
                    let size = json_size(s);
                    if size > STATE_EVENT_MAX {
                        (w.state, w.bytes) = (None, Some(size));
                    }
                } else {
                    // a large state, or none since a gap: only the move advances
                    w.bytes = None;
                }
            }
            // a skipped snapshot: the diff at its move came first, so the state held is whole
            (_, true) => return,
            _ => {
                let why = e.data.get("skipped").and_then(Value::as_str).unwrap_or("skipped");
                (w.state, w.bytes, w.digest) = (None, None, None);
                w.gap = Some(event::cap(why, 64));
            }
        }
        w.n = n.or(w.n);
        w.g = e.g.or(w.g);
        w.src = e.src.clone();
        w.dirty = Some(w.dirty.map_or(e.t, |d| d.min(e.t)));
    }

    fn world_state(&mut self, t: i64, out: &mut Vec<Event>) {
        let w = &mut self.world;
        w.dirty = None;
        let Some(n) = w.n else { return };
        let mark = match (&w.digest, &w.state) {
            (Some(d), _) => d.clone(),
            (None, Some(s)) => format!("{:x}", Sha256::digest(s.to_string().as_bytes())),
            (None, None) => w.gap.clone().unwrap_or_default(),
        };
        if w.emitted.as_ref() == Some(&(n, mark.clone())) {
            return;
        }
        w.emitted = Some((n, mark));
        w.last = Some(t);
        let mut e = Event::new("world.state", t, Via::Events)
            .with("n", n)
            .with_opt("digest", w.digest.clone())
            .with_opt("gap", w.gap.clone())
            .with_opt("stateBytes", w.bytes);
        if let Some(s) = &w.state {
            let mut s = s.clone();
            event::scrub_value(&mut s);
            e = e.with("state", s);
        }
        e.src = w.src.clone();
        e.src.insert("n".into(), n.into());
        e.g = w.g;
        out.push(e);
    }

    fn close_act(&mut self, out: &mut Vec<Event>) {
        let w = std::mem::take(&mut self.act);
        if w.folded.is_empty() {
            return;
        }
        let agents: Map<String, Value> =
            w.agents.into_iter().map(|(a, verbs)| (a, json!(verbs))).collect();
        let mut e = Event::new("world.acts", w.last_t, Via::Inputs)
            .with("window", ACT_WINDOW_MS)
            .with("agents", Value::Object(agents))
            .with("n", w.folded.values().sum::<u64>())
            .with("folded", json!(w.folded));
        e.src = w.last_src;
        out.push(e);
    }

    fn close_edge(&mut self, out: &mut Vec<Event>) {
        let w = std::mem::take(&mut self.edge);
        if w.folded.is_empty() {
            return;
        }
        let agents: Map<String, Value> = w
            .agents
            .into_iter()
            .map(|(a, mut ms)| {
                ms.sort_unstable();
                let p95 = ms[(ms.len() * 95).div_ceil(100).max(1) - 1];
                (a, json!({"req": ms.len(), "p95Ms": p95}))
            })
            .collect();
        let mut e = Event::new("edge.rate", w.last_t, Via::Access)
            .with("window", EDGE_WINDOW_MS)
            .with("agents", Value::Object(agents))
            .with("n", w.folded.values().sum::<u64>())
            .with("folded", json!(w.folded));
        e.src = w.last_src;
        out.push(e);
    }

    fn standings(&mut self, t: i64, g: Option<i64>, out: &mut Vec<Event>) {
        self.dirty = None;
        if self.table == self.emitted {
            return;
        }
        self.emitted = self.table.clone();
        self.last_standings = Some(t);
        let mut rows: Vec<(&String, &(Value, Value))> = self.table.iter().collect();
        rows.sort_by_key(|(a, (_, r))| (r.as_i64().unwrap_or(i64::MAX), *a));
        let table: Vec<Value> = rows
            .into_iter()
            .map(|(a, (s, r))| json!({"agent": a, "value": s, "rank": r}))
            .collect();
        let mut e = Event::new("world.standings", t, Via::Events).with("ranks", table);
        e.g = g;
        e.src = self.score_src.clone();
        out.push(e);
    }
}

/// Bytes of `v` as compact JSON.
fn json_size(v: &Value) -> usize {
    serde_json::to_vec(v).map_or(usize::MAX, |b| b.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(kind: &str, t: i64, agent: &str) -> Event {
        let mut e = Event::new(kind, t, Via::Inputs).with("verb", "say").with("ms", t % 7);
        e.agent = Some(agent.into());
        e
    }

    fn score(t: i64, agent: &str, s: f64, r: i64) -> Event {
        let mut e = Event::new("world.score", t, Via::Events).with("score", s).with("rank", r);
        e.agent = Some(agent.into());
        e
    }

    fn kinds(v: &[Event]) -> Vec<String> {
        v.iter().map(|e| e.kind.clone()).collect()
    }

    #[test]
    fn acts_pass_up_to_100_per_window_then_fold() {
        let mut f = Fold::default();
        let mut out = Vec::new();
        // 105 acts in one 250 ms window: 100 pass, 5 fold
        for i in 0..105 {
            out.extend(f.push(ev(
                "world.act",
                1_000 + i * 2,
                if i % 2 == 0 { "agent-1" } else { "agent-2" },
            )));
        }
        assert_eq!(out.len(), 100);
        assert!(out.iter().all(|e| e.kind == "world.act"));
        out = f.push(ev("world.act", 1_250, "agent-1"));
        assert_eq!(kinds(&out), ["world.acts", "world.act"]);
        let agg = &out[0];
        assert_eq!(agg.t, 1_208);
        // the whole window, and which of it was folded
        assert_eq!(agg.data["agents"], json!({"agent-1": {"say": 53}, "agent-2": {"say": 52}}));
        assert_eq!(agg.data["folded"], json!({"agent-1": 3, "agent-2": 2}));
        assert_eq!(agg.data["n"], 5);
        // a quiet window folds nothing
        let mut rest = Vec::new();
        f.flush(None, &mut rest);
        assert!(rest.is_empty());
    }

    #[test]
    fn edge_requests_pass_up_to_50_per_second() {
        let mut f = Fold::default();
        let mut n = 0;
        for i in 0..60 {
            n += f.push(ev("edge.request", 2_000 + i * 10, "agent-1")).len();
        }
        assert_eq!(n, 50);
        let mut out = Vec::new();
        f.flush(Some(3_000), &mut out);
        assert_eq!(kinds(&out), ["edge.rate"]);
        assert_eq!(out[0].data["agents"]["agent-1"]["req"], 60);
        assert_eq!(out[0].data["folded"]["agent-1"], 10);
        // p95 over all 60 (ms = t % 7 for t = 2000..2590 step 10)
        let mut ms: Vec<i64> = (0..60).map(|i| (2_000 + i * 10) % 7).collect();
        ms.sort_unstable();
        assert_eq!(out[0].data["agents"]["agent-1"]["p95Ms"], ms[56]);
    }

    #[test]
    fn scores_never_pass_and_standings_are_at_most_4_hz_and_only_on_change() {
        let mut f = Fold::default();
        assert!(f.push(score(0, "agent-1", 0.0, 1)).is_empty());
        assert!(f.push(score(0, "agent-2", 0.0, 1)).is_empty());
        // time moves on: one table for both
        let out = f.push(ev("world.post", 5, "agent-1"));
        assert_eq!(kinds(&out), ["world.standings", "world.post"]);
        assert_eq!(out[0].t, 0);
        assert_eq!(out[0].data["ranks"].as_array().unwrap().len(), 2);
        // a change 100 ms later waits for 250 ms after the last table
        assert!(f.push(score(100, "agent-1", 2.0, 1)).is_empty());
        assert_eq!(kinds(&f.push(ev("world.post", 200, "agent-1"))), ["world.post"]);
        let out = f.push(ev("world.post", 260, "agent-1"));
        assert_eq!(kinds(&out), ["world.standings", "world.post"]);
        assert_eq!(out[0].t, 250);
        // the same scores again: no table
        assert!(f.push(score(600, "agent-1", 2.0, 1)).is_empty());
        assert_eq!(kinds(&f.push(ev("world.post", 900, "agent-1"))), ["world.post"]);
        // the seal flushes a pending change before it
        assert!(f.push(score(950, "agent-2", 3.0, 1)).is_empty());
        let sealed = Event::new("run.sealed", 951, Via::Lifecycle);
        assert_eq!(kinds(&f.push(sealed)), ["world.standings", "run.sealed"]);
    }

    fn state(t: i64, n: u64, snapshot: bool, s: Value) -> Event {
        let mut e = Event::new(STATE_LINE, t, Via::Events)
            .with("kind", if snapshot { "snapshot" } else { "diff" })
            .with("state", s.clone());
        if snapshot && !s.is_null() {
            e = e.with("digest", format!("sha256:{n:064}"));
        }
        if s.is_null() {
            e = e.with("skipped", "queue-full");
        }
        e.src.insert("n".into(), n.into());
        e.src.insert("file".into(), "world/state.jsonl".into());
        e.g = Some(t - 1_000);
        e
    }

    #[test]
    fn state_lines_never_pass_and_world_state_is_at_most_1_hz_and_only_on_change() {
        let mut f = Fold::default();
        assert!(f
            .push(state(1_000, 0, true, json!({"rows": {"0": "..."}, "turn": "x"})))
            .is_empty());
        assert!(f
            .push(state(1_000, 1, false, json!({"rows": {"0": "x.."}, "turn": "o"})))
            .is_empty());
        // a second line at the same time (one world step) joins the first; time moves on: one
        // world.state for both
        let out = f.push(ev("world.post", 1_200, "agent-1"));
        assert_eq!(kinds(&out), ["world.state", "world.post"]);
        let w = &out[0];
        assert_eq!((w.t, w.g, w.src["n"].clone()), (1_000, Some(0), json!(1)));
        assert_eq!(w.src["file"], "world/state.jsonl", "the src of the last state line");
        assert_eq!(w.data["state"], json!({"rows": {"0": "x.."}, "turn": "o"}));
        assert!(w.data.get("digest").is_none(), "a diff came after the snapshot");
        // the next change waits a second after the last world.state
        assert!(f.push(state(1_300, 2, false, json!({"turn": "x"}))).is_empty());
        assert_eq!(kinds(&f.push(ev("world.post", 1_900, "agent-1"))), ["world.post"]);
        let out = f.push(ev("world.post", 2_050, "agent-1"));
        assert_eq!(kinds(&out), ["world.state", "world.post"]);
        assert_eq!((out[0].t, out[0].data["n"].clone()), (2_000, json!(2)));
        // a skipped snapshot changes nothing: the diff at its move came before it
        assert!(f.push(state(2_060, 2, true, Value::Null)).is_empty());
        assert_eq!(kinds(&f.push(ev("world.post", 2_070, "agent-1"))), ["world.post"]);
        // a skipped diff: no state, a gap, until the next snapshot
        assert!(f.push(state(2_100, 3, false, Value::Null)).is_empty());
        let out = f.push(ev("world.post", 3_100, "agent-1"));
        assert_eq!(out[0].data["gap"], "queue-full");
        assert!(out[0].data.get("state").is_none());
        assert!(f.push(state(3_200, 4, true, json!({"rows": {"0": "xo."}}))).is_empty());
        // the seal flushes a pending change before it
        let sealed = Event::new("run.sealed", 3_300, Via::Lifecycle);
        let out = f.push(sealed);
        assert_eq!(kinds(&out), ["world.state", "run.sealed"]);
        assert_eq!(out[0].data["digest"], format!("sha256:{:064}", 4));
        assert!(out[0].data.get("gap").is_none());
    }

    #[test]
    fn a_large_state_is_streamed_by_its_size() {
        let mut f = Fold::default();
        let big = json!({"x": "y".repeat(STATE_EVENT_MAX)});
        assert!(f.push(state(1_000, 0, true, big)).is_empty());
        let mut out = Vec::new();
        f.flush(None, &mut out);
        assert_eq!(kinds(&out), ["world.state"]);
        assert!(out[0].data.get("state").is_none());
        assert_eq!(out[0].data["stateBytes"], STATE_EVENT_MAX + 8);
    }

    #[test]
    fn the_fold_state_survives_a_restart() {
        let mut f = Fold::default();
        for i in 0..105 {
            f.push(ev("world.act", i * 2, "agent-1"));
        }
        let mut r: Fold = serde_json::from_str(&serde_json::to_string(&f).unwrap()).unwrap();
        let out = r.push(ev("world.act", 300, "agent-1"));
        assert_eq!(out[0].data["agents"]["agent-1"]["say"], 105);
        assert_eq!(out[0].data["folded"]["agent-1"], 5);
    }
}
