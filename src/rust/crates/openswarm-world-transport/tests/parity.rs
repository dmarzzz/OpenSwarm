//! Parity with the lab (SPEC §7 item 5): games the lab's Python engine recorded with its scripted
//! agents (`tests/parity/record_lab.py` → `tests/fixtures/lab-<task>-<agents>/`), replayed through
//! this engine with the Python world program of the same task, must emit the same events and final
//! state byte for byte after canonical JSON. `FIXTURES` lists every recorded game with the SDK
//! registry name of its world; one test per fixture.
//!
//! A world the SDK does not register yet fails its test (it never skips): the failure names the
//! world and quotes the SDK's own error, so a fixture recorded ahead of the port is a visible
//! to-do, not a green run.
//!
//! `OPENSWARM_PARITY_FIXTURE` points the negative test at another copy of the market fixture (to
//! show that a changed event fails); `OPENSWARM_PYTHON` names the interpreter for the world program
//! (default: the workspace's `.venv`, else `python3`).

use std::{
    path::{Path, PathBuf},
    process::Command,
};

use openswarm_engine::{compare, event_line, replay};
use openswarm_proto::{Event, Input};
use openswarm_world_transport::{ProgramOptions, ProgramWorld};
use serde_json::Value;

/// (fixture directory under `tests/fixtures`, the world's name in the SDK registry
/// `openswarm.worlds.BUILTIN`). The lab's `echo` task is registered as `lab-echo` (the SDK has a
/// donor `echo` of its own); the task name the fixture's events carry stays `echo`.
const FIXTURES: &[(&str, &str)] = &[
    ("lab-market-8", "market"),
    ("lab-sites-12", "sites"),
    ("lab-jobs-12", "jobs"),
    ("lab-recall-12", "recall"),
    ("lab-echo-12", "lab-echo"),
    ("lab-blackout-12", "blackout"),
    ("lab-relay-12", "relay"),
    ("lab-assembly-12", "assembly"),
    ("lab-dispatch-12", "dispatch"),
    ("lab-escrow-12", "escrow"),
    ("lab-audit-12", "audit"),
    ("lab-quorum-12", "quorum"),
    ("lab-wildfire-12", "wildfire"),
    ("lab-dossier-12", "dossier"),
];

/// The fixture the negative test works on: `OPENSWARM_PARITY_FIXTURE`, else the committed market
/// game.
const NEGATIVE: (&str, &str) = FIXTURES[0];

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn fixture_dir(name: &str) -> PathBuf {
    root().join("tests/fixtures").join(name)
}

