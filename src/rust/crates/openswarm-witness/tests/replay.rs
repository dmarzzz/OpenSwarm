//! `replay::verify` over a sealed record, with the replay guest played by an in-process world
//! served over a Unix stream pair through `StreamWorld`; `write_verdict` publishes once.

mod fixtures;

use std::{collections::BTreeMap, fs, os::unix::net::UnixStream, path::Path, time::Duration};

use fixtures::{serve_world, TempDir};
use openswarm_engine::{
    event_line, ActOutcome, EchoWorld, Effect, Engine, Recorder, World, WorldInfo, WorldResult,
};
use openswarm_proto::canonical;
use openswarm_witness::{
    replay::{verify, write_replay_verdict, write_verdict, ReplayOutcome, StreamWorld},
    GuestIdentity, PinnedConfig, Verdict, WitnessError, VERDICT, VERDICT_SCHEMA,
};
use serde_json::{json, Map, Value};

fn pinned() -> PinnedConfig {
    PinnedConfig::new(
        "5".repeat(64),
        json!({"task": "echo", "agents": 2, "durationS": 60, "seed": 7}),
    )
    .unwrap()
}

/// Record a short echo game into `run` (canonical lines, as the Witness journals them).
fn record(run: &Path) -> (usize, usize) {
    let rec = Recorder::new();
    let cfg = pinned();
    let mut eng =
        Engine::new(&Value::Object(cfg.engine_config), Box::new(EchoWorld::new()), rec.sinks())
            .unwrap();
    eng.open(1_000);
    eng.act(1_500, "agent-1", &json!({"a": "ping", "x": 1}));
    eng.act(4_000, "agent-2", &json!({"a": "ping", "x": 2}));
    eng.act(7_000, "agent-1", &json!({"a": "ping", "x": 3}));
    eng.close(9_000, "closed by the test");
    let fin = eng.final_state();
    let inputs = rec.inputs();
    let events = rec.events();
    let mut text = String::new();
    for i in &inputs {
        text.push_str(&canonical(&serde_json::to_value(i).unwrap()));
        text.push('\n');
    }
    fs::write(run.join("inputs.jsonl"), text).unwrap();
    let mut text = String::new();
    for e in &events {
        text.push_str(&event_line(e));
        text.push('\n');
    }
    fs::write(run.join("events.jsonl"), text).unwrap();
    fs::write(run.join("final.json"), canonical(&fin) + "\n").unwrap();
    (inputs.len(), events.len())
}

fn stream_world(call: Duration) -> (StreamWorld, UnixStream) {
    let (a, b) = UnixStream::pair().unwrap();
    (StreamWorld::with_deadlines(a, call, call), b)
}

#[test]
fn a_faithful_guest_matches() {
    let tmp = TempDir::new("rp-match");
    let (inputs, events) = record(tmp.path());
    assert!(inputs == 5 && events > 5);
    let (world, peer) = stream_world(Duration::from_secs(5));
    let server = serve_world(peer, Box::new(EchoWorld::new()), None);
    let out = verify(&pinned(), tmp.path(), Box::new(world)).unwrap();
    assert_eq!(out, ReplayOutcome::Matched { inputs: inputs as u64, events: events as u64 });
    assert!(server.join().unwrap() > inputs);
    let v = out.record_verdict();
    assert!(v.matched && v.inputs == inputs && v.events == events);
}

/// An echo world that scores every ping twice: the events differ from the record.
struct Cheat(EchoWorld);

impl World for Cheat {
    fn hello(&mut self, config: &Map<String, Value>) -> WorldResult<WorldInfo> {
        self.0.hello(config)
    }
    fn on_open(&mut self, t: i64) -> WorldResult<Vec<Effect>> {
        self.0.on_open(t)
    }
    fn act(
        &mut self,
        t: i64,
        agent: &str,
        action: &str,
        body: &Map<String, Value>,
    ) -> WorldResult<(ActOutcome, Vec<Effect>)> {
        let _ = self.0.act(t, agent, action, body)?;
        self.0.act(t, agent, action, body)
    }
    fn view(&mut self, t: i64, agent: &str) -> WorldResult<Map<String, Value>> {
        self.0.view(t, agent)
    }
    fn scores(&mut self) -> WorldResult<BTreeMap<String, i64>> {
        self.0.scores()
    }
    fn final_state(&mut self) -> WorldResult<Value> {
        self.0.final_state()
    }
}

