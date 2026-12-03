//! `EchoWorld`: a minimal native world for tests and benchmarks.
//!
//! One action, `ping {"x": int}`: +1 point per ping. The view shows your count and the leader.
//! Parameters: `tickMs` (default 0: none) schedules a `tick` timer every that many game ms, which
//! posts the tick; `frames` (default false) shows a table frame of the counts after every ping. The
//! stub move pings with `x` = the view's cursor. Its state record ([`World::state`]) is the counts
//! and the ticks; a ping's diff sets the pinger's count and the ticks so far (a tick's change is
//! folded into the next diff). The diff is kept only when the config has a `state` object.

use std::collections::BTreeMap;

use serde_json::{json, Map, Value};

use crate::world::{ActOutcome, Effect, StateAnswer, World, WorldInfo, WorldResult};

/// The echo world. See the module docs.
#[derive(Debug, Clone, Default)]
pub struct EchoWorld {
    agents: Vec<String>,
    counts: BTreeMap<String, i64>,
    tick_ms: i64,
    frames: bool,
    ticks: i64,
    /// The run records world state: pings keep their diff.
    record: bool,
    /// The agent the last accepted ping was from, until its diff is taken.
    pinged: Option<String>,
}

impl EchoWorld {
    /// A new echo world; it learns its agents and parameters from `hello`.
    pub fn new() -> Self {
        Self::default()
    }

    fn frame(&self) -> Effect {
        let rows: Vec<Value> = self.agents.iter().map(|a| json!([a, self.counts[a]])).collect();
        Effect::Frame {
            actor: "arena".into(),
            frame: json!({"variant": "table", "id": "echo", "title": "pings", "columns": ["agent", "pings"], "rows": rows}),
        }
    }
}

impl World for EchoWorld {
    fn hello(&mut self, config: &Map<String, Value>) -> WorldResult<WorldInfo> {
        self.agents = config
            .get("agents")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
            .unwrap_or_default();
        self.counts = self.agents.iter().map(|a| (a.clone(), 0)).collect();
        let params = config.get("params");
        self.tick_ms = params.and_then(|p| p.get("tickMs")).and_then(Value::as_i64).unwrap_or(0);
        self.frames =
            params.and_then(|p| p.get("frames")).and_then(Value::as_bool).unwrap_or(false);
        self.record = config.get("state").is_some_and(Value::is_object);
        let mut info = WorldInfo::new("echo");
        info.unit = "pings".into();
        info.defaults = match json!({"tickMs": 0, "frames": false}) {
            Value::Object(m) => m,
            _ => Map::new(),
        };
        info.rules = "Ping as often as your budget allows: every ping scores one point.".into();
        info.actions.insert("ping".into(), "ping {\"x\": int}: one point".into());
        Ok(info)
    }

    fn on_open(&mut self, t: i64) -> WorldResult<Vec<Effect>> {
        if self.tick_ms > 0 {
            return Ok(vec![Effect::At {
                t: t + self.tick_ms,
                kind: "tick".into(),
                payload: json!({"n": 1}),
            }]);
        }
        Ok(Vec::new())
    }

    fn act(
        &mut self,
        _t: i64,
        agent: &str,
        _action: &str,
        body: &Map<String, Value>,
    ) -> WorldResult<(ActOutcome, Vec<Effect>)> {
        let Some(x) = body.get("x").and_then(Value::as_i64) else {
            return Ok((ActOutcome::Refused("ping needs \"x\": a whole number".into()), Vec::new()));
        };
        let n = self.counts.entry(agent.to_string()).or_insert(0);
        *n += 1;
        let count = *n;
        if self.record {
            self.pinged = Some(agent.to_string());
        }
        let mut data = Map::new();
        data.insert("x".into(), x.into());
        let mut fx = vec![
            Effect::Post {
                actor: agent.into(),
                type_: "ping".into(),
                summary: format!("ping {x}"),
                data,
                wake: vec![(agent.into(), "mine".into()), ("*".into(), "board".into())],
            },
            Effect::ScoreEvents { who: None },
        ];
        if self.frames {
            fx.push(self.frame());
        }
        let mut out = Map::new();
        out.insert("count".into(), count.into());
        Ok((ActOutcome::Accepted(out), fx))
    }

    fn on_timer(&mut self, t: i64, kind: &str, payload: &Value) -> WorldResult<Vec<Effect>> {
        self.ticks += 1;
        let n = payload.get("n").and_then(Value::as_i64).unwrap_or(0);
        let mut data = Map::new();
        data.insert("n".into(), n.into());
        Ok(vec![
            Effect::Post {
                actor: "arena".into(),
                type_: kind.into(),
                summary: format!("tick {n}"),
                data,
                wake: Vec::new(),
            },
            Effect::At { t: t + self.tick_ms, kind: "tick".into(), payload: json!({"n": n + 1}) },
        ])
    }

    fn view(&mut self, _t: i64, agent: &str) -> WorldResult<Map<String, Value>> {
        let mut leader: Option<(&String, i64)> = None;
        for a in &self.agents {
            let c = self.counts[a];
            if leader.is_none_or(|(_, best)| c > best) {
                leader = Some((a, c));
            }
        }
        let mut v = Map::new();
        v.insert("count".into(), self.counts.get(agent).copied().unwrap_or(0).into());
        v.insert("leader".into(), leader.map_or(Value::Null, |(a, _)| a.clone().into()));
        v.insert("leaderCount".into(), leader.map_or(0, |(_, c)| c).into());
        Ok(v)
    }

    fn scores(&mut self) -> WorldResult<BTreeMap<String, i64>> {
        Ok(self.counts.clone())
    }

    fn final_state(&mut self) -> WorldResult<Value> {
        Ok(json!({"pings": self.counts.values().sum::<i64>(), "ticks": self.ticks}))
    }

    fn state(&mut self, _max_bytes: usize) -> WorldResult<StateAnswer> {
        Ok(StateAnswer::Value(json!({"counts": self.counts, "ticks": self.ticks})))
    }

    fn take_diff(&mut self) -> StateAnswer {
        match self.pinged.take() {
            Some(a) => StateAnswer::Value(
                json!({"counts": {a.as_str(): self.counts[&a]}, "ticks": self.ticks}),
            ),
            None => StateAnswer::None,
        }
    }

    fn stub(
        &mut self,
        _t: i64,
        _agent: &str,
        view: &Map<String, Value>,
        _policy: &str,
    ) -> WorldResult<Option<Value>> {
        Ok(Some(json!({"a": "ping", "x": view.get("cursor").cloned().unwrap_or(json!(0))})))
    }
}
