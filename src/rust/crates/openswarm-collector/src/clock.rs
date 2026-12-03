//! The guest clock checks (SPEC §4.2). The host's arrival stamp `t` is the time of record; a
//! guest's `up` (uptime, ms) and `guestT` (wall clock, ms) are only checked against it.
//!
//! Per guest, from its first clocked fact:
//!
//! - `t - guestT` stays at one offset, within [`SLACK_MS`] plus [`DRIFT_PPM`] of the host time
//!   since (cause `offset`: the guest's wall clock was set or a fact was replayed);
//! - `up` grows at the host's rate within the same bound (cause `rate`);
//! - `up` never goes backwards (cause `backwards`);
//! - `up` is never longer than the host time since the VM started, plus [`SLACK_MS`] (cause
//!   `start`). The start is P2's own `starting` timing; without one, the host `start` line's time
//!   minus its `ms`;
//! - a guest fact without both fields fails too (cause `missing`, `fact without up/guestT`).
//!
//! When the host's stamps jump forward by more than [`JUMP_MS`] (the host slept), the offset and
//! rate baselines restart at each guest's next fact instead of flagging.
//!
//! A violation is a `probe {name: "clock", ok: false, detail}` for that agent, labelled host, at
//! most once per cause per agent; it never stops the run. The orchestrator also flags `missing`
//! itself (G1) with a `clock` probe in `facts.jsonl` right after the fact; when that probe arrives
//! with the same time the collector's own `missing` probe is dropped, so it is never doubled.
//! Slack covers the delivery delay between a guest writing a fact and the host stamping it.
//! A violation carries the `src` of the fact that showed it, so it points at that fact's line.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::event::{self, Event, Via};

/// The tolerance on offsets and uptime, ms.
pub const SLACK_MS: i64 = 1_000;
/// The slow drift allowed between the guest's and the host's clocks, parts per million.
pub const DRIFT_PPM: i64 = 1_000;
/// A forward jump of the host's stamps larger than this, ms, is the host's own clock (a sleep), not
/// the guest's: the baselines restart.
pub const JUMP_MS: i64 = 5_000;

#[derive(Debug, Default, Serialize, Deserialize)]
struct Guest {
    base: Option<(i64, i64, i64)>,
    last_up: Option<i64>,
    vm_start: Option<i64>,
    flagged: BTreeSet<String>,
}

/// The clock checker's state. Serializes for restarts.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Clock {
    guests: BTreeMap<String, Guest>,
    missing: Vec<(String, i64)>,
    /// The `src` of each held `missing` fact, by agent. A state saved before this field restores
    /// without it, and those probes then point at nothing.
    #[serde(default)]
    missing_src: BTreeMap<String, Map<String, Value>>,
    last_t: Option<i64>,
}

impl Clock {
    /// Look at one event: a guest fact is checked; a host VM start dates the guest's boot; the
    /// orchestrator's own `clock` probe marks `missing` as flagged. Returns the violations `e`
    /// shows, to stream after it. A `missing` probe is held instead: call [`Clock::due`] before
    /// each event and at the end of a batch.
    pub fn observe(&mut self, e: &Event) -> Vec<Event> {
        let mut out = Vec::new();
        // the host's own clock jumped forward (a laptop slept): every guest's offset and rate are
        // measured afresh from its next fact rather than flagged; up still never goes backwards
        if self.last_t.is_some_and(|l| e.t - l > JUMP_MS) {
            for g in self.guests.values_mut() {
                g.base = None;
            }
        }
        self.last_t = Some(self.last_t.map_or(e.t, |l| l.max(e.t)));
        let Some(agent) = e.agent.clone() else { return out };
        let via = e.via.as_deref();
        if e.kind == "probe" && e.data.get("name").and_then(Value::as_str) == Some("clock") {
            let g = self.guests.entry(agent.clone()).or_default();
            g.flagged.insert("missing".into());
            self.missing.retain(|(a, _)| *a != agent);
            self.missing_src.remove(&agent);
            return out;
        }
        if e.kind == "vm.state" && via == Some(Via::TimingsHost.as_str()) {
            let g = self.guests.entry(agent).or_default();
            if e.data.get("state").and_then(Value::as_str) == Some("starting") {
                match e.data.get("ms").and_then(Value::as_i64) {
                    // P2's own `starting` line (no ms) is the VM start itself
                    None => g.vm_start = Some(e.t),
                    // the host `start` line, written as the boot fact arrives, says how long the
                    // start took: it dates the start only when P2's line is missing
                    Some(ms) if g.vm_start.is_none() => g.vm_start = Some(e.t - ms),
                    Some(_) => {}
                }
            }
            return out;
        }
        if via != Some(Via::FactsSocket.as_str()) {
            return out;
        }
        let g = self.guests.entry(agent.clone()).or_default();
        let (Some(up), Some(gt)) = (e.up, e.guest_t) else {
            if !g.flagged.contains("missing") && !self.missing.iter().any(|(a, _)| *a == agent) {
                self.missing_src.insert(agent.clone(), e.src.clone());
                self.missing.push((agent, e.t));
            }
            return out;
        };
        let mut v: Vec<(&str, String)> = Vec::new();
        if let Some(last) = g.last_up &&
            up < last
        {
            v.push(("backwards", format!("up went backwards: {up} ms after {last} ms")));
        }
        match g.base {
            None => g.base = Some((e.t, up, e.t - gt)),
            Some((t0, up0, off0)) => {
                let dt = (e.t - t0).max(0);
                let tol = SLACK_MS + dt * DRIFT_PPM / 1_000_000;
                let off = e.t - gt;
                if (off - off0).abs() > tol {
                    v.push((
                        "offset",
                        format!("guest wall clock moved {} ms against the host", off - off0),
                    ));
                }
                if ((up - up0) - dt).abs() > tol {
                    v.push(("rate", format!("up grew {} ms in {dt} ms of host time", up - up0)));
                }
            }
        }
        if let Some(s) = g.vm_start &&
            up > e.t - s + SLACK_MS
        {
            v.push((
                "start",
                format!("up {up} ms exceeds the {} ms since the VM started", e.t - s),
            ));
        }
        g.last_up = Some(g.last_up.map_or(up, |l| l.max(up)));
        for (cause, detail) in v {
            if g.flagged.insert(cause.to_string()) {
                let mut p = probe(&agent, e.t, &detail);
                p.src = e.src.clone();
                out.push(p);
            }
        }
        out
    }

