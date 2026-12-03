//! The snapshot (SPEC §5.4). This follows the reference tap's `apply`
//! (`~/openswarm-viz/tap/live/collector.py`), with the differences below. [`reduce`] is a pure
//! function of events 1 to head; the collector keeps a [`Reducer`] fed with exactly the events
//! it wrote, so the snapshot it writes always equals `reduce` over the stream up to that head.
//!
//! The snapshot: `{schema, rid, name, head, plan, started, phase, phaseWhy, services: {svc: {state,
//! code}}, world: {state, openT, g, round, standings, closeReason, stats, open}, agents: {agent:
//! {agent, slot, vm, vmWhy, startMs, bootMs, readyMs, guestReadyMs, probesOk, probesFail, episode,
//! acts, refused, msgs, calls, inFlight, tokensIn, tokensOut, score, rank, done, survivors}},
//! totals: {acts, refused, msgs, calls, inFlight, tokensIn, tokensOut, edge, probesOk,
//! probesFail, hostProbesOk, hostProbesFail}, final, verdict, sealed, pipeline: {build, deploy},
//! recent}` (the last 60 events).
//!
//! Differences from the historical reference:
//!
//! - Model usage reports raw tokens and calls, without monetary estimates.
//! - **in flight** pairs a settle with its own dispatch by the gateway's `call`, so a mock call
//!   (settled with no dispatch) never takes another call's slot; at `run.sealed` every call still
//!   in flight is abandoned and `inFlight` drops to 0.
//! - the row's **client** and **model** are `mixed` when the plan's agents differ.

use std::collections::{BTreeMap, VecDeque};

use serde_json::{json, Map, Value};

use crate::event::Event;

/// Events kept for the ticker.
pub const RECENT: usize = 60;

/// The snapshot's `schema`.
pub const SCHEMA: &str = "openswarm.events/1";

/// VM states in the reference's rank order; a state replaces another of equal or lower rank,
/// `failed` replaces anything and is sticky.
const VM_RANK: [&str; 8] =
    ["registered", "starting", "running", "booted", "ready", "stopping", "stopped", "failed"];

fn vm_rank(s: Option<&str>) -> i64 {
    s.and_then(|s| VM_RANK.iter().position(|x| *x == s)).map_or(-1, |i| i as i64)
}

/// The snapshot at some head, as JSON (insertion order; compare as maps).
#[derive(Clone, Debug, PartialEq)]
pub struct Snapshot {
    v: Value,
    recent: VecDeque<Value>,
}

/// The incremental reducer. `reduce(events)` is `Reducer::new` then [`Reducer::apply`] for each.
#[derive(Clone, Debug)]
pub struct Reducer {
    snap: Snapshot,
    host: String,
    open_calls: BTreeMap<u64, String>,
}

/// Reduce events 1 to head into the snapshot.
pub fn reduce<'a>(rid: &str, host: &str, events: impl IntoIterator<Item = &'a Event>) -> Snapshot {
    let mut r = Reducer::new(rid, host);
    for e in events {
        r.apply(e);
    }
    r.snap
}

fn new_agent(name: &str, slot: Option<u64>) -> Value {
    json!({
        "agent": name, "slot": slot, "vm": null, "vmWhy": null, "startMs": null, "bootMs": null,
        "readyMs": null, "guestReadyMs": null, "probesOk": 0, "probesFail": 0, "episode": null,
        "acts": 0, "refused": 0, "msgs": 0, "calls": 0, "inFlight": 0, "tokensIn": 0,
        "tokensOut": 0, "score": null, "rank": null, "done": null, "survivors": null,
    })
}

fn slot_of(name: &str) -> Option<u64> {
    name.strip_prefix("agent-")?.parse().ok()
}

/// The event's own fields, envelope included, the way the reference's flat event reads them.
fn field<'a>(e: &'a Event, k: &str) -> Option<&'a Value> {
    e.data.get(k).filter(|v| !v.is_null())
}

fn add(v: &mut Value, k: &str, n: i64) {
    let cur = v[k].as_i64().unwrap_or(0);
    v[k] = json!(cur + n);
}

/// The fields of `e` named in `keys` that are present and not null, as an object.
fn pick(e: &Event, keys: &[&str]) -> Value {
    let mut m = Map::new();
    for k in keys {
        let v = match *k {
            "g" => e.g.map(Value::from),
            _ => field(e, k).cloned(),
        };
        if let Some(v) = v {
            m.insert((*k).to_string(), v);
        }
    }
    Value::Object(m)
}

