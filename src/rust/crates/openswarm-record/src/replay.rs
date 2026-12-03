//! `openswarm replay <run>` (SPEC §3.5, ADR `src/docs/RUST_RECORDING.md`): the recording's declared
//! format picks a reader ([`crate::format::READERS`]); the reader checks every record file with
//! safe, bounded reads and strict validation, resolves the world through the trusted registry
//! (never from the recording), feeds `inputs.jsonl` to a fresh engine and requires `events.jsonl`
//! and `final.json` byte for byte (canonical JSON). The verdict goes to `replay.json`. A refusal is
//! a verdict with `match: false`, the reason and its kind; it never runs anything.

use std::path::{Path, PathBuf};

use openswarm_engine::{compare, event_line, Engine, Recorder, State, StateAnswer};
use openswarm_proto::{canonical, state_digest, Event, Input};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::{
    error::RecordError,
    files,
    format::RecordFormat,
    safe::{self, Budget},
    strict,
    world::{Hosts, RecordedWorld},
};

/// The largest `world.json`.
pub const MAX_WORLD: u64 = 64 << 10;
/// The largest `final.json`.
pub const MAX_FINAL: u64 = 1 << 20;
/// The largest `manifest.json` (it lists every file's digest).
pub const MAX_MANIFEST: u64 = 4 << 20;
/// Most inputs in one record (the legacy `INPUT_LIMIT`).
pub const INPUT_LIMIT: usize = 100_000;
/// Most events in one record (the legacy `EVENT_LIMIT`).
pub const EVENT_LIMIT: usize = 1_000_000;
/// The input kinds a record may hold.
pub const INPUT_KINDS: &[&str] = &["open", "act", "close"];
/// The largest state snapshot asked of a replayed world when the config names none.
pub const STATE_MAX_BYTES: usize = 256 * 1024;

/// What a replay produced: the inputs it applied, its events, its final state and the state
/// digests at the record's snapshots (`None` where the replayed world gave none).
type Replayed = (Vec<Input>, Vec<Event>, Value, Vec<Option<String>>);

/// `replay.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Verdict {
    /// Every event and the final state matched.
    #[serde(rename = "match")]
    pub matched: bool,
    /// Events in the record.
    pub events: usize,
    /// Inputs fed.
    pub inputs: usize,
    /// Where the replay first differs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_mismatch: Option<FirstMismatch>,
    /// Why the replay could not run or was refused; `match` is then false.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// The kind of refusal ([`RecordError::kind`]), when `error` is set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refused: Option<String>,
    /// The world the registry resolved (a program's argv, or `native:<name>`); empty when none was
    /// resolved.
    pub world: Vec<String>,
    /// The recording format verified.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub record_format: Option<RecordFormat>,
}

impl Verdict {
    /// The verdict for a refusal or failure: no match, the reason and its kind.
    pub fn refused(e: &RecordError, world: Vec<String>) -> Verdict {
        Verdict {
            matched: false,
            events: 0,
            inputs: 0,
            first_mismatch: None,
            error: Some(format!("{e}")),
            refused: Some(e.kind().into()),
            world,
            record_format: None,
        }
    }
}

/// The first difference.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FirstMismatch {
    /// The event index (0-based), or the number of events for the final state.
    pub index: usize,
    /// `event`, `final` or `state` (for `state`, `index` is the state record's line, 0-based).
    pub what: String,
    /// The recorded line (canonical JSON), if any.
    pub expected: Option<String>,
    /// The replayed line, if any.
    pub got: Option<String>,
}

/// What a reader found when the replay matched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verified {
    /// Events in the record.
    pub events: usize,
    /// Inputs fed.
    pub inputs: usize,
    /// How `replay.json` names the world.
    pub world: Vec<String>,
    /// The format verified.
    pub format: RecordFormat,
}

/// Verify `run`: the declared format's reader, or a refusal. A world program's stderr is discarded.
pub fn verify(run: &Path, hosts: &Hosts) -> Result<Verified, RecordError> {
    verify_with_log(run, hosts, None)
}