    /// The held `missing` probes whose fact is strictly before `t` (`i64::MAX` for all), to stream
    /// before an event at `t`.
    pub fn due(&mut self, t: i64) -> Vec<Event> {
        let mut out = Vec::new();
        let mut keep = Vec::new();
        for (a, ft) in std::mem::take(&mut self.missing) {
            if ft < t {
                self.guests.entry(a.clone()).or_default().flagged.insert("missing".into());
                let mut p = probe(&a, ft, "fact without up/guestT");
                p.src = self.missing_src.remove(&a).unwrap_or_default();
                out.push(p);
            } else {
                keep.push((a, ft));
            }
        }
        self.missing = keep;
        out
    }
}

fn probe(agent: &str, t: i64, detail: &str) -> Event {
    let mut e = Event::new("probe", t, Via::Collector)
        .with("name", "clock")
        .with("ok", false)
        .with("detail", event::text(detail));
    e.agent = Some(agent.to_string());
    e
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fact(agent: &str, t: i64, up: Option<i64>, gt: Option<i64>) -> Event {
        let mut e = Event::new("vm.state", t, Via::FactsSocket);
        e.agent = Some(agent.into());
        e.up = up;
        e.guest_t = gt;
        e
    }

    fn details(v: &[Event]) -> Vec<String> {
        v.iter().map(|e| e.data["detail"].as_str().unwrap().to_string()).collect()
    }

    #[test]
    fn an_honest_guest_never_fails() {
        let mut c = Clock::default();
        let mut start = Event::new("vm.state", 1_000, Via::TimingsHost).with("state", "starting");
        start.agent = Some("agent-1".into());
        assert!(c.observe(&start).is_empty());
        // guest clock 5 s behind the host, uptime from its boot, a little delivery jitter, slow
        // drift
        for i in 0..100_i64 {
            let t = 1_500 + i * 3_000;
            let up = 400 + i * 3_000 + i % 5 + i / 10;
            assert!(
                c.observe(&fact("agent-1", t + i % 7, Some(up), Some(t - 5_000))).is_empty(),
                "{i}"
            );
        }
        assert!(c.due(i64::MAX).is_empty());
    }

    #[test]
    fn a_clock_set_mid_run_and_a_replayed_fact_fail_once_per_cause() {
        let mut c = Clock::default();
        assert!(c.observe(&fact("agent-1", 10_000, Some(5_000), Some(10_000))).is_empty());
        assert!(c.observe(&fact("agent-1", 12_000, Some(7_000), Some(12_000))).is_empty());
        // root sets the guest's wall clock back an hour
        let p = c.observe(&fact("agent-1", 14_000, Some(9_000), Some(14_000 - 3_600_000)));
        assert_eq!(details(&p), ["guest wall clock moved 3600000 ms against the host"]);
        assert_eq!(
            (p[0].agent.as_deref(), p[0].origin.as_deref()),
            (Some("agent-1"), Some("host"))
        );
        // a replayed old fact: up goes backwards (offset already flagged, so not again)
        let p = c.observe(&fact("agent-1", 18_000, Some(5_000), Some(10_000)));
        assert_eq!(
            details(&p),
            ["up went backwards: 5000 ms after 9000 ms", "up grew 0 ms in 8000 ms of host time"]
        );
        assert!(
            c.observe(&fact("agent-1", 19_000, Some(4_000), Some(10_000))).is_empty(),
            "once per cause"
        );
    }

    #[test]
    fn uptime_longer_than_the_vm_has_existed_fails() {
        let mut c = Clock::default();
        let mut start = Event::new("vm.state", 1_000, Via::TimingsHost)
            .with("state", "starting")
            .with("ms", 500);
        start.agent = Some("agent-2".into());
        c.observe(&start);
        let p = c.observe(&fact("agent-2", 3_000, Some(900_000), Some(3_000)));
        assert_eq!(details(&p), ["up 900000 ms exceeds the 2500 ms since the VM started"]);
    }

    fn host(agent: &str, t: i64, state: &str, ms: Option<i64>) -> Event {
        let mut e =
            Event::new("vm.state", t, Via::TimingsHost).with("state", state).with_opt("ms", ms);
        e.agent = Some(agent.into());
        e
    }

    #[test]
    fn honest_guests_in_the_real_record_shapes_never_fail() {
        // P2 (nanocodex-5-noclient-20261014t063408z): starting, then start as the boot fact
        // arrives with the guest's clocks
        let mut c = Clock::default();
        assert!(c.observe(&host("agent-1", 1_791_959_648_810, "starting", None)).is_empty());
        assert!(c.observe(&host("agent-1", 1_791_959_653_677, "starting", Some(4_866))).is_empty());
        let boot = fact("agent-1", 1_791_959_653_678, Some(4_130), Some(1_791_959_653_557));
        assert!(c.observe(&boot).is_empty());
        let ready = fact("agent-1", 1_791_959_653_890, Some(4_343), Some(1_791_959_653_770));
        assert!(c.observe(&ready).is_empty());
        // before P2 (nanocodex-5-20261014t033949z): only the start line, its ms since the start
        let mut c = Clock::default();
        assert!(c.observe(&host("agent-3", 1_791_949_194_858, "starting", Some(4_879))).is_empty());
        let boot = fact("agent-3", 1_791_949_194_858, Some(4_330), Some(1_791_949_194_800));
        assert!(c.observe(&boot).is_empty());
    }

    #[test]
    fn a_host_sleep_restarts_the_baselines_instead_of_failing() {
        let mut c = Clock::default();
        assert!(c.observe(&fact("agent-1", 1_000, Some(500), Some(1_000))).is_empty());
        assert!(c.observe(&fact("agent-1", 3_000, Some(2_500), Some(3_000))).is_empty());
        // the laptop sleeps 37 s: the guest's uptime paused, its wall clock did not catch up
        assert!(c.observe(&fact("agent-1", 40_000, Some(3_000), Some(4_000))).is_empty());
        assert!(c.observe(&fact("agent-1", 42_000, Some(5_000), Some(6_000))).is_empty());
        // and after the restart the checks hold again
        let p = c.observe(&fact("agent-1", 44_000, Some(7_000), Some(8_000 - 60_000)));
        assert_eq!(details(&p), ["guest wall clock moved 60000 ms against the host"]);
    }

    #[test]
    fn a_fact_without_clocks_fails_once_unless_the_orchestrator_flagged_it() {
        let mut c = Clock::default();
        let seen = |c: &mut Clock, e: &Event| {
            let mut v = c.due(e.t);
            v.extend(c.observe(e));
            v
        };
        assert!(seen(&mut c, &fact("agent-1", 5, None, None)).is_empty(), "waits for time to move");
        assert!(seen(&mut c, &fact("agent-1", 5, None, None)).is_empty());
        let p = seen(&mut c, &fact("agent-2", 6, None, None));
        assert_eq!((details(&p), p[0].t), (vec!["fact without up/guestT".to_string()], 5));
        // agent-2's fact is followed by the orchestrator's own probe at the same time
        let mut theirs =
            Event::new("probe", 6, Via::Lifecycle).with("name", "clock").with("ok", false);
        theirs.agent = Some("agent-2".into());
        assert!(seen(&mut c, &theirs).is_empty());
        assert!(seen(&mut c, &fact("agent-1", 7, None, None)).is_empty(), "once per agent");
        assert!(seen(&mut c, &fact("agent-2", 8, None, None)).is_empty());
        assert!(c.due(i64::MAX).is_empty(), "not doubled");
    }
}