impl Reducer {
    /// An empty snapshot for run `rid`; `host` is the envelope's host in the ticker's events.
    pub fn new(rid: &str, host: &str) -> Reducer {
        let v = json!({
            "schema": SCHEMA, "rid": rid, "name": rid, "head": 0, "plan": null, "started": null,
            "phase": null, "phaseWhy": null, "services": {},
            "world": {"state": "waiting", "openT": null, "g": 0, "round": null, "standings": null,
                "closeReason": null, "stats": null, "open": null},
            "agents": {},
            "totals": {"acts": 0, "refused": 0, "msgs": 0, "calls": 0, "inFlight": 0,
                "tokensIn": 0, "tokensOut": 0, "edge": 0, "probesOk": 0, "probesFail": 0,
                "hostProbesOk": 0, "hostProbesFail": 0},
            "final": null, "verdict": null, "sealed": null,
            "pipeline": {"build": null, "deploy": null},
        });
        Reducer {
            snap: Snapshot { v, recent: VecDeque::new() },
            host: host.to_string(),
            open_calls: BTreeMap::new(),
        }
    }

    /// The snapshot at the last applied event.
    pub fn snapshot(&self) -> &Snapshot {
        &self.snap
    }

    fn agent(&mut self, name: &str, slot: Option<u64>) -> &mut Value {
        let agents = &mut self.snap.v["agents"];
        if agents.get(name).is_none() {
            agents[name] = new_agent(name, slot.or_else(|| slot_of(name)));
        } else if let Some(s) = slot &&
            agents[name]["slot"].is_null()
        {
            agents[name]["slot"] = s.into();
        }
        &mut agents[name]
    }

