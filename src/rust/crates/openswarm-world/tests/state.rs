//! The world state record (OpenSwarm #8 A12) through the sequencer: with a `state` object in the
//! config the world server writes `world/state.jsonl` with a snapshot at the open, every `every`
//! moves and at the close, and the world's diff after every other move, written off the engine's
//! thread and whole before `final.json`; without it, no file. The echo world keeps a state record.

use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Instant,
};

use openswarm_engine::{EchoWorld, Engine};
use openswarm_world::{
    core::{Core, CoreParts, Shared},
    log::{create_log, EventLog, Fatal, FileInputLog},
    state::{digest, Options, StateRecord},
    Clock,
};
use serde_json::{json, Value};

fn dir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("osw-state-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// A development core over a two-agent echo world with `state` in its config (or none).
fn core(out: &Path, state: Option<Value>) -> Core {
    core_of(out, json!(["agent-1", "agent-2"]), state)
}

fn core_of(out: &Path, agents: Value, state: Option<Value>) -> Core {
    core_at(out, out, agents, state)
}

/// A core whose record directory is `record`: `out` itself on development, the run's
/// `public/world/` on native (`run_profile`'s `record`, which also holds `final.json`).
fn core_at(out: &Path, record: &Path, agents: Value, state: Option<Value>) -> Core {
    // a budget no test reaches: an action early for its rate would be held for the sequencer's
    // loop, which these tests do not run
    let budget = json!({"actions": 1000, "perSecond": 1000, "burst": 1000});
    let mut config = json!({"agents": agents, "durationS": 60, "seed": 1, "budget": budget});
    if let Some(s) = state {
        config["state"] = s;
    }
    std::fs::create_dir_all(record).unwrap();
    let (events, feed) = EventLog::create(&record.join("events.jsonl")).unwrap();
    let events = Arc::new(Mutex::new(events));
    let fatal: Fatal = Arc::default();
    let mut log = FileInputLog::create(&out.join("inputs.jsonl")).unwrap();
    let sinks = openswarm_engine::Sinks {
        on_input: Box::new(move |i| {
            use openswarm_world::InputLog as _;
            log.append(i).map(|_| ()).map_err(openswarm_engine::SinkError::from_error)
        }),
        on_event: {
            let events = events.clone();
            Box::new(move |es| es.iter().for_each(|e| events.lock().unwrap().event(e)))
        },
    };
    let eng = Engine::new(&config, Box::new(EchoWorld::new()), sinks).unwrap();
    let state = Options::from_config(eng.config())
        .map(|o| StateRecord::new(StateRecord::path(out, record), o));
    let shared =
        Shared::new("echo".into(), eng.agents().iter().cloned().collect::<BTreeSet<_>>(), feed);
    let parts = CoreParts {
        eng,
        clock: Clock::start(),
        shared,
        events,
        fatal,
        out: record.to_path_buf(),
        stats: create_log(&record.join("stats.jsonl")).unwrap(),
        seal: None,
        state,
    };
    Core::new(parts).0
}

fn act(core: &mut Core, agent: &str, body: Value) -> Value {
    let (tx, rx) = tokio::sync::oneshot::channel();
    core.act(agent, body, Instant::now(), None, tx);
    rx.blocking_recv().expect("a reply").1
}

fn lines(path: &Path) -> Vec<Value> {
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

#[test]
fn every_move_has_a_diff_before_any_snapshot_and_rebuilds_its_state() {
    let out = dir("moves");
    let mut core = core(&out, Some(json!({"every": 3, "maxBytes": 4096})));
    assert_eq!(core.open()["ok"], true);
    let who = ["agent-1", "agent-2", "agent-2", "agent-1", "agent-2", "agent-1", "agent-1"];
    let mut want = vec![json!({"counts": {"agent-1": 0, "agent-2": 0}, "ticks": 0})];
    for (i, a) in who.iter().enumerate() {
        // a refused action between the moves is no move
        assert_eq!(act(&mut core, a, json!({"a": "nope"}))["ok"], false);
        assert_eq!(act(&mut core, a, json!({"a": "ping", "x": i}))["ok"], true);
        let mut next = want.last().unwrap().clone();
        next["counts"][*a] = (next["counts"][*a].as_i64().unwrap() + 1).into();
        want.push(next);
    }
    assert_eq!(core.close("test")["ok"], true);
    assert!(out.join("final.json").exists());
    let record = lines(&out.join("world/state.jsonl"));
    let kinds: Vec<(u64, &str, Option<&str>)> = record
        .iter()
        .map(|l| (l["n"].as_u64().unwrap(), l["kind"].as_str().unwrap(), l["point"].as_str()))
        .collect();
    assert_eq!(
        kinds,
        [
            (0, "snapshot", Some("open")),
            (1, "diff", None),
            (2, "diff", None),
            (3, "diff", None),
            (3, "snapshot", Some("move")),
            (4, "diff", None),
            (5, "diff", None),
            (6, "diff", None),
            (6, "snapshot", Some("move")),
            (7, "diff", None),
            (7, "snapshot", Some("close")),
        ]
    );
    // the state at every move, from the snapshot at or before it and the diffs after
    let mut state = Value::Null;
    for l in &record {
        assert_eq!(l["digest"], digest(&l["state"]), "{l}");
        let n = l["n"].as_u64().unwrap() as usize;
        if l["kind"] == "snapshot" {
            state = l["state"].clone();
        } else {
            openswarm_json_merge(&mut state, &l["state"]);
        }
        assert_eq!(state, want[n], "move {n}");
        assert!(l["t"].as_i64().unwrap() > 1_000_000_000_000, "the server's clock");
    }
    std::fs::remove_dir_all(&out).unwrap();
}

/// The native layout (run-record.md "A native run's `public/` directory"): the world server's
/// record directory is `public/world/`, and the state record is `public/world/state.jsonl` beside
/// `events.jsonl` and `final.json`, where the collector reads it and the bundle takes it.
#[test]
fn a_native_record_directory_holds_state_jsonl() {
    let out = dir("native");
    let record = out.join("public/world");
    // the engine config the native registration renders (`world.json`) for `[world] state`
    let mut core = core_at(
        &out,
        &record,
        json!(["agent-1", "agent-2"]),
        Some(json!({"every": 1024, "maxBytes": 262_144})),
    );
    assert_eq!(core.open()["ok"], true);
    assert_eq!(act(&mut core, "agent-1", json!({"a": "ping", "x": 1}))["ok"], true);
    assert_eq!(core.close("test")["ok"], true);
    assert!(record.join("final.json").exists());
    assert!(!out.join("world").exists(), "no development path on native");
    let record = lines(&record.join("state.jsonl"));
    let kinds: Vec<(u64, &str)> =
        record.iter().map(|l| (l["n"].as_u64().unwrap(), l["kind"].as_str().unwrap())).collect();
    assert_eq!(kinds, [(0, "snapshot"), (1, "diff"), (1, "snapshot")]);
    for l in &record {
        for k in ["n", "kind", "t", "g", "state", "digest"] {
            assert!(l.get(k).is_some(), "{k} in {l}");
        }
        assert_eq!(l["digest"], digest(&l["state"]), "{l}");
    }
    std::fs::remove_dir_all(&out).unwrap();
}

#[test]
fn no_state_object_no_record() {
    let out = dir("off");
    let mut core = core(&out, None);
    assert_eq!(core.open()["ok"], true);
    assert_eq!(act(&mut core, "agent-1", json!({"a": "ping", "x": 1}))["ok"], true);
    assert_eq!(core.close("test")["ok"], true);
    assert!(!out.join("world").exists(), "a run that records no state writes nothing for it");
    std::fs::remove_dir_all(&out).unwrap();
}

#[test]
fn a_snapshot_over_the_cap_is_recorded_as_skipped() {
    let out = dir("cap");
    // a hundred agents' counts are over 1 KiB of state
    let mut core = core_of(&out, json!(100), Some(json!({"every": 1, "maxBytes": 1024})));
    assert_eq!(core.open()["ok"], true);
    assert_eq!(act(&mut core, "agent-7", json!({"a": "ping", "x": 1}))["ok"], true);
    assert_eq!(core.close("test")["ok"], true);
    let record = lines(&out.join("world/state.jsonl"));
    let kinds: Vec<(u64, &str)> =
        record.iter().map(|l| (l["n"].as_u64().unwrap(), l["kind"].as_str().unwrap())).collect();
    assert_eq!(
        kinds,
        [(0, "snapshot"), (1, "diff"), (1, "snapshot"), (1, "snapshot")],
        "the open, the move's diff before its snapshot, and the close: {record:?}"
    );
    assert_eq!(record[1]["digest"], digest(&record[1]["state"]), "the diff is kept");
    for l in [&record[0], &record[2], &record[3]] {
        assert_eq!((l["state"].clone(), l["digest"].clone()), (Value::Null, Value::Null));
        assert_eq!(l["skipped"], "too-large");
        assert!(l["bytes"].as_u64().unwrap() > 1024, "{l}");
    }
    std::fs::remove_dir_all(&out).unwrap();
}

/// RFC 7396, as the readers apply it (the collector's `world_state::merge_patch`).
fn openswarm_json_merge(target: &mut Value, patch: &Value) {
    let Value::Object(p) = patch else {
        *target = patch.clone();
        return;
    };
    if !target.is_object() {
        *target = json!({});
    }
    let t = target.as_object_mut().unwrap();
    for (k, v) in p {
        if v.is_null() {
            t.remove(k);
        } else {
            openswarm_json_merge(t.entry(k.clone()).or_insert(Value::Null), v);
        }
    }
}
