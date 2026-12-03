//! Merging every record file into one stream ordered by source time (SPEC §4, "Order of built
//! logs").
//!
//! Each line gets a source time `t`, unix ms on the host's clock:
//!
//! 1. **Its own time**, when it has one: `atMs` on facts, services, probes and (after P2) timings;
//!    `t` on inputs, stats and calls; `at_ms` on access lines; `at_ms + ms` on spend lines (a
//!    settle's time is its finish, SPEC §5.3 rule 4); `endedAtMs` on the manifest (pushed as
//!    `{manifest, replay}`).
//! 2. **A sibling's time**, when the line carries a time only relative to something else:
//!    - a world event (`events.jsonl`, `t` in game ms) and `final.json` (`gameSeconds`) take the
//!      world's open time, the sequencer's stamp on the `open` input, plus their game time;
//!    - a guest line in `timings.jsonl` takes the `atMs` of the guest timing fact with the same
//!      agent, phase and ms; a host `start` line takes the agent's `boot` fact and a host `ready`
//!      line its `ready` fact (the host writes them on those facts' arrival). Once one host line is
//!      matched, the offset it shows (`atMs - ms`) dates the other host lines too, since all host
//!      timings count from the same instant.
//! 3. **The previous line's time from the same file**, when neither is known: at seal, or once a
//!    line has waited [`STALE_MS`] of wall time for its sibling. With no previous line it takes the
//!    run's floor (the plan's time).
//!
//! Lines are released in `(t, file, line)` order: ties keep file order within a file, and between
//! files follow [`Source`]'s order. Live, a line is held until the wall clock is [`HOLD_MS`] past
//! its time, so lines written a little late by other files can still sort before it. A line that
//! arrives after later lines were released (an access line for a long request, written at its
//! finish but timed at its arrival) is released at once with its true `t`: the stream's `seq`
//! order is delivery, and `t` stays the truth. A sealed build sorts everything and has no late
//! lines.

use std::{collections::BTreeMap, io, path::Path};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    event::text,
    source::{self, Layout, Source},
};

/// How long, in wall ms, a line waits for its sibling before it inherits the previous line's
/// time.
pub const STALE_MS: i64 = 2_000;
/// How far behind the wall clock, in ms, the live merge releases lines. The hold only orders lines
/// written within it of their `t`: measured over 16 runs (`src/reports/live-api-perf-2026-10-14`),
/// every short edge request is written inside 25 ms of its `t` but 31 in 4,400 (p99 31 ms), and
/// the long ones (model calls, p50 1.8 s and 19 in 6,552 between 25 and 100 ms; `/world/wait`
/// polls, 8 s) no hold orders. Each ms of hold is a ms of lag on every event (§9 budget: p50 ≤ 50
/// ms to the browser). A line later than the hold is released at once with its true `t` (the test
/// below).
pub const HOLD_MS: i64 = 25;

/// One record line with its resolved source time.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Line {
    /// The file it came from.
    pub src: Source,
    /// Its 0-based index in that file (0 for a document).
    pub idx: u64,
    /// Where it is in its file.
    pub pos: Pos,
    /// The parsed line. Never serialized: a restart re-reads it from its file at `pos`, so no
    /// record text is copied into the collector's cursor.
    #[serde(skip)]
    pub v: Value,
    /// Unix ms on the host's clock.
    pub t: i64,
    /// How `t` was found: `own`, `sibling` or `inherited`.
    pub how: How,
}

/// How a line's time was found.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum How {
    /// Its own field.
    Own,
    /// A sibling record.
    Sibling,
    /// The previous line of the same file.
    Inherited,
}

/// A line's place in its file: byte offset and length. A document (`final.json`, the seal) is
/// re-read whole.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pos {
    /// The offset of its first byte.
    pub off: u64,
    /// Its length without the newline.
    pub len: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Waiting {
    src: Source,
    idx: u64,
    pos: Pos,
    #[serde(skip)]
    v: Value,
    since: i64,
}

/// The value of a held line again, from its file under `layout`.
fn reread(run: &Path, layout: Layout, src: Source, pos: Pos) -> io::Result<Value> {
    let bad = |e: serde_json::Error| io::Error::new(io::ErrorKind::InvalidData, e);
    let missing = |what: &'static str| io::Error::new(io::ErrorKind::NotFound, what);
    let path = src.path(run, layout).ok_or_else(|| missing("no such record in this layout"))?;
    match src {
        Source::Final => source::read_json(&path).ok_or_else(|| missing("final.json")),
        Source::Replay if layout == Layout::Dev => {
            Ok(source::read_json(&path).unwrap_or(Value::Null))
        }
        Source::Replay | Source::Manifest => {
            source::read_seal(run, layout).ok_or_else(|| missing("the seal"))
        }
        _ => {
            let b = source::read_at(&path, pos.off, pos.len as usize)?;
            serde_json::from_slice(&b).map_err(bad)
        }
    }
}