    /// Apply one event.
    pub fn apply(&mut self, e: &Event) {
        self.snap.v["head"] = e.seq.into();
        let ag = e.agent.clone();
        if let Some(a) = &ag {
            self.agent(a, e.slot);
        }
        let f = |k: &str| field(e, k).cloned().unwrap_or(Value::Null);
        let set_g = |v: &mut Value| {
            if let Some(g) = e.g {
                v["world"]["g"] = g.into();
            }
        };
        match e.kind.as_str() {
            "run.plan" => {
                // the plan as written: the event's flattening undone
                let plan = crate::plan::unflatten(&e.data);
                // the row's `name` is the run's human name: the directory's, which the plan
                // records as `sourceName` once rids are minted (before that, the rid is the name)
                if let Some(n) = plan.get("sourceName").and_then(Value::as_str) {
                    self.snap.v["name"] = n.into();
                }
                self.snap.v["plan"] = Value::Object(plan);
                self.snap.v["started"] = e.t.into();
                let rows =
                    e.data.get("agents").and_then(Value::as_array).cloned().unwrap_or_default();
                for r in rows {
                    if let Some(name) = r["agent"].as_str() {
                        self.agent(name, r["slot"].as_u64());
                    }
                }
            }
            "run.phase" => {
                self.snap.v["phase"] = f("phase");
                self.snap.v["phaseWhy"] = f("why");
            }
            "svc.state" => {
                if let Some(svc) = field(e, "svc").and_then(Value::as_str) {
                    self.snap.v["services"][svc] = json!({"state": f("state"), "code": f("code")});
                }
            }
            "probe" => {
                let ok = field(e, "ok").and_then(Value::as_bool) == Some(true);
                let key = if ok { "probesOk" } else { "probesFail" };
                if let Some(a) = &ag {
                    add(self.agent(a, None), key, 1);
                }
                let total = if e.origin.as_deref() == Some("guest") {
                    key
                } else if ok {
                    "hostProbesOk"
                } else {
                    "hostProbesFail"
                };
                add(&mut self.snap.v["totals"], total, 1);
            }
            "vm.state" => {
                if let Some(a) = &ag {
                    let st = field(e, "state").and_then(Value::as_str).map(String::from);
                    let x = self.agent(a, None);
                    let cur = x["vm"].as_str().map(String::from);
                    if st.as_deref() == Some("failed") ||
                        cur.as_deref() != Some("failed") &&
                            vm_rank(st.as_deref()) >= vm_rank(cur.as_deref())
                    {
                        x["vm"] = json!(st);
                        if let Some(w) = field(e, "why") {
                            x["vmWhy"] = w.clone();
                        }
                    }
                    match st.as_deref() {
                        Some("starting") => {
                            if let Some(ms) = field(e, "ms") {
                                x["startMs"] = ms.clone();
                            }
                        }
                        Some("booted") => {
                            if let Some(ms) = field(e, "ms") {
                                x["bootMs"] = ms.clone();
                            }
                        }
                        // the one ready per VM carries the host's ms and the guest's own
                        Some("ready") => {
                            if let Some(ms) = field(e, "ms") {
                                x["readyMs"] = ms.clone();
                            }
                            if let Some(ms) = field(e, "guestMs") {
                                x["guestReadyMs"] = ms.clone();
                            }
                        }
                        _ => {}
                    }
                }
            }
            "agent.episode" => {
                if let Some(a) = &ag {
                    let ep = pick(
                        e,
                        &[
                            "n",
                            "state",
                            "exit",
                            "signal",
                            "episodes",
                            "ms",
                            "durationMs",
                            "cpuUs",
                            "memoryPeakBytes",
                            "oomKills",
                            "why",
                        ],
                    );
                    self.agent(a, None)["episode"] = ep;
                }
            }
            "agent.done" => {
                if let Some(a) = &ag {
                    self.agent(a, None)["done"] = json!({"why": f("why")});
                }
            }
            "agent.survivors" => {
                if let Some(a) = &ag {
                    self.agent(a, None)["survivors"] = f("n");
                }
            }
            "world.open" => {
                let w = &mut self.snap.v["world"];
                w["state"] = "open".into();
                w["openT"] = e.t.into();
                w["g"] = e.g.unwrap_or(0).into();
                w["open"] =
                    pick(e, &["task", "durationS", "budget", "channels", "params", "agents"]);
            }
            "world.act" => {
                add(&mut self.snap.v["totals"], "acts", 1);
                if let Some(a) = &ag {
                    add(self.agent(a, None), "acts", 1);
                }
                set_g(&mut self.snap.v);
            }
            "world.acts" => {
                // `n` and `folded` count the folded actions only: the window's passed-through
                // ones were counted as world.act
                let n = field(e, "n").and_then(Value::as_i64).unwrap_or(0);
                add(&mut self.snap.v["totals"], "acts", n);
                let folded = e.data.get("folded").and_then(Value::as_object).cloned();
                for (a, k) in folded.into_iter().flatten() {
                    add(self.agent(&a, None), "acts", k.as_i64().unwrap_or(0));
                }
            }
            "world.msg" => {
                add(&mut self.snap.v["totals"], "msgs", 1);
                if let Some(a) = &ag {
                    add(self.agent(a, None), "msgs", 1);
                }
                set_g(&mut self.snap.v);
            }
            "world.round" => {
                self.snap.v["world"]["round"] = f("n");
                set_g(&mut self.snap.v);
            }
            "world.post" => {
                if field(e, "type").and_then(Value::as_str) == Some("refused") {
                    add(&mut self.snap.v["totals"], "refused", 1);
                    if let Some(a) = &ag {
                        add(self.agent(a, None), "refused", 1);
                    }
                }
                set_g(&mut self.snap.v);
            }
            "world.standings" => {
                let ranks = f("ranks");
                for r in ranks.as_array().cloned().unwrap_or_default() {
                    if let Some(a) = r["agent"].as_str() {
                        let x = self.agent(a, None);
                        x["score"] = if r["value"].is_null() {
                            r["score"].clone()
                        } else {
                            r["value"].clone()
                        };
                        x["rank"] = r["rank"].clone();
                    }
                }
                self.snap.v["world"]["standings"] = ranks;
                set_g(&mut self.snap.v);
            }
            "world.state" => {
                // the world's own state at the newest move the stream carried (LIVE_API §5.4)
                self.snap.v["world"]["worldState"] =
                    pick(e, &["n", "state", "digest", "stateBytes", "gap"]);
                set_g(&mut self.snap.v);
            }
            "world.stats" => {
                let w = &mut self.snap.v["world"];
                let mut stats = Map::new();
                for k in ["state", "actS", "reqS", "actP95Ms", "lagP95Ms", "waiters"] {
                    stats.insert(k.into(), f(k));
                }
                w["stats"] = Value::Object(stats);
                if let Some(g) = e.g {
                    w["g"] = g.into();
                }
                if field(e, "state").and_then(Value::as_str) == Some("closed") {
                    w["state"] = "closed".into();
                }
            }
            "world.closed" => {
                let w = &mut self.snap.v["world"];
                w["state"] = "closed".into();
                w["closeReason"] = f("reason");
                if let Some(g) = e.g {
                    w["g"] = g.into();
                }
                self.snap.v["final"] = pick(
                    e,
                    &["reason", "unit", "scale", "scores", "ranks", "acts", "refused", "g"],
                );
                let scale = field(e, "scale").and_then(Value::as_f64).filter(|s| *s != 0.0);
                let ranks = f("ranks");
                let scores = e.data.get("scores").and_then(Value::as_object).cloned();
                for (a, s) in scores.into_iter().flatten() {
                    let x = self.agent(&a, None);
                    x["score"] =
                        s.as_f64().map_or(Value::Null, |s| json!(s / scale.unwrap_or(1.0)));
                    x["rank"] = ranks[&a].clone();
                }
            }
            "edge.request" => add(&mut self.snap.v["totals"], "edge", 1),
            "edge.rate" => {
                let n = field(e, "n").and_then(Value::as_i64).unwrap_or(0);
                add(&mut self.snap.v["totals"], "edge", n);
            }
            "model.call" => self.call(e),
            "run.sealed" => {
                self.snap.v["sealed"] = {
                    let mut s = pick(
                        e,
                        &["ok", "phase", "why", "closeReason", "wallMs", "digest", "overlapped"],
                    );
                    s["t"] = e.t.into();
                    s
                };
                if let Some(v) = field(e, "verdict") {
                    self.snap.v["verdict"] = v.clone();
                }
                for (_, a) in std::mem::take(&mut self.open_calls) {
                    add(self.agent(&a, None), "inFlight", -1);
                    add(&mut self.snap.v["totals"], "inFlight", -1);
                }
            }
            "build.step" | "build.message" | "deploy.step" => self.pipeline(e),
            _ => {}
        }
        if self.snap.recent.len() == RECENT {
            self.snap.recent.pop_front();
        }
        let rid = self.snap.v["rid"].as_str().unwrap_or_default();
        let line = e.to_json(rid, &self.host);
        self.snap.recent.push_back(line);
    }