/// Replay `run` and publish the verdict. Nothing is ever written into a record that was refused:
/// the verdict goes to the caller (and `openswarm replay` prints it); with `evidence`, a trusted
/// directory of the caller's (the live run's own directory, or `--evidence`), the verdict is
/// published there as `replay.json` through [`crate::publish::publish`] (temporary, fsync, rename,
/// directory fsync; never through a symlink), and an SDK world program's stderr goes to
/// `replay-world-program.log` there, created new and no-follow. A matched or mismatched record (one
/// that passed every check) also gets its `replay.json` published into the record itself,
/// the same way. The `Err` is only a verdict that could not be published.
pub fn replay_run(
    run: &Path,
    hosts: &Hosts,
    evidence: Option<&Path>,
) -> Result<Verdict, RecordError> {
    let log = evidence.map(|e| e.join(REPLAY_LOG));
    let v = match verify_with_log(run, hosts, log.as_deref()) {
        Ok(ok) => Verdict {
            matched: true,
            events: ok.events,
            inputs: ok.inputs,
            first_mismatch: None,
            error: None,
            refused: None,
            world: ok.world,
            record_format: Some(ok.format),
        },
        Err(RecordError::Mismatch { index, what, expected, got }) => Verdict {
            matched: false,
            events: 0,
            inputs: 0,
            first_mismatch: Some(FirstMismatch { index, what: what.into(), expected, got }),
            error: None,
            refused: None,
            world: Vec::new(),
            record_format: None,
        },
        Err(e) => Verdict::refused(&e, Vec::new()),
    };
    let mut text = serde_json::to_vec_pretty(&v).map_err(|e| RecordError::Durability {
        path: PathBuf::from(files::REPLAY),
        op: "encode",
        source: std::io::Error::other(e),
    })?;
    text.push(b'\n');
    if let Some(e) = evidence {
        crate::publish::publish(&e.join(files::REPLAY), &text)?;
    }
    // a record that passed every check carries its own verdict; a refused one is never written into
    if v.refused.is_none() && evidence.is_none_or(|e| e != run) {
        crate::publish::publish(&run.join(files::REPLAY), &text)?;
    }
    Ok(v)
}

/// The world program's stderr during a replay, in the evidence directory.
pub const REPLAY_LOG: &str = "replay-world-program.log";

/// [`verify`] with the SDK world program's stderr sent to `log` (created new, no-follow; `None`
/// discards it).
pub fn verify_with_log(
    run: &Path,
    hosts: &Hosts,
    log: Option<&Path>,
) -> Result<Verified, RecordError> {
    let fmt = crate::format::declared(run)?;
    let reader = crate::format::reader(&fmt)?;
    reader(run, hosts, log)
}

/// Verify `run` with a world the caller supplies instead of one from the registry: the guest
/// profile's replay inside its registered deployment (the Witness's engine over the replay guest's
/// stream). Every record check is the same as [`verify`]'s; `world.json` and the manifest's copy
/// must still agree, and only a guest record (`via: "guest"`) is accepted: a host program record
/// replays through the registry ([`verify`]). Nothing from the recording chooses or starts the
/// world.
// FOLLOW-UP: world-transcript.jsonl and world-verdict.json (required for via guest) are checked by
// publish::seal and the guest reader; this reader does not read them yet.
pub fn verify_with(
    run: &Path,
    world: Box<dyn openswarm_engine::World>,
) -> Result<Verified, RecordError> {
    let fmt = crate::format::declared(run)?;
    let reader = crate::format::supplied_reader(&fmt)?;
    reader(run, world)
}

/// A log file for a world program, created new in a trusted directory (never an existing entry,
/// never through a symlink) and handed to the program by path.
pub fn create_log(path: &Path) -> Result<(), RecordError> {
    match crate::publish::create_new(path, 0o644) {
        Ok(f) => {
            drop(f);
            Ok(())
        }
        Err(RecordError::Durability { path, op, source }) => Err(RecordError::UnsafeFile {
            path,
            op,
            why: format!("the replay log must be a new file: {source}"),
            source: Some(source),
        }),
        Err(e) => Err(e),
    }
}

/// Format `openswarm-run/1`.
pub mod v1 {
    use super::*;

    /// The reader for `openswarm-run/1`: see the module docs. `log`: where an SDK world program's
    /// stderr goes (a new file in a trusted directory, [`super::create_log`]); never a path
    /// under the record.
    pub fn verify(run: &Path, hosts: &Hosts, log: Option<&Path>) -> Result<Verified, RecordError> {
        verify_from(run, Supply::Registry { hosts, log })
    }

    /// The reader with a caller-supplied world ([`super::verify_with`]).
    pub fn verify_with(
        run: &Path,
        world: Box<dyn openswarm_engine::World>,
    ) -> Result<Verified, RecordError> {
        verify_from(run, Supply::World(world))
    }