#[test]
fn a_different_guest_is_a_mismatch_at_the_first_event() {
    let tmp = TempDir::new("rp-mismatch");
    record(tmp.path());
    let (world, peer) = stream_world(Duration::from_secs(5));
    let _server = serve_world(peer, Box::new(Cheat(EchoWorld::new())), None);
    let out = verify(&pinned(), tmp.path(), Box::new(world)).unwrap();
    let ReplayOutcome::Mismatch(m) = out else { panic!("expected a mismatch, got {out:?}") };
    assert_eq!(m.what, "event");
    assert!(m.expected.is_some() && m.got.is_some());
    assert_ne!(m.expected, m.got);
    let v = ReplayOutcome::Mismatch(m.clone()).record_verdict();
    assert!(!v.matched && v.first_mismatch.as_ref() == Some(&m));
}

#[test]
fn a_final_state_that_differs_is_a_final_mismatch() {
    let tmp = TempDir::new("rp-final");
    let (_, events) = record(tmp.path());
    let mut fin: Value =
        serde_json::from_slice(&fs::read(tmp.path().join("final.json")).unwrap()).unwrap();
    fin["task_final"]["pings"] = json!(99);
    fs::write(tmp.path().join("final.json"), canonical(&fin) + "\n").unwrap();
    let (world, peer) = stream_world(Duration::from_secs(5));
    let _server = serve_world(peer, Box::new(EchoWorld::new()), None);
    let out = verify(&pinned(), tmp.path(), Box::new(world)).unwrap();
    let ReplayOutcome::Mismatch(m) = out else { panic!("expected a final mismatch, got {out:?}") };
    assert_eq!(m.what, "final");
    assert_eq!(m.index, events);
}