    fn pipeline(&mut self, e: &Event) {
        let which = if e.kind == "deploy.step" { "deploy" } else { "build" };
        let p = &mut self.snap.v["pipeline"][which];
        if p.is_null() {
            *p = json!({"name": field(e, "name"), "steps": [], "ok": null});
        }
        let step = if e.kind == "build.message" {
            json!({"level": field(e, "level"), "text": field(e, "text")})
        } else {
            json!({"name": field(e, "name"), "state": field(e, "state")})
        };
        if let Some(s) = p["steps"].as_array_mut() {
            s.push(step);
        }
        if e.kind != "build.message" &&
            let Some(ok) = field(e, "ok")
        {
            p["ok"] = ok.clone();
        }
    }

    fn call(&mut self, e: &Event) {
        let a = e.agent.clone();
        let call = field(e, "call").and_then(Value::as_u64);
        if field(e, "phase").and_then(Value::as_str) == Some("dispatched") {
            if let Some(c) = call &&
                self.open_calls.insert(c, a.clone().unwrap_or_default()).is_none()
            {
                add(&mut self.snap.v["totals"], "inFlight", 1);
                if let Some(a) = &a {
                    add(self.agent(a, None), "inFlight", 1);
                }
            }
            return;
        }
        // a settle or a refusal ends its own dispatch, if it had one
        if let Some(c) = call &&
            let Some(owner) = self.open_calls.remove(&c)
        {
            add(&mut self.snap.v["totals"], "inFlight", -1);
            if !owner.is_empty() {
                add(self.agent(&owner, None), "inFlight", -1);
            }
        }
        let tin = field(e, "tokensIn").and_then(Value::as_i64).unwrap_or(0);
        let tout = field(e, "tokensOut").and_then(Value::as_i64).unwrap_or(0);
        let t = &mut self.snap.v["totals"];
        add(t, "calls", 1);
        add(t, "tokensIn", tin);
        add(t, "tokensOut", tout);
        if let Some(a) = &a {
            let x = self.agent(a, None);
            add(x, "calls", 1);
            add(x, "tokensIn", tin);
            add(x, "tokensOut", tout);
        }
    }
}

