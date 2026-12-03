//! `run.phase` (SPEC §5.3), derived by the collector from the events it builds. Phases only move
//! forward and `failed` is sticky:
//!
//! | phase | when |
//! |---|---|
//! | `plan` | `run.plan` |
//! | `boot` | the first `vm.state` |
//! | `ready` | every planned agent has a `vm.state ready` |
//! | `open` | `world.open` |
//! | `play` | the first `world.act` |
//! | `closing` | the world's close post or `world.closed` |
//! | `replay` | `replay.json` appearing |
//! | `sealed` / `failed` | `run.sealed`, `ok` or not; `failed` carries `why` |
//!
//! A phase can be skipped (a world that opens before every agent is ready goes from `boot` to
//! `open`). The seal's phases come just before `run.sealed`, so the seal stays the stream's last
//! event; every other phase comes just after the event that caused it. A phase carries the `src`
//! of the event that caused it, so it points at the same record line.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::event::{Event, Via};

/// The phases in order.
pub const PHASES: [&str; 8] =
    ["plan", "boot", "ready", "open", "play", "closing", "replay", "sealed"];

/// The phase tracker's state. Serializes for restarts.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Phases {
    cur: Option<usize>,
    failed: bool,
    agents: BTreeSet<String>,
    ready: BTreeSet<String>,
}

impl Phases {
    /// The current phase.
    pub fn current(&self) -> Option<&'static str> {
        if self.failed {
            Some("failed")
        } else {
            self.cur.map(|i| PHASES[i])
        }
    }

    /// `e` with the phase events it causes around it, in stream order.
    pub fn around(&mut self, e: Event) -> Vec<Event> {
        let mut out = Vec::new();
        if e.kind == "run.replay" {
            // internal: replay.json appeared; only its phase is streamed
            out.extend(self.enter(6, &e));
            return out;
        }
        if e.kind == "run.sealed" {
            if e.data.get("ok").and_then(Value::as_bool) == Some(true) {
                out.extend(self.enter(7, &e));
            } else if !self.failed {
                self.failed = true;
                let why = e
                    .data
                    .get("why")
                    .filter(|w| !w.is_null())
                    .cloned()
                    .unwrap_or_else(|| "sealed not ok".into());
                let mut phase = Event::new("run.phase", e.t, Via::Collector)
                    .with("phase", "failed")
                    .with("why", why);
                phase.src = e.src.clone();
                out.push(phase);
            }
            out.push(e);
            return out;
        }
        let next = match e.kind.as_str() {
            "run.plan" => {
                self.agents = e
                    .data
                    .get("agents")
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter().filter_map(|x| x["agent"].as_str().map(String::from)).collect()
                    })
                    .unwrap_or_default();
                Some(0)
            }
            "vm.state" => {
                if e.data.get("state").and_then(Value::as_str) == Some("ready") &&
                    let Some(a) = &e.agent
                {
                    self.ready.insert(a.clone());
                }
                if !self.agents.is_empty() && self.agents.is_subset(&self.ready) {
                    Some(2)
                } else {
                    Some(1)
                }
            }
            "world.open" => Some(3),
            "world.act" | "world.acts" => Some(4),
            "world.closed" => Some(5),
            "world.post" if e.data.get("type").and_then(Value::as_str) == Some("close") => Some(5),
            _ => None,
        };
        let phase = next.and_then(|n| self.enter(n, &e));
        out.push(e);
        out.extend(phase);
        out
    }

    /// The `run.phase` that entering phase `n` because of `cause` streams, if any.
    fn enter(&mut self, n: usize, cause: &Event) -> Option<Event> {
        if self.failed || self.cur.is_some_and(|c| c >= n) {
            return None;
        }
        self.cur = Some(n);
        let mut e = Event::new("run.phase", cause.t, Via::Collector).with("phase", PHASES[n]);
        e.src = cause.src.clone();
        Some(e)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn phases(p: &mut Phases, e: Event) -> Vec<String> {
        p.around(e)
            .into_iter()
            .map(|e| {
                if e.kind == "run.phase" {
                    format!("phase:{}", e.data["phase"].as_str().unwrap())
                } else {
                    e.kind
                }
            })
            .collect()
    }

    fn vm(agent: &str, state: &str) -> Event {
        let mut e = Event::new("vm.state", 1, Via::TimingsHost).with("state", state);
        e.agent = Some(agent.into());
        e
    }

    #[test]
    fn phases_move_forward_only() {
        let mut p = Phases::default();
        let plan = Event::new("run.plan", 0, Via::Lifecycle)
            .with("agents", json!([{"agent": "agent-1"}, {"agent": "agent-2"}]));
        assert_eq!(phases(&mut p, plan), ["run.plan", "phase:plan"]);
        assert_eq!(phases(&mut p, vm("agent-1", "booted")), ["vm.state", "phase:boot"]);
        assert_eq!(phases(&mut p, vm("agent-1", "ready")), ["vm.state"]);
        assert_eq!(phases(&mut p, vm("agent-2", "ready")), ["vm.state", "phase:ready"]);
        assert_eq!(phases(&mut p, vm("agent-2", "booted")), ["vm.state"], "never backwards");
        assert_eq!(
            phases(&mut p, Event::new("world.open", 2, Via::Events)),
            ["world.open", "phase:open"]
        );
        assert_eq!(
            phases(&mut p, Event::new("world.act", 3, Via::Inputs)),
            ["world.act", "phase:play"]
        );
        let close = Event::new("world.post", 4, Via::Events).with("type", "close");
        assert_eq!(phases(&mut p, close), ["world.post", "phase:closing"]);
        assert_eq!(phases(&mut p, Event::new("world.closed", 5, Via::Events)), ["world.closed"]);
        let sealed = Event::new("run.sealed", 6, Via::Lifecycle)
            .with("ok", true)
            .with("verdict", json!({"match": true}));
        // replay.json appeared: the phase, and nothing else
        assert_eq!(phases(&mut p, Event::new("run.replay", 6, Via::Collector)), ["phase:replay"]);
        assert_eq!(phases(&mut p, sealed), ["phase:sealed", "run.sealed"]);
        assert_eq!(p.current(), Some("sealed"));
    }

    #[test]
    fn a_failed_seal_is_sticky() {
        let mut p = Phases::default();
        phases(&mut p, Event::new("run.plan", 0, Via::Lifecycle));
        let sealed = Event::new("run.sealed", 6, Via::Lifecycle)
            .with("ok", false)
            .with("why", "no agent acted")
            .with("verdict", Value::Null);
        assert_eq!(phases(&mut p, sealed), ["phase:failed", "run.sealed"]);
        assert_eq!(phases(&mut p, Event::new("world.open", 7, Via::Events)), ["world.open"]);
        assert_eq!(p.current(), Some("failed"));
    }
}