/// The merge's state: what it has learned about sibling times, the lines still waiting for one,
/// and the resolved lines not yet released. All of it serializes, so a restart resumes exactly.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Merge {
    open_t: Option<i64>,
    stats_open_t: Option<i64>,
    guest_timing: BTreeMap<String, i64>,
    fact_phase: BTreeMap<String, i64>,
    host_base: Option<i64>,
    last: BTreeMap<Source, (u64, i64)>,
    floor: Option<i64>,
    waiting: Vec<Waiting>,
    ready: Vec<Line>,
    released_max: Option<i64>,
    resolved_max: Option<i64>,
}

impl Merge {
    /// The world's open time, once known.
    pub fn open_t(&self) -> Option<i64> {
        self.open_t
    }

    /// The run's anchor, the plan's time: a line with no time and no previous line takes it, and no
    /// line is timed before it.
    pub fn set_floor(&mut self, t: i64) {
        self.floor.get_or_insert(t);
    }

    /// Lines waiting for a sibling, and resolved lines not yet released.
    pub fn pending(&self) -> usize {
        self.waiting.len() + self.ready.len()
    }

    /// Take one line. Call [`Merge::settle`] after a batch so that siblings in the same batch are
    /// found whichever file was read first.
    pub fn push(&mut self, src: Source, idx: u64, pos: Pos, v: Value, now: i64) {
        self.learn(src, &v);
        self.waiting.push(Waiting { src, idx, pos, v, since: now });
    }

    /// After a restart, read every held line back from its file (the cursor keeps only where
    /// they are).
    pub fn rehydrate(&mut self, run: &Path, layout: Layout) -> io::Result<()> {
        for w in &mut self.waiting {
            w.v = reread(run, layout, w.src, w.pos)?;
        }
        for l in &mut self.ready {
            l.v = reread(run, layout, l.src, l.pos)?;
        }
        Ok(())
    }

    fn learn(&mut self, src: Source, v: &Value) {
        match src {
            Source::Inputs if v["k"] == "open" => {
                if let Some(t) = v["t"].as_i64() {
                    self.open_t.get_or_insert(t);
                }
            }
            Source::Stats if self.stats_open_t.is_none() => {
                if let (Some(t), Some(g)) = (v["t"].as_i64(), v["gameMs"].as_i64()) &&
                    g > 0
                {
                    self.stats_open_t = Some(t - g);
                }
            }
            Source::Facts if v["k"] == "timing" => {
                let (Some(agent), Some(phase), Some(at)) =
                    (v["agent"].as_str(), v["phase"].as_str(), v["atMs"].as_i64())
                else {
                    return;
                };
                // keys are scrubbed like any copied text: the cursor that saves them is ours
                let (agent, phase) = (text(agent), text(phase));
                let ms = v["ms"].as_i64().unwrap_or(-1);
                self.guest_timing.entry(format!("{agent}|{phase}|{ms}")).or_insert(at);
                self.fact_phase.entry(format!("{agent}|{phase}")).or_insert(at);
            }
            _ => {}
        }
    }

    /// Resolve what can be resolved. With `force` (the run is sealed), or for a line that has
    /// waited [`STALE_MS`], the fallbacks apply: the stats' open estimate for world lines, then
    /// the previous line's time from the same file.
    pub fn settle(&mut self, now: i64, force: bool) {
        self.waiting.sort_by_key(|w| (w.src, w.idx));
        let waiting = std::mem::take(&mut self.waiting);
        for w in waiting {
            let stale = force || now - w.since >= STALE_MS;
            match self.time_of(w.src, &w.v, stale) {
                Some((t, how)) => self.resolved(w, t, how),
                None if stale => {
                    let t = self.last.get(&w.src).map(|l| l.1).or(self.floor).unwrap_or(0);
                    self.resolved(w, t, How::Inherited);
                }
                None => self.waiting.push(w),
            }
        }
    }

    fn resolved(&mut self, w: Waiting, t: i64, how: How) {
        // nothing precedes the plan: a line stamped before the run's anchor (a service up a few
        // ms before config.json's epoch) is clamped to it, and ties put the plan first
        let t = self.floor.map_or(t, |f| t.max(f));
        self.resolved_max = Some(self.resolved_max.map_or(t, |m| m.max(t)));
        let last = self.last.entry(w.src).or_insert((w.idx, t));
        if w.idx >= last.0 {
            *last = (w.idx, t);
        }
        self.ready.push(Line { src: w.src, idx: w.idx, pos: w.pos, v: w.v, t, how });
    }