impl Snapshot {
    /// The last event's `seq`.
    pub fn head(&self) -> u64 {
        self.v["head"].as_u64().unwrap_or(0)
    }

    /// The snapshot without its ticker.
    pub fn body(&self) -> &Value {
        &self.v
    }

    /// As JSON, with `recent`.
    pub fn to_json(&self) -> Value {
        let mut v = self.v.clone();
        v["recent"] = Value::Array(self.recent.iter().cloned().collect());
        v
    }

    /// The run row (SPEC §3.2), without `rev` (the collector numbers rows), as the reference's
    /// `row_of`: running totals (`acts`, `calls` and the raw `tokensIn` and `tokensOut` of every
    /// settled or refused call) and the live fields always, and once sealed `sealed`, `wallMs`,
    /// `ok`, `closeReason` and `digest`.
    pub fn row(&self) -> Value {
        let s = &self.v;
        let sealed = &s["sealed"];
        let phase = s["phase"].as_str();
        let state = if !sealed.is_null() {
            if sealed["ok"] == false {
                "failed"
            } else {
                "sealed"
            }
        } else if matches!(phase, Some("closing" | "replay")) {
            "sealing"
        } else if s["world"]["state"] == "open" {
            "live"
        } else if matches!(phase, Some("boot" | "ready")) {
            "booting"
        } else {
            "planned"
        };
        let agents = s["plan"]["agents"].as_array();
        let pick = |k: &str| -> Value {
            let mut vals = agents.into_iter().flatten().map(|a| a[k].clone());
            let first = vals.next().unwrap_or(Value::Null);
            if vals.all(|v| v == first) {
                first
            } else {
                "mixed".into()
            }
        };
        let ready = s["agents"].as_object().map_or(0, |m| {
            m.values().filter(|a| vm_rank(a["vm"].as_str()) >= vm_rank(Some("ready"))).count()
        });
        let leader = s["world"]["standings"]
            .as_array()
            .and_then(|r| r.first())
            .map_or(Value::Null, |r| r["agent"].clone());
        let mut row = json!({
            "rid": s["rid"], "name": s["name"], "state": state, "live": s["plan"]["live"].as_bool().unwrap_or(true),
            "started": s["started"], "world": s["plan"]["world"]["name"], "client": pick("client"),
            "model": pick("model"), "agents": agents.map_or(0, Vec::len), "acts": s["totals"]["acts"],
            "calls": s["totals"]["calls"], "tokensIn": s["totals"]["tokensIn"],
            "tokensOut": s["totals"]["tokensOut"], "phase": s["phase"], "ready": ready,
            "inFlight": s["totals"]["inFlight"], "leader": leader,
        });
        if !sealed.is_null() {
            row["sealed"] = sealed["t"].clone();
            row["wallMs"] = sealed["wallMs"].clone();
            row["ok"] = sealed["ok"].clone();
            row["closeReason"] = sealed["closeReason"].clone();
            row["digest"] = sealed["digest"].clone();
        }
        row
    }
}