    enum Supply<'a> {
        Registry { hosts: &'a Hosts, log: Option<&'a Path> },
        World(Box<dyn openswarm_engine::World>),
    }

    fn verify_from(run: &Path, supply: Supply<'_>) -> Result<Verified, RecordError> {
        let mut budget = Budget::new(safe::MAX_EVIDENCE_BYTES);
        let fmt = crate::format::declared(run)?;

        let config = read_doc(run, files::CONFIG, crate::format::MAX_CONFIG, &mut budget)?;
        let world_doc = read_doc(run, files::WORLD, MAX_WORLD, &mut budget)?;
        let recorded_world = RecordedWorld::from_doc(files::WORLD, world_doc)?;
        let manifest_world = if safe::exists(&run.join(files::MANIFEST)) {
            let m = read_doc(run, files::MANIFEST, MAX_MANIFEST, &mut budget)?;
            let w = m
                .get("world")
                .cloned()
                .ok_or_else(|| RecordError::invalid(files::MANIFEST, "no world"))?;
            let Value::Object(w) = w else {
                return Err(RecordError::field(files::MANIFEST, None, None, "world", "an object"));
            };
            Some(RecordedWorld::from_doc(files::MANIFEST, w)?)
        } else {
            None
        };
        // the registry (or the caller) decides what runs; the recording's argv is never consulted
        let resolved = match &supply {
            Supply::Registry { hosts, .. } => Some(crate::registry::resolve_recorded(
                &recorded_world,
                manifest_world.as_ref(),
                hosts,
            )?),
            Supply::World(_) => {
                crate::registry::agree(&recorded_world, manifest_world.as_ref())?;
                if let RecordedWorld::Program(w) = &recorded_world {
                    return Err(RecordError::WorldRegistry {
                        name: strict::cut(&w.name, 120),
                        why: crate::registry::SUPPLIED_GUEST_ONLY.into(),
                    });
                }
                None
            }
        };

        let inputs = inputs(run, &mut budget)?;
        let events = events(run, inputs.len() as u64, &mut budget)?;
        let fin = final_state(run, &inputs, &events, &mut budget)?;
        let states = states(run, &mut budget)?;

        let (program, name, describe) = match (supply, resolved) {
            (Supply::Registry { log, .. }, Some(world)) => {
                let log = match (world.entry.kind, log) {
                    (crate::registry::Kind::Sdk, Some(p)) => {
                        super::create_log(p)?;
                        Some(p.to_path_buf())
                    }
                    _ => None,
                };
                (world.start(log)?, world.entry.name.to_string(), world.describe())
            }
            (Supply::World(w), _) => {
                let name = recorded_world.name().to_string();
                let describe = match &recorded_world {
                    RecordedWorld::Guest(_) => vec![format!("guest:{name}")],
                    RecordedWorld::Program(_) => vec![format!("supplied:{name}")],
                };
                (w, name, describe)
            }
            (Supply::Registry { .. }, None) => {
                return Err(RecordError::invalid(files::WORLD, "no world resolved"));
            }
        };
        let checks: Vec<&strict::StateLine> =
            states.iter().filter(|l| l.snapshot && l.state.is_some()).collect();
        let max_state = config
            .get("state")
            .and_then(|s| s.get("maxBytes"))
            .and_then(Value::as_u64)
            .map_or(STATE_MAX_BYTES, |m| m as usize);
        let (applied, got, got_final, got_states) =
            replay(&Value::Object(config), program, &inputs, &fin, &name, &checks, max_state)?;
        for (i, (rec, app)) in inputs.iter().zip(&applied).enumerate() {
            let (a, b) = (
                canonical(&serde_json::to_value(rec).unwrap_or(Value::Null)),
                canonical(&serde_json::to_value(app).unwrap_or(Value::Null)),
            );
            if a != b {
                return Err(RecordError::Validation {
                    file: files::INPUTS,
                    line: Some(i + 1),
                    seq: Some(rec.seq),
                    field: None,
                    why: format!(
                        "does not match the input the engine applied: recorded {}, applied {}",
                        strict::cut(&a, 200),
                        strict::cut(&b, 200)
                    ),
                });
            }
        }
        if applied.len() != inputs.len() {
            return Err(RecordError::invalid(
                files::INPUTS,
                format!("{} inputs recorded, the engine applied {}", inputs.len(), applied.len()),
            ));
        }
        if let Some(m) = compare(&events, &fin, &got, &got_final) {
            return Err(RecordError::Mismatch {
                index: m.index,
                what: m.what,
                expected: m.expected,
                got: m.got,
            });
        }
        // the world state record: every kept snapshot was reached by the replay (a zip alone
        // would leave one past the replay's last move unchecked), every kept snapshot's digest is
        // its state's, and the replayed world's state at the same move has the same digest
        if got_states.len() != checks.len() {
            let (index, expected) = match checks.get(got_states.len()) {
                Some(l) => (
                    l.line - 1,
                    format!("n={} {}: {}", l.n, point(l), l.digest.as_deref().unwrap_or("")),
                ),
                None => (events.len(), format!("{} snapshots", checks.len())),
            };
            return Err(RecordError::Mismatch {
                index,
                what: "state",
                expected: Some(expected),
                got: Some(format!(
                    "the replay took {} of {} recorded snapshots",
                    got_states.len(),
                    checks.len()
                )),
            });
        }
        for (l, replayed) in checks.iter().zip(&got_states) {
            let recorded = l.digest.clone().unwrap_or_default();
            let of_line = l.state.as_ref().map(state_digest);
            let at = |d: Option<String>| d.map(|d| format!("n={} {}: {d}", l.n, point(l)));
            if of_line.as_deref() != Some(recorded.as_str()) {
                return Err(RecordError::Mismatch {
                    index: l.line - 1,
                    what: "state",
                    expected: at(Some(recorded)),
                    got: at(of_line.map(|d| format!("{d} (the recorded state's own digest)"))),
                });
            }
            if replayed.as_deref() != Some(recorded.as_str()) {
                return Err(RecordError::Mismatch {
                    index: l.line - 1,
                    what: "state",
                    expected: at(Some(recorded)),
                    got: at(replayed.clone()).or(Some("no state from the replayed world".into())),
                });
            }
        }
        Ok(Verified { events: events.len(), inputs: inputs.len(), world: describe, format: fmt })
    }

    fn read_doc(
        run: &Path,
        name: &'static str,
        max: u64,
        budget: &mut Budget,
    ) -> Result<Map<String, Value>, RecordError> {
        let raw = safe::read(&run.join(name), max, budget)?;
        strict::document(name, &raw)
    }

    fn require(run: &Path, name: &'static str, why: &str) -> Result<(), RecordError> {
        if safe::exists(&run.join(name)) {
            Ok(())
        } else {
            Err(RecordError::invalid(name, format!("missing: {why}")))
        }
    }

    /// Read and validate `inputs.jsonl` through the shared pure validator.
    pub fn inputs(run: &Path, budget: &mut Budget) -> Result<Vec<Input>, RecordError> {
        require(run, files::INPUTS, "a run records every input")?;
        strict::inputs(&safe::read(&run.join(files::INPUTS), safe::MAX_EVIDENCE_BYTES, budget)?)
    }

    /// Read and validate `events.jsonl` through the shared pure validator.
    pub fn events(run: &Path, inputs: u64, budget: &mut Budget) -> Result<Vec<Event>, RecordError> {
        require(run, files::EVENTS, "a run records every event")?;
        strict::events(
            &safe::read(&run.join(files::EVENTS), safe::MAX_EVIDENCE_BYTES, budget)?,
            inputs,
        )
    }

    /// Read and validate `world/state.jsonl` when the run recorded one (an absent file: no
    /// world state record, nothing to compare).
    pub fn states(run: &Path, budget: &mut Budget) -> Result<Vec<strict::StateLine>, RecordError> {
        let path = run.join(files::STATE);
        if !safe::exists(&path) {
            return Ok(Vec::new());
        }
        strict::states(&safe::read(&path, safe::MAX_EVIDENCE_BYTES, budget)?)
    }

    fn point(l: &strict::StateLine) -> &str {
        l.point.as_deref().unwrap_or("diff")
    }

    /// `final.json`, strictly: present, an object, `state` closed, counting exactly the inputs and
    /// events on disk, and a terminal input log: a `close` input last unless the game ended on
    /// its time limit (SPEC §3.5) or never opened.
    pub fn final_state(
        run: &Path,
        inputs: &[Input],
        events: &[Event],
        budget: &mut Budget,
    ) -> Result<Value, RecordError> {
        const F: &str = files::FINAL;
        require(run, F, "the game never closed, or its final state was never published")?;
        let fin = read_doc(run, F, MAX_FINAL, budget)?;
        let f = |field: &'static str, why: String| RecordError::field(F, None, None, field, why);
        if fin.get("state").and_then(Value::as_str) != Some("closed") {
            return Err(f("state", "not \"closed\": no terminal record".into()));
        }
        let Some(reason) = fin.get("closeReason").and_then(Value::as_str) else {
            return Err(f("closeReason", "missing or not text".into()));
        };
        if fin.get("inputs").and_then(Value::as_u64) != Some(inputs.len() as u64) {
            return Err(f(
                "inputs",
                format!(
                    "{} does not count the {} inputs on disk",
                    fin.get("inputs").unwrap_or(&Value::Null),
                    inputs.len()
                ),
            ));
        }
        if fin.get("events").and_then(Value::as_u64) != Some(events.len() as u64) {
            return Err(f(
                "events",
                format!(
                    "{} is not the final cursor: {} events on disk",
                    fin.get("events").unwrap_or(&Value::Null),
                    events.len()
                ),
            ));
        }
        let opened = inputs.iter().any(|i| i.k == "open");
        let closed_by_input = inputs.last().is_some_and(|i| i.k == "close");
        if opened && !closed_by_input && reason != "time limit" {
            return Err(RecordError::invalid(
                files::INPUTS,
                format!(
                    "no close input ends the log, yet final.json says closed: {:?}",
                    strict::cut(reason, 80)
                ),
            ));
        }
        Ok(Value::Object(fin))
    }

    /// Feed the inputs, as [`openswarm_engine::replay`] does, plus the one close that is not an
    /// input: a game closed before it opened (a run whose preflight failed) has no `close`
    /// input, so the fresh game is closed with the recorded reason before comparing. The world's
    /// state is asked for exactly where the live run kept a snapshot (`checks`, in record order:
    /// right after the open, after the `n`-th accepted action, at the close) and nowhere else.
    /// Answers `(applied inputs, events, final state, the state digests at the checks)`.
    fn replay(
        config: &Value,
        world: Box<dyn openswarm_engine::World>,
        inputs: &[Input],
        recorded: &Value,
        name: &str,
        checks: &[&strict::StateLine],
        max_state: usize,
    ) -> Result<Replayed, RecordError> {
        let rec = Recorder::new();
        let mut eng = Engine::new(config, world, rec.sinks()).map_err(|e| RecordError::World {
            name: name.into(),
            why: e.to_string(),
            source: None,
        })?;
        let mut states = Vec::with_capacity(checks.len());
        let mut next = checks.iter().peekable();
        let mut take = |eng: &mut Engine, point: &str| {
            while let Some(l) = next.peek() &&
                l.n == eng.moves() &&
                l.point.as_deref() == Some(point)
            {
                next.next();
                states.push(match eng.world_state(max_state) {
                    StateAnswer::Value(v) => Some(state_digest(&v)),
                    _ => None,
                });
            }
        };
        let mut last = 0;
        for i in inputs {
            last = i.t;
            match i.k.as_str() {
                "open" => {
                    eng.open(i.t);
                    if eng.opened().is_some() {
                        take(&mut eng, "open");
                    }
                }
                "act" => {
                    // the recorded request id rides on the replayed input, so the replay's own
                    // input line is the record's line
                    let before = eng.moves();
                    eng.act_for(
                        i.t,
                        i.agent.as_deref().unwrap_or_default(),
                        i.body.as_ref().unwrap_or(&Value::Null),
                        i.req.as_deref(),
                    );
                    if eng.moves() > before {
                        take(&mut eng, "move");
                    }
                }
                "close" => {
                    eng.close(i.t, i.why.as_deref().unwrap_or("closed"));
                }
                _ => {}
            }
            if eng.state() == State::Closed {
                take(&mut eng, "close");
            }
        }
        match eng.state() {
            State::Open => {
                if let Some(o) = eng.opened() {
                    eng.advance(o + eng.duration_ms());
                }
            }
            State::Waiting if recorded["state"] == "closed" => {
                eng.close(last, recorded["closeReason"].as_str().unwrap_or("closed"));
            }
            _ => {}
        }
        if eng.state() == State::Closed {
            take(&mut eng, "close");
        }
        let fin = eng.final_state();
        Ok((rec.inputs(), rec.events(), fin, states))
    }

    /// The canonical line of one event (what the comparison sees), for tests and tools.
    pub fn line(e: &Event) -> String {
        event_line(e)
    }
}