    fn time_of(&mut self, src: Source, v: &Value, stale: bool) -> Option<(i64, How)> {
        let own = |k: &str| v[k].as_i64().map(|t| (t, How::Own));
        match src {
            Source::Lifecycle | Source::Services | Source::Facts | Source::Probes => own("atMs"),
            Source::Inputs | Source::Stats | Source::State => own("t"),
            Source::Calls => own("t").or_else(|| own("at_ms")),
            Source::Access => own("at_ms"),
            Source::Spend => {
                let at = v["at_ms"].as_i64()?;
                Some((at + v["ms"].as_i64().unwrap_or(0).max(0), How::Own))
            }
            Source::Manifest => v["manifest"]["endedAtMs"].as_i64().map(|t| (t, How::Own)),
            // replay.json has no time of its own: it is dated by the latest line before it
            Source::Replay => Some((self.resolved_max.or(self.floor).unwrap_or(0), How::Inherited)),
            Source::Events => {
                let open = self.world_open(stale)?;
                Some((open + v["t"].as_i64()?, How::Sibling))
            }
            Source::Final => {
                let open = self.world_open(stale)?;
                let g = (v["gameSeconds"].as_f64()? * 1000.0).round() as i64;
                Some((open + g, How::Sibling))
            }
            Source::Timings => own("atMs").or_else(|| self.timing_sibling(v)),
        }
    }

    fn world_open(&self, stale: bool) -> Option<i64> {
        self.open_t.or(if stale { self.stats_open_t } else { None })
    }

    fn timing_sibling(&mut self, v: &Value) -> Option<(i64, How)> {
        let agent = text(v["agent"].as_str()?);
        let phase = text(v["phase"].as_str()?);
        let ms = v["ms"].as_i64();
        if v["source"] == "guest" {
            let key = format!("{agent}|{phase}|{}", ms.unwrap_or(-1));
            return self.guest_timing.get(&key).map(|&t| (t, How::Sibling));
        }
        let fact = match phase.as_str() {
            "start" => Some("boot"),
            "ready" => Some("ready"),
            _ => None,
        };
        if let Some(f) = fact &&
            let Some(&at) = self.fact_phase.get(&format!("{agent}|{f}"))
        {
            if let Some(ms) = ms {
                self.host_base.get_or_insert(at - ms);
            }
            return Some((at, How::Sibling));
        }
        Some((self.host_base? + ms?, How::Sibling))
    }