/// The row of a run whose live view is off and that has not sealed (SPEC §3.5): its `live:
/// false`, the plan's static fields and a coarse `state`, no running totals. `state` comes from
/// which records exist, never from their contents: `booting` once `timings.jsonl` or
/// `facts.jsonl` has bytes, `live` once `inputs.jsonl` has, else `planned`.
pub fn dark_row(rid: &str, plan: &Event, run: &std::path::Path) -> Value {
    let mut r = Reducer::new(rid, "");
    r.apply(plan);
    let mut row = r.snapshot().row();
    let has =
        |f: &str| std::fs::symlink_metadata(run.join(f)).is_ok_and(|m| m.is_file() && m.len() > 0);
    let state = if has("inputs.jsonl") {
        "live"
    } else if has("timings.jsonl") || has("facts.jsonl") {
        "booting"
    } else {
        "planned"
    };
    if let Some(o) = row.as_object_mut() {
        for k in ["phase", "ready", "inFlight", "leader", "acts", "calls", "tokensIn", "tokensOut"]
        {
            o.shift_remove(k);
        }
        o.insert("state".into(), state.into());
        o.insert("live".into(), false.into());
    }
    row
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::Via;

    fn ev(seq: u64, kind: &str, agent: Option<&str>) -> Event {
        let mut e = Event::new(kind, seq as i64 * 10, Via::Spend);
        e.seq = seq;
        e.agent = agent.map(String::from);
        e
    }

    #[test]
    fn calls_in_flight_settle_by_their_own_call_and_are_abandoned_at_the_seal() {
        let mut r = Reducer::new("r", "h");
        r.apply(&ev(1, "model.call", Some("agent-1")).with("phase", "dispatched").with("call", 1));
        r.apply(&ev(2, "model.call", Some("agent-1")).with("phase", "dispatched").with("call", 2));
        assert_eq!(r.snapshot().body()["totals"]["inFlight"], 2);
        r.apply(
            &ev(3, "model.call", Some("agent-1"))
                .with("phase", "settled")
                .with("call", 1)
                .with("tokensIn", 10)
                .with("tokensOut", 2),
        );
        let a = &r.snapshot().body()["agents"]["agent-1"];
        assert_eq!(
            (&a["inFlight"], &a["calls"], &a["tokensIn"], &a["tokensOut"]),
            (&json!(1), &json!(1), &json!(10), &json!(2))
        );
        // a mock call settles without a dispatch and takes no one's slot
        r.apply(&ev(4, "model.call", Some("agent-2")).with("phase", "settled"));
        assert_eq!(r.snapshot().body()["totals"]["inFlight"], 1);
        r.apply(&ev(5, "run.sealed", None).with("ok", true));
        let s = r.snapshot().body();
        assert_eq!(
            (&s["totals"]["inFlight"], &s["totals"]["calls"], &s["head"]),
            (&json!(0), &json!(2), &json!(5))
        );
        let row = r.snapshot().row();
        assert_eq!(
            (&row["state"], &row["calls"], &row["tokensIn"], &row["tokensOut"]),
            (&json!("sealed"), &json!(2), &json!(10), &json!(2))
        );
    }

    #[test]
    fn vm_states_follow_the_reference_rank_and_failed_is_sticky() {
        let mut r = Reducer::new("r", "h");
        for (i, st) in ["booted", "ready", "running", "failed", "stopped"].iter().enumerate() {
            r.apply(&ev(i as u64 + 1, "vm.state", Some("agent-1")).with("state", *st));
        }
        assert_eq!(r.snapshot().body()["agents"]["agent-1"]["vm"], "failed");
        let mut g = ev(9, "vm.state", Some("agent-2"))
            .with("state", "ready")
            .with("ms", 5526)
            .with("guestMs", 254);
        g.origin = Some("guest".into());
        r.apply(&g);
        let a = &r.snapshot().body()["agents"]["agent-2"];
        assert_eq!(
            (&a["guestReadyMs"], &a["readyMs"], &a["slot"]),
            (&json!(254), &json!(5526), &json!(2))
        );
    }

    #[test]
    fn a_dark_row_has_the_plan_and_a_state_from_which_records_exist() {
        let d = std::env::temp_dir().join(format!("osw-collector-dark-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let plan = Event::new("run.plan", 7, Via::Lifecycle)
            .with("live", false)
            .with("spec", "n")
            .with("world", json!({"name": "commons"}))
            .with("agents", json!([{"agent": "agent-1", "slot": 1, "client": "c", "model": "m"}]));
        let row = |d: &std::path::Path| dark_row("r", &plan, d);
        assert_eq!(row(&d)["state"], "planned");
        std::fs::write(d.join("timings.jsonl"), "{}\n").unwrap();
        assert_eq!(row(&d)["state"], "booting");
        std::fs::write(d.join("inputs.jsonl"), "{}\n").unwrap();
        let r = row(&d);
        assert_eq!(
            (
                r["state"].as_str(),
                r["live"].as_bool(),
                r["name"].as_str(),
                r["agents"].as_u64(),
                r["started"].as_i64()
            ),
            (Some("live"), Some(false), Some("r"), Some(1), Some(7))
        );
        assert!(["acts", "leader", "tokensIn", "tokensOut"].iter().all(|k| r.get(k).is_none()));
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn the_ticker_keeps_the_last_60() {
        let mut r = Reducer::new("r", "h");
        for i in 1..=100 {
            r.apply(&ev(i, "world.stats", None));
        }
        let s = r.snapshot().to_json();
        assert_eq!(
            (s["recent"].as_array().unwrap().len(), s["recent"][0]["seq"].as_u64()),
            (60, Some(41))
        );
    }
}
