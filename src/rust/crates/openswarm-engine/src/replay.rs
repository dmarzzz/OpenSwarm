//! Replay: feed recorded inputs to a fresh engine and compare what it emits with the record (SPEC
//! §3.5).

use openswarm_proto::{canonical, Event, Input};
use serde_json::Value;

use crate::{
    engine::{Engine, Recorder, State},
    world::World,
    EngineError,
};

/// This engine crate's version: what pins a native world compiled into it (`openswarm-record`'s
/// registry).
pub const ENGINE_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Feed `inputs` to a fresh engine for `config` around `world`: `(events, final state)`. A game the
/// inputs leave open ended on its time limit (a timer, not an input), so it is advanced to its full
/// length, as the lab's replay does.
pub fn replay(
    config: &Value,
    world: Box<dyn World>,
    inputs: &[Input],
) -> Result<(Vec<Event>, Value), EngineError> {
    let rec = Recorder::new();
    let mut eng = Engine::new(config, world, rec.sinks())?;
    for i in inputs {
        match i.k.as_str() {
            "open" => {
                eng.open(i.t);
            }
            "act" => {
                // the recorded request id rides on the replayed input (SPEC §3.2)
                eng.act_for(
                    i.t,
                    i.agent.as_deref().unwrap_or_default(),
                    i.body.as_ref().unwrap_or(&Value::Null),
                    i.req.as_deref(),
                );
            }
            "close" => {
                eng.close(i.t, i.why.as_deref().unwrap_or("closed"));
            }
            _ => {}
        }
    }
    if eng.state() == State::Open &&
        let Some(o) = eng.opened()
    {
        eng.advance(o + eng.duration_ms());
    }
    let fin = eng.final_state();
    Ok((rec.events(), fin))
}

/// The first place a replay differs from the record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mismatch {
    /// The event index (0-based), or the number of events for a final-state mismatch.
    pub index: usize,
    /// `event` or `final`.
    pub what: &'static str,
    /// The recorded line (canonical JSON), or `None` if the record ended first.
    pub expected: Option<String>,
    /// The replayed line (canonical JSON), or `None` if the replay ended first.
    pub got: Option<String>,
}

/// One event as canonical JSON (what replay compares).
pub fn event_line(e: &Event) -> String {
    canonical(&serde_json::to_value(e).unwrap_or(Value::Null))
}

/// Compare a recorded game with a replay, byte for byte after canonical JSON: every event in order,
/// then the final state. `None` when they match.
pub fn compare(
    expected: &[Event],
    expected_final: &Value,
    got: &[Event],
    got_final: &Value,
) -> Option<Mismatch> {
    for i in 0..expected.len().max(got.len()) {
        let a = expected.get(i).map(event_line);
        let b = got.get(i).map(event_line);
        if a != b {
            return Some(Mismatch { index: i, what: "event", expected: a, got: b });
        }
    }
    let (a, b) = (canonical(expected_final), canonical(got_final));
    (a != b).then_some(Mismatch {
        index: expected.len(),
        what: "final",
        expected: Some(a),
        got: Some(b),
    })
}