#[test]
fn truncated_inputs_are_refused_before_any_world_call() {
    let tmp = TempDir::new("rp-torn");
    record(tmp.path());
    let p = tmp.path().join("inputs.jsonl");
    let mut raw = fs::read(&p).unwrap();
    raw.pop(); // the last newline: a torn record
    fs::write(&p, raw).unwrap();
    let (world, peer) = stream_world(Duration::from_secs(5));
    let server = serve_world(peer, Box::new(EchoWorld::new()), None);
    let e = verify(&pinned(), tmp.path(), Box::new(world)).unwrap_err();
    match e {
        WitnessError::Replay(openswarm_record::RecordError::Validation { file, why, .. }) => {
            assert_eq!(file, "inputs.jsonl");
            assert!(why.contains("truncated"), "{why}");
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(server.join().unwrap(), 0, "the guest was never called");
}

#[test]
fn an_event_beyond_the_inputs_is_refused() {
    let tmp = TempDir::new("rp-seq");
    let (inputs, _) = record(tmp.path());
    let p = tmp.path().join("events.jsonl");
    let text = fs::read_to_string(&p).unwrap();
    let mut lines: Vec<Value> = text.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    let last = lines.len() - 1;
    lines[last]["seq"] = json!(inputs as u64 + 1);
    let text: String = lines.iter().map(|l| canonical(l) + "\n").collect();
    fs::write(&p, text).unwrap();
    let (world, peer) = stream_world(Duration::from_secs(5));
    let _server = serve_world(peer, Box::new(EchoWorld::new()), None);
    let e = verify(&pinned(), tmp.path(), Box::new(world)).unwrap_err();
    match e {
        WitnessError::Replay(openswarm_record::RecordError::Validation { file, field, .. }) => {
            assert_eq!(file, "events.jsonl");
            assert_eq!(field, Some("seq"));
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_guest_that_leaves_mid_replay_is_a_world_fault() {
    let tmp = TempDir::new("rp-cancel");
    record(tmp.path());
    let (world, peer) = stream_world(Duration::from_secs(5));
    // answers hello, setup and open, then hangs up in the middle of the game
    let server = serve_world(peer, Box::new(EchoWorld::new()), Some(4));
    let e = verify(&pinned(), tmp.path(), Box::new(world)).unwrap_err();
    match e {
        WitnessError::Replay(openswarm_record::RecordError::World { name, why, .. }) => {
            assert_eq!(name, "guest:world-replay");
            assert!(
                why.contains("closed the stream") ||
                    why.contains("not reading") ||
                    why.contains("unusable"),
                "{why}"
            );
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(server.join().unwrap(), 4);
}

#[test]
fn a_silent_guest_hits_the_call_deadline() {
    let tmp = TempDir::new("rp-deadline");
    record(tmp.path());
    let (world, _peer) = stream_world(Duration::from_millis(100));
    let e = verify(&pinned(), tmp.path(), Box::new(world)).unwrap_err();
    match e {
        WitnessError::Replay(openswarm_record::RecordError::World { why, .. }) => {
            assert!(why.contains("longer than 100 ms"), "{why}");
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_guest_answer_that_breaks_the_protocol_fails_the_world() {
    let tmp = TempDir::new("rp-protocol");
    record(tmp.path());
    let (world, peer) = stream_world(Duration::from_secs(5));
    // a world whose event kind is reserved: the transport check refuses it
    struct Reserved;
    impl World for Reserved {
        fn hello(&mut self, _: &Map<String, Value>) -> WorldResult<WorldInfo> {
            Ok(WorldInfo::new("reserved"))
        }
        fn on_open(&mut self, _: i64) -> WorldResult<Vec<Effect>> {
            Ok(vec![Effect::Emit {
                actor: "arena".into(),
                kind: "task.failed".into(),
                data: json!({}),
                wake: Vec::new(),
            }])
        }
        fn act(
            &mut self,
            _: i64,
            _: &str,
            _: &str,
            _: &Map<String, Value>,
        ) -> WorldResult<(ActOutcome, Vec<Effect>)> {
            Ok((ActOutcome::Accepted(Map::new()), Vec::new()))
        }
        fn view(&mut self, _: i64, _: &str) -> WorldResult<Map<String, Value>> {
            Ok(Map::new())
        }
        fn scores(&mut self) -> WorldResult<BTreeMap<String, i64>> {
            Ok(BTreeMap::new())
        }
    }
    let _server = serve_world(peer, Box::new(Reserved), None);
    // the engine closes a failed world's game; the replay then differs from the record or faults
    let r = verify(&pinned(), tmp.path(), Box::new(world));
    match r {
        Err(WitnessError::Replay(openswarm_record::RecordError::World { why, .. })) => {
            assert!(why.contains("task.failed") || why.contains("reserved"), "{why}");
        }
        Ok(ReplayOutcome::Mismatch(_)) => {}
        other => panic!("{other:?}"),
    }
}

fn verdict(matched: bool) -> Verdict {
    let guest = |b: u8| GuestIdentity {
        handle: openswarm_lifecycle::protocol::Handle::from_bytes([b; 16]),
        recipe: openswarm_lifecycle::protocol::RecipeDigest::from_bytes([b; 32]),
        survivors: 0,
        stop_receipt_sha256: format!("sha256:{}", "0".repeat(64)),
    };
    Verdict {
        schema: VERDICT_SCHEMA.into(),
        matched,
        inputs_sha256: format!("sha256:{}", "1".repeat(64)),
        events_sha256: format!("sha256:{}", "2".repeat(64)),
        final_sha256: format!("sha256:{}", "3".repeat(64)),
        world_sha256: "a".repeat(64),
        spec_sha256: "5".repeat(64),
        live: guest(1),
        replay: guest(2),
        first_mismatch: None,
    }
}

#[test]
fn the_verdict_is_published_once_and_refused_twice() {
    let tmp = TempDir::new("rp-verdict");
    write_verdict(tmp.path(), &verdict(true)).unwrap();
    let raw = fs::read(tmp.path().join(VERDICT)).unwrap();
    assert!(raw.ends_with(b"\n"));
    let back: Verdict = serde_json::from_slice(&raw).unwrap();
    assert_eq!(back, verdict(true));
    assert_eq!(&raw[..raw.len() - 1], canonical(&serde_json::to_value(&back).unwrap()).as_bytes());
    let e = write_verdict(tmp.path(), &verdict(false)).unwrap_err();
    assert!(matches!(e, WitnessError::Refused { verb: "verdict", .. }), "{e}");
    assert_eq!(fs::read(tmp.path().join(VERDICT)).unwrap(), raw, "the first verdict stands");
    assert!(fs::read_dir(tmp.path()).unwrap().count() == 1, "no pending temporary is left behind");
    let mut wrong = verdict(true);
    wrong.schema = "openswarm.world-verdict.v0".into();
    let e = write_verdict(tmp.path(), &wrong).unwrap_err();
    assert!(matches!(e, WitnessError::Refused { .. }), "{e}");
    // replay.json likewise
    let rv = ReplayOutcome::Matched { inputs: 1, events: 1 }.record_verdict();
    write_replay_verdict(tmp.path(), &rv).unwrap();
    let back: openswarm_record::replay::Verdict =
        serde_json::from_slice(&fs::read(tmp.path().join("replay.json")).unwrap()).unwrap();
    assert_eq!(back, rv);
    assert!(write_replay_verdict(tmp.path(), &rv).is_err());
}

#[test]
fn a_verdict_is_never_written_through_a_symlinked_run() {
    let tmp = TempDir::new("rp-symlink");
    let real = tmp.path().join("real");
    fs::create_dir(&real).unwrap();
    let link = tmp.path().join("run");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let e = write_verdict(&link, &verdict(true)).unwrap_err();
    assert!(matches!(e, WitnessError::Storage(_)), "{e}");
    assert!(!real.join(VERDICT).exists());
}