fn read(dir: &Path, name: &str) -> String {
    let path = dir.join(name);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

fn lines<T: serde::de::DeserializeOwned>(dir: &Path, name: &str) -> Vec<T> {
    read(dir, name)
        .lines()
        .enumerate()
        .map(|(i, l)| serde_json::from_str(l).unwrap_or_else(|e| panic!("{name}:{}: {e}", i + 1)))
        .collect()
}

fn python() -> String {
    if let Ok(p) = std::env::var("OPENSWARM_PYTHON") {
        return p;
    }
    let venv = root().join(".venv/bin/python");
    if venv.exists() {
        venv.display().to_string()
    } else {
        "python3".into()
    }
}

/// The world program `name` from `py/openswarm`'s registry, run from the source tree. A name the
/// registry does not know fails here, before anything is replayed, with the SDK's own error.
fn world(name: &str) -> Box<ProgramWorld> {
    let py = python();
    let ok = Command::new(&py)
        .args(["-IB", "-c", "import sys; sys.exit(sys.version_info < (3, 11))"])
        .status()
        .is_ok_and(|s| s.success());
    assert!(
        ok,
        "{py} is not Python >= 3.11 (the SDK's floor): run `uv sync` or set OPENSWARM_PYTHON"
    );
    let src = root().join("py/openswarm/src").display().to_string();
    let probe =
        format!("import sys; sys.path.insert(0, {src:?}); from openswarm.host import load_world; load_world({name:?})");
    let out = Command::new(&py)
        .args(["-IB", "-c", &probe])
        .output()
        .unwrap_or_else(|e| panic!("run {py}: {e}"));
    assert!(
        out.status.success(),
        "the world {name:?} is not registered in the Python SDK (py/openswarm/src/openswarm/worlds/__init__.py, \
         BUILTIN): port it and register it under this name, or fix the name in FIXTURES\n  {}",
        String::from_utf8_lossy(&out.stderr).trim()
    );
    let code =
        format!("import sys; sys.path.insert(0, {src:?}); from openswarm.host import main; sys.exit(main([{name:?}]))");
    let argv = [py, "-IB".into(), "-c".into(), code];
    let opts = ProgramOptions { call_ms: 5_000, init_ms: 30_000, stderr: None };
    Box::new(ProgramWorld::spawn(&argv, opts).unwrap_or_else(|e| panic!("spawn {argv:?}: {e}")))
}

struct Record {
    dir: PathBuf,
    config: Value,
    inputs: Vec<Input>,
    events: Vec<Event>,
    fin: Value,
}

fn record(dir: PathBuf) -> Record {
    Record {
        config: serde_json::from_str(&read(&dir, "config.json")).expect("config.json"),
        inputs: lines(&dir, "inputs.jsonl"),
        events: lines(&dir, "events.jsonl"),
        fin: serde_json::from_str(&read(&dir, "final.json")).expect("final.json"),
        dir,
    }
}

/// Fail with the first difference, both lines in full.
fn assert_same(
    fixture: &str,
    expected: &[Event],
    expected_final: &Value,
    got: &[Event],
    got_final: &Value,
) {
    if let Some(m) = compare(expected, expected_final, got, got_final) {
        panic!(
            "{fixture}: parity with the lab broke at {} {} (of {} recorded events, {} replayed)\n  lab:  {}\n  rust: {}",
            m.what,
            m.index,
            expected.len(),
            got.len(),
            m.expected.as_deref().unwrap_or("<the record ended>"),
            m.got.as_deref().unwrap_or("<the replay ended>"),
        );
    }
}

/// Replay one fixture through the engine with its world and check it byte for byte; returns the
/// record for any task-specific check on top.
fn parity(fixture: &str, world_name: &str) -> Record {
    let r = record(fixture_dir(fixture));
    // the record is canonical as the lab wrote it: our writer must reproduce Python's bytes line
    // for line
    for (i, (line, e)) in read(&r.dir, "events.jsonl").lines().zip(&r.events).enumerate() {
        assert_eq!(event_line(e), line, "{fixture}/events.jsonl:{} does not round-trip", i + 1);
    }
    let (got, gfin) = replay(&r.config, world(world_name), &r.inputs).expect("replay");
    assert_same(fixture, &r.events, &r.fin, &got, &gfin);
    // the game is a real one: refusals (the non-printable action names among them), standings, the
    // time limit
    let kinds = |k: &str| r.events.iter().filter(|e| e.kind == k).count();
    assert!(kinds("task.refused") >= 10 && kinds("score") > 0, "{fixture}: a thin game");
    assert_eq!(r.fin["closeReason"], "time limit", "{fixture}");
    r
}

macro_rules! parity_tests {
    ($($test:ident => $i:expr),* $(,)?) => {
        $(
            #[test]
            fn $test() {
                let (fixture, world_name) = FIXTURES[$i];
                parity(fixture, world_name);
            }
        )*
        /// Every FIXTURES entry has exactly one test: index 0 (market) above, the others here.
        #[test]
        fn every_fixture_has_a_test() {
            let mut seen = vec![0usize, $($i),*];
            seen.sort_unstable();
            let all: Vec<usize> = (0..FIXTURES.len()).collect();
            assert_eq!(seen, all, "add a parity_<task> test for the new FIXTURES entry");
        }
    };
}

#[test]
fn parity_market() {
    let (fixture, world_name) = FIXTURES[0];
    let r = parity(fixture, world_name);
    assert!(r.fin["task_final"]["trades"].as_i64().unwrap_or(0) >= 10, "{}", r.fin["task_final"]);
}

parity_tests! {
    parity_sites => 1,
    parity_jobs => 2,
    parity_recall => 3,
    parity_echo => 4,
    parity_blackout => 5,
    parity_relay => 6,
    parity_assembly => 7,
    parity_dispatch => 8,
    parity_escrow => 9,
    parity_audit => 10,
    parity_quorum => 11,
    parity_wildfire => 12,
    parity_dossier => 13,
}

#[test]
fn parity_catches_one_changed_event() {
    let (fixture, world_name) = NEGATIVE;
    let dir = std::env::var_os("OPENSWARM_PARITY_FIXTURE")
        .map_or_else(|| fixture_dir(fixture), PathBuf::from);
    let r = record(dir);
    let (got, gfin) = replay(&r.config, world(world_name), &r.inputs).expect("replay");
    let at = r
        .events
        .iter()
        .position(|e| e.kind == "task.post" && e.data["type"] == "trade")
        .expect("a trade");
    let mut bad = r.events.clone();
    bad[at].data["price"] = Value::from(bad[at].data["price"].as_i64().unwrap_or(0) + 1);
    let m = compare(&bad, &r.fin, &got, &gfin).expect("a changed price is a mismatch");
    assert_eq!((m.index, m.what), (at, "event"));
    assert_eq!(m.got, Some(event_line(&r.events[at])));
    let mut fin = r.fin.clone();
    fin["scores"]["agent-1"] = Value::from(-1);
    let m = compare(&r.events, &fin, &got, &gfin).expect("a changed score is a mismatch");
    assert_eq!((m.index, m.what), (r.events.len(), "final"));
}