    /// Release, in order, the resolved lines at or before `watermark`; every one with `None`. The
    /// seal (`manifest.json`) always comes last, whatever its time.
    pub fn release(&mut self, watermark: Option<i64>) -> Vec<Line> {
        // the seal sorts after everything and is released only by the final flush
        self.ready.sort_by_key(|l| (l.src == Source::Manifest, l.t, l.src, l.idx));
        let n = match watermark {
            Some(w) => self.ready.partition_point(|l| l.src != Source::Manifest && l.t <= w),
            None => self.ready.len(),
        };
        let out: Vec<Line> = self.ready.drain(..n).collect();
        if let Some(l) = out.last() {
            self.released_max = Some(self.released_max.map_or(l.t, |m| m.max(l.t)));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn order(lines: &[Line]) -> Vec<(Source, u64, i64)> {
        lines.iter().map(|l| (l.src, l.idx, l.t)).collect()
    }

    #[test]
    fn lines_merge_by_source_time_and_ties_keep_file_order() {
        let mut m = Merge::default();
        m.push(Source::Access, 0, Pos::default(), json!({"at_ms": 30}), 0);
        m.push(Source::Access, 1, Pos::default(), json!({"at_ms": 10}), 0);
        m.push(Source::Inputs, 0, Pos::default(), json!({"k": "open", "t": 10}), 0);
        m.push(Source::Spend, 0, Pos::default(), json!({"at_ms": 5, "ms": 5}), 0);
        m.push(Source::Access, 2, Pos::default(), json!({"at_ms": 10}), 0);
        m.settle(0, false);
        // equal times: inputs, access, spend (the ruled order); access 1 before access 2
        assert_eq!(
            order(&m.release(None)),
            [
                (Source::Inputs, 0, 10),
                (Source::Access, 1, 10),
                (Source::Access, 2, 10),
                (Source::Spend, 0, 10),
                (Source::Access, 0, 30)
            ]
        );
    }

    #[test]
    fn a_line_later_than_the_hold_is_released_at_once_with_its_true_time() {
        let mut m = Merge::default();
        // a long request: timed at its arrival (t 10), written at its finish, after a line timed
        // 100 ms later was already released
        m.push(Source::Inputs, 0, Pos::default(), json!({"k": "act", "t": 110}), 200);
        m.settle(200, false);
        assert_eq!(order(&m.release(Some(200 - HOLD_MS))), [(Source::Inputs, 0, 110)]);
        m.push(Source::Access, 0, Pos::default(), json!({"at_ms": 10, "ms": 190}), 220);
        m.settle(220, false);
        // released by the next watermark, out of `t` order in the stream, `t` untouched
        assert_eq!(order(&m.release(Some(220 - HOLD_MS))), [(Source::Access, 0, 10)]);
        assert!(m.release(None).is_empty());
    }

    #[test]
    fn world_events_take_the_open_input_and_final_takes_open_plus_game_seconds() {
        let mut m = Merge::default();
        // the event file read before the input that dates it, in the same batch
        m.push(Source::Events, 0, Pos::default(), json!({"n": 1, "t": 0}), 0);
        m.push(Source::Events, 1, Pos::default(), json!({"n": 2, "t": 5066}), 0);
        m.push(Source::Final, 0, Pos::default(), json!({"gameSeconds": 300.0}), 0);
        m.push(Source::Inputs, 0, Pos::default(), json!({"k": "open", "t": 1_000}), 0);
        m.settle(0, false);
        let l = m.release(None);
        assert_eq!(
            order(&l),
            [
                (Source::Inputs, 0, 1_000),
                (Source::Events, 0, 1_000),
                (Source::Events, 1, 6_066),
                (Source::Final, 0, 301_000)
            ]
        );
        assert_eq!(l[1].how, How::Sibling);
    }

    #[test]
    fn timings_take_their_sibling_fact_then_the_host_offset_then_the_previous_line() {
        let mut m = Merge::default();
        m.set_floor(1);
        let t = |a: &str, s: &str, p: &str, ms: i64| json!({"agent": a, "source": s, "phase": p, "ms": ms});
        m.push(Source::Timings, 0, Pos::default(), t("agent-3", "host", "start", 4879), 0);
        m.push(Source::Timings, 1, Pos::default(), t("agent-3", "guest", "boot", 4330), 0);
        m.push(Source::Timings, 2, Pos::default(), t("agent-2", "host", "start", 4999), 0);
        m.push(Source::Timings, 3, Pos::default(), t("agent-1", "guest", "runner-exit", 9), 0);
        m.push(Source::Facts, 0, Pos::default(),
            json!({"k": "timing", "phase": "boot", "ms": 4330, "agent": "agent-3", "atMs": 194_858}),
            0,
        );
        m.settle(0, false);
        let l = m.release(None);
        // host start = the boot fact; agent-2's start = the offset agent-3's showed
        assert_eq!(
            order(&l),
            [
                (Source::Timings, 0, 194_858),
                (Source::Timings, 1, 194_858),
                (Source::Facts, 0, 194_858),
                (Source::Timings, 2, 194_978)
            ]
        );
        assert_eq!(m.pending(), 1, "the unmatched guest line waits");
        m.settle(1_000, false);
        assert_eq!(m.pending(), 1);
        m.settle(STALE_MS, false);
        let l = m.release(None);
        assert_eq!((l[0].idx, l[0].t, l[0].how), (3, 194_978, How::Inherited));
    }

    #[test]
    fn with_no_previous_line_a_line_takes_the_floor_and_the_watermark_holds_lines() {
        let mut m = Merge::default();
        m.set_floor(77);
        m.push(
            Source::Timings,
            0,
            Pos::default(),
            json!({"agent": "a", "source": "guest", "phase": "x"}),
            0,
        );
        m.push(Source::Facts, 0, Pos::default(), json!({"k": "log", "atMs": 200}), 0);
        m.settle(0, true);
        assert_eq!(order(&m.release(Some(100))), [(Source::Timings, 0, 77)]);
        assert_eq!(order(&m.release(Some(199))), []);
        assert_eq!(order(&m.release(Some(200))), [(Source::Facts, 0, 200)]);
    }

    #[test]
    fn nothing_is_timed_before_the_plan() {
        let mut m = Merge::default();
        m.set_floor(1_000);
        m.push(Source::Services, 0, Pos::default(), json!({"svc": "gateway", "atMs": 991}), 0);
        m.push(Source::Facts, 0, Pos::default(), json!({"k": "log", "atMs": 1_005}), 0);
        m.settle(0, false);
        assert_eq!(
            order(&m.release(None)),
            [(Source::Services, 0, 1_000), (Source::Facts, 0, 1_005)]
        );
    }

    #[test]
    fn the_merge_state_survives_a_restart() {
        let mut m = Merge::default();
        m.push(Source::Inputs, 0, Pos::default(), json!({"k": "open", "t": 10}), 0);
        m.push(Source::Events, 0, Pos::default(), json!({"t": 5}), 0);
        m.settle(0, false);
        let text = serde_json::to_string(&m).unwrap();
        let mut r: Merge = serde_json::from_str(&text).unwrap();
        assert_eq!(order(&r.release(None)), [(Source::Inputs, 0, 10), (Source::Events, 0, 15)]);
    }
}
