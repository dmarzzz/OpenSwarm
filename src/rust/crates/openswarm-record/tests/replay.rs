//! M1 acceptance (`src/docs/RUST_MIGRATION.md`): every invalid recording is refused by name, before
//! anything the recording names could run; a valid one matches. The recordings are made here with
//! the native `echo` world.

use std::{
    os::unix::fs::FileTypeExt as _,
    path::{Path, PathBuf},
};

use openswarm_engine::{EchoWorld, Engine, Recorder, StateAnswer};
use openswarm_proto::state_digest;
use openswarm_record::{
    files, format,
    registry::{native_pin, CUSTOM_WORLDS},
    replay::{replay_run, verify, Verdict},
    world::{Hosts, WorldRecord},
    RecordError,
};
use serde_json::{json, Value};

fn nothing(_: &str) -> Option<PathBuf> {
    None
}

fn uv_only(n: &str) -> Option<PathBuf> {
    (n == "uv").then(|| PathBuf::from("/opt/uv"))
}

fn hosts() -> Hosts {
    Hosts { repo: None, carried: None, which: nothing }
}

fn dev_hosts() -> Hosts {
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").canonicalize().unwrap();
    Hosts { repo: Some(repo), carried: None, which: uv_only }
}

fn dir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("osr-replay-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    // reached through /var → /private/var on macOS, a symlink the publication walk refuses: the
    // real path
    d.canonicalize().unwrap()
}

fn config() -> Value {
    json!({"agents": ["agent-1", "agent-2"], "durationS": 10, "seed": 1, "recordFormat": format::declaration(),
           "clock": {"epochMs": 0}})
}

fn world_json(name: &str, target: &str, via: &str, argv: Vec<String>, sha: &str) -> WorldRecord {
    WorldRecord {
        name: name.into(),
        target: target.into(),
        via: via.into(),
        argv,
        source_sha256: sha.into(),
        source_files: 0,
    }
}

fn write(run: &Path, name: &str, bytes: impl AsRef<[u8]>) {
    std::fs::write(run.join(name), bytes).unwrap();
}

fn jsonl<T: serde::Serialize>(v: &[T]) -> Vec<u8> {
    let mut out = Vec::new();
    for x in v {
        out.extend(serde_json::to_vec(x).unwrap());
        out.push(b'\n');
    }
    out
}

/// A complete echo game: open, two pings (one under the edge's request id, one without, as a
/// record from before request ids has them), a refused action under a request id, a close by the
/// operator. The replay must apply each input as recorded, request id included (SPEC §3.2).
fn recording(tag: &str, world: &WorldRecord) -> PathBuf {
    let run = dir(tag);
    let rec = Recorder::new();
    let mut eng = Engine::new(&config(), Box::new(EchoWorld::new()), rec.sinks()).unwrap();
    eng.open(1000);
    eng.act_for(1002, "agent-1", &json!({"a": "ping", "x": 1}), Some("agent-1-9"));
    eng.act(1500, "agent-2", &json!({"a": "ping", "x": 2}));
    eng.act_for(1800, "agent-2", &json!({"a": "nope"}), Some("agent-2-3"));
    eng.close(5000, "all agents done");
    let fin = eng.final_state();
    write(&run, files::CONFIG, serde_json::to_vec(&config()).unwrap());
    write(&run, files::WORLD, serde_json::to_vec_pretty(world).unwrap());
    write(&run, files::INPUTS, jsonl(&rec.inputs()));
    write(&run, files::EVENTS, jsonl(&rec.events()));
    let mut f = serde_json::to_vec(&fin).unwrap();
    f.push(b'\n');
    write(&run, files::FINAL, f);
    run
}

fn echo_world() -> WorldRecord {
    world_json("native-echo", "echo", "native", vec![], &native_pin("native-echo"))
}

fn lines(run: &Path, name: &str) -> Vec<String> {
    std::fs::read_to_string(run.join(name)).unwrap().lines().map(str::to_string).collect()
}

fn put_lines(run: &Path, name: &str, l: &[String]) {
    let mut s = l.join("\n");
    s.push('\n');
    write(run, name, s);
}

fn refused(run: &Path) -> RecordError {
    let e = verify(run, &hosts()).expect_err("a refusal");
    assert!(!matches!(e, RecordError::Mismatch { .. }), "a refusal, not a mismatch: {e}");
    // the verdict says the same, with its kind; nothing is written into the refused record, the
    // evidence gets it
    let before =
        std::fs::symlink_metadata(run.join(files::REPLAY)).ok().map(|m| (m.file_type(), m.len()));
    let evidence = run.join("evidence");
    std::fs::create_dir_all(&evidence).unwrap();
    let v = replay_run(run, &hosts(), Some(&evidence)).unwrap();
    assert!(!v.matched);
    assert_eq!(v.error.as_deref(), Some(e.to_string().as_str()));
    assert_eq!(v.refused.as_deref(), Some(e.kind()));
    let after =
        std::fs::symlink_metadata(run.join(files::REPLAY)).ok().map(|m| (m.file_type(), m.len()));
    assert_eq!(before, after, "a refused record was written into");
    let on_disk: Verdict =
        serde_json::from_slice(&std::fs::read(evidence.join(files::REPLAY)).unwrap()).unwrap();
    assert_eq!(on_disk, v);
    std::fs::remove_dir_all(&evidence).unwrap();
    e
}

/// The regression of 2026-10-17 (OpenSwarm #8, the performance agent's retained failure
/// `performance-fixture-20261017t011118z`): a replay that applied acts without their recorded
/// request id failed `inputs.jsonl:2 (seq 2): does not match the input the engine applied`. The
/// recorded inputs carry `req` on an accepted and a refused act and none on a legacy one; the
/// replay matches, and a record with no request id anywhere still matches.
#[test]
fn a_recording_with_request_ids_replays_as_recorded() {
    let run = recording("req", &echo_world());
    let inputs = lines(&run, files::INPUTS);
    assert!(
        inputs[1].contains("\"req\":\"agent-1-9\"") && inputs[3].contains("\"req\":\"agent-2-3\"")
    );
    assert!(!inputs[2].contains("req"), "the legacy act carries none: {}", inputs[2]);
    let v = replay_run(&run, &hosts(), None).unwrap();
    assert!(v.matched, "{v:?}");
    assert_eq!(v.inputs, 5);
    // a record from before request ids: every act without one
    let legacy: Vec<String> = inputs
        .iter()
        .map(|l| {
            let mut v: serde_json::Value = serde_json::from_str(l).unwrap();
            v.as_object_mut().unwrap().remove("req");
            v.to_string()
        })
        .collect();
    put_lines(&run, files::INPUTS, &legacy);
    let v = replay_run(&run, &hosts(), None).unwrap();
    assert!(v.matched, "a legacy record without request ids replays: {v:?}");
    std::fs::remove_dir_all(&run).unwrap();
}

#[test]
fn a_complete_recording_matches_and_names_its_format() {
    let run = recording("ok", &echo_world());
    let v = replay_run(&run, &hosts(), None).unwrap();
    assert!(v.matched, "{v:?}");
    assert_eq!((v.inputs, v.events > 3), (5, true));
    assert_eq!(v.world, ["native:native-echo"]);
    assert_eq!(v.record_format.unwrap().id(), "openswarm-run/1");
    let on_disk: Value =
        serde_json::from_slice(&std::fs::read(run.join(files::REPLAY)).unwrap()).unwrap();
    assert_eq!(on_disk["match"], true);
    assert_eq!(on_disk["recordFormat"]["version"], 1);
    std::fs::remove_dir_all(&run).unwrap();
}

#[test]
fn the_lab_fixture_passes_strict_validation() {
    use openswarm_record::{
        replay::v1,
        safe::{Budget, MAX_EVIDENCE_BYTES},
    };
    let fx = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/lab-market-8");
    let mut b = Budget::new(MAX_EVIDENCE_BYTES);
    let inputs = v1::inputs(&fx, &mut b).unwrap();
    assert_eq!(inputs.len(), 125);
    let events = v1::events(&fx, inputs.len() as u64, &mut b).unwrap();
    assert_eq!(events.len(), 296);
    // closed on its time limit: no close input, and that is a terminal record
    let fin = v1::final_state(&fx, &inputs, &events, &mut b).unwrap();
    assert_eq!(fin["closeReason"], "time limit");
}

#[test]
fn sequence_time_kind_and_field_faults_are_refused() {
    let run = recording("inputs", &echo_world());
    let good = lines(&run, files::INPUTS);
    assert_eq!(good.len(), 5);

    // wrong sequence 999999
    let mut l = good.clone();
    l[1] = l[1].replace("\"seq\":2", "\"seq\":999999");
    put_lines(&run, files::INPUTS, &l);
    let e = refused(&run);
    assert!(
        matches!(
            &e,
            RecordError::Validation {
                file: "inputs.jsonl",
                line: Some(2),
                seq: Some(999_999),
                field: Some("seq"),
                ..
            }
        ),
        "{e}"
    );
    assert_eq!(
        e.to_string(),
        "inputs.jsonl:2 (seq 999999) field \"seq\": expected 2 (exact, contiguous from 1)"
    );

    // a gap
    let mut l = good.clone();
    l.remove(1);
    put_lines(&run, files::INPUTS, &l);
    let e = refused(&run);
    assert!(e.to_string().starts_with("inputs.jsonl:2 (seq 3) field \"seq\": expected 2"), "{e}");

    // a duplicate
    let mut l = good.clone();
    l.insert(2, l[1].clone());
    put_lines(&run, files::INPUTS, &l);
    let e = refused(&run);
    assert!(e.to_string().starts_with("inputs.jsonl:3 (seq 2) field \"seq\": expected 3"), "{e}");

    // an unknown operation
    let mut l = good.clone();
    l[1] = l[1].replace("\"k\":\"act\"", "\"k\":\"tick\"");
    put_lines(&run, files::INPUTS, &l);
    let e = refused(&run);
    assert!(e.to_string().contains("unknown kind \"tick\""), "{e}");

    // backward time
    let mut l = good.clone();
    l[2] = l[2].replace("\"t\":1500", "\"t\":999");
    put_lines(&run, files::INPUTS, &l);
    let e = refused(&run);
    assert!(e.to_string().contains("field \"t\": 999 is before the previous input's 1002"), "{e}");

    // an unknown field, a non-object body, a missing agent
    let mut l = good.clone();
    l[1] = l[1].replace("\"k\":\"act\"", "\"k\":\"act\",\"extra\":1");
    put_lines(&run, files::INPUTS, &l);
    assert!(refused(&run).to_string().contains("unknown field \"extra\""));
    let mut l = good.clone();
    l[1] = l[1].replace("\"body\":{\"a\":\"ping\",\"x\":1}", "\"body\":[1]");
    put_lines(&run, files::INPUTS, &l);
    assert!(refused(&run).to_string().contains("field \"body\": an act's body is an object"));
    let mut l = good.clone();
    l[1] = l[1].replace("\"agent\":\"agent-1\",", "");
    put_lines(&run, files::INPUTS, &l);
    assert!(refused(&run).to_string().contains("field \"agent\": missing"));

    // duplicate keys, a non-finite number, deep nesting
    let mut l = good.clone();
    l[1] = l[1].replace("\"x\":1}", "\"x\":1,\"x\":2}");
    put_lines(&run, files::INPUTS, &l);
    assert!(refused(&run).to_string().contains("duplicate key \"x\""));
    let mut l = good.clone();
    l[1] = l[1].replace("\"x\":1}", "\"x\":1e999}");
    put_lines(&run, files::INPUTS, &l);
    assert!(matches!(
        refused(&run),
        RecordError::Validation { file: "inputs.jsonl", line: Some(2), .. }
    ));
    let mut l = good;
    l[1] = l[1].replace("\"x\":1}", &format!("\"x\":{}1{}}}", "[".repeat(70), "]".repeat(70)));
    put_lines(&run, files::INPUTS, &l);
    assert!(refused(&run).to_string().contains("nesting over 64 levels"));
    std::fs::remove_dir_all(&run).unwrap();
}

#[test]
fn a_mutated_body_is_a_mismatch_not_a_match() {
    let run = recording("body", &echo_world());
    let mut l = lines(&run, files::INPUTS);
    l[1] = l[1].replace("\"x\":1", "\"x\":7");
    put_lines(&run, files::INPUTS, &l);
    let e = verify(&run, &hosts()).unwrap_err();
    assert!(matches!(e, RecordError::Mismatch { what: "event", .. }), "{e}");
    let v = replay_run(&run, &hosts(), None).unwrap();
    assert!(!v.matched && v.first_mismatch.is_some() && v.refused.is_none());
    // a mutation the engine normalises away is caught against the applied input
    let mut l = lines(&run, files::INPUTS);
    l[1] = l[1].replace("\"x\":7", "\"x\":1");
    let keys: String = (0..40).map(|i| format!(",\"k{i}\":{i}")).collect();
    l[1] = l[1].replace("\"x\":1}", &format!("\"x\":1{keys}}}"));
    put_lines(&run, files::INPUTS, &l);
    let e = refused(&run);
    assert!(e.to_string().contains("does not match the input the engine applied"), "{e}");
    std::fs::remove_dir_all(&run).unwrap();
}

#[test]
fn missing_truncated_oversize_and_incomplete_records_are_refused() {
    let run = recording("files", &echo_world());
    let events = std::fs::read(run.join(files::EVENTS)).unwrap();
    let fin = std::fs::read(run.join(files::FINAL)).unwrap();

    std::fs::remove_file(run.join(files::FINAL)).unwrap();
    let e = refused(&run);
    assert!(e.to_string().starts_with("final.json: missing: the game never closed"), "{e}");
    write(&run, files::FINAL, &fin);

    std::fs::remove_file(run.join(files::EVENTS)).unwrap();
    let e = refused(&run);
    assert!(e.to_string().starts_with("events.jsonl: missing"), "{e}");

    // a torn last line
    write(&run, files::EVENTS, &events[..events.len() - 1]);
    let e = refused(&run);
    assert!(e.to_string().contains("truncated: the last line has no newline"), "{e}");
    // a torn line in the middle (a missing newline joins two records: not an object)
    let mut torn = events.clone();
    let cut = torn.iter().position(|b| *b == b'\n').unwrap();
    torn.remove(cut);
    write(&run, files::EVENTS, &torn);
    assert!(matches!(
        refused(&run),
        RecordError::Validation { file: "events.jsonl", line: Some(1), .. }
    ));
    write(&run, files::EVENTS, &events);

    // an oversize line
    let mut big = std::fs::read(run.join(files::INPUTS)).unwrap();
    big.extend(
        format!(
            "{{\"seq\":6,\"t\":6000,\"k\":\"close\",\"why\":\"{}\"}}\n",
            "x".repeat(openswarm_record::MAX_LINE)
        )
        .as_bytes(),
    );
    let inputs = std::fs::read(run.join(files::INPUTS)).unwrap();
    write(&run, files::INPUTS, &big);
    let e = refused(&run);
    assert!(e.to_string().contains("over the 1048576 byte line bound"), "{e}");
    write(&run, files::INPUTS, &inputs);

    // events that do not end at the final cursor; a final state that is not closed; a log without
    // its close
    let mut l = lines(&run, files::EVENTS);
    l.pop();
    put_lines(&run, files::EVENTS, &l);
    let e = refused(&run);
    assert!(
        e.to_string().contains("field \"events\"") && e.to_string().contains("final cursor"),
        "{e}"
    );
    write(&run, files::EVENTS, &events);
    let open_final = String::from_utf8(fin.clone())
        .unwrap()
        .replace("\"state\":\"closed\"", "\"state\":\"open\"");
    write(&run, files::FINAL, open_final);
    assert!(refused(&run).to_string().contains("field \"state\": not \"closed\""));
    write(&run, files::FINAL, &fin);
    let mut l = lines(&run, files::INPUTS);
    l.pop();
    put_lines(&run, files::INPUTS, &l);
    let e = refused(&run);
    assert!(matches!(e, RecordError::Validation { file: "events.jsonl", .. }), "{e}");
    assert!(e.to_string().contains("not within the 4 inputs"), "{e}");
    std::fs::remove_dir_all(&run).unwrap();
}

#[test]
fn substituted_files_are_refused() {
    let run = recording("subst", &echo_world());
    let inputs = run.join(files::INPUTS);
    let aside = run.join("aside.jsonl");
    std::fs::rename(&inputs, &aside).unwrap();
    std::os::unix::fs::symlink(&aside, &inputs).unwrap();
    let e = refused(&run);
    assert!(
        matches!(&e, RecordError::UnsafeFile { op: "open", .. }) &&
            e.to_string().contains("symlink"),
        "{e}"
    );
    std::fs::remove_file(&inputs).unwrap();

    assert!(std::process::Command::new("mkfifo").arg(&inputs).status().unwrap().success());
    let e = refused(&run);
    assert!(
        matches!(&e, RecordError::UnsafeFile { op: "fstat", .. }) && e.to_string().contains("FIFO"),
        "{e}"
    );
    std::fs::remove_file(&inputs).unwrap();

    std::fs::rename(&aside, &inputs).unwrap();
    match std::fs::hard_link(&inputs, &aside) {
        Ok(()) => {
            let e = refused(&run);
            assert!(e.to_string().contains("hard links"), "{e}");
            std::fs::remove_file(&aside).unwrap();
            assert!(verify(&run, &hosts()).is_ok());
        }
        Err(e) => eprintln!("hard links not supported here ({e}): that case is skipped"),
    }
    std::fs::remove_dir_all(&run).unwrap();
}

#[test]
fn recorded_argv_never_runs_and_worlds_outside_the_registry_are_refused() {
    let run = dir("marker");
    let marker = run.join("marker");
    let cmd = vec!["sh".to_string(), "-c".into(), format!("echo x > {}", marker.display())];

    // a registry world with a marker-writing argv and a bogus pin: refused by the registry, nothing
    // ran
    let run =
        recording("marker", &world_json("market", "market", "dev", cmd.clone(), "sha256:bogus"));
    let e = verify(&run, &dev_hosts()).unwrap_err();
    assert!(matches!(&e, RecordError::WorldRegistry { name, .. } if name == "market"), "{e}");
    assert!(e.to_string().contains("source digest mismatch"), "{e}");
    assert!(!marker.exists(), "the recorded command ran");

    // the registry's own pin for market: the registry's program is started, never the recording's
    // (here the registry resolves to /opt/uv, which does not exist, so the world fails to
    // start; the marker is still absent)
    let pinned = openswarm_record::world::resolve("market", Path::new("/"), &dev_hosts()).unwrap();
    write(
        &run,
        files::WORLD,
        serde_json::to_vec(&world_json(
            "market",
            "market",
            "dev",
            cmd.clone(),
            &pinned.source_sha256,
        ))
        .unwrap(),
    );
    let e = verify(&run, &dev_hosts()).unwrap_err();
    assert!(matches!(&e, RecordError::World { .. }), "{e}");
    assert!(e.to_string().contains("/opt/uv"), "{e}");
    assert!(std::error::Error::source(&e).is_some());
    assert!(!marker.exists(), "the recorded command ran");

    // a native world whose world.json carries the same argv: the argv is ignored, the replay
    // matches
    write(
        &run,
        files::WORLD,
        serde_json::to_vec(&world_json(
            "native-echo",
            "echo",
            "native",
            cmd.clone(),
            &native_pin("native-echo"),
        ))
        .unwrap(),
    );
    let v = replay_run(&run, &hosts(), None).unwrap();
    assert!(v.matched, "{v:?}");
    assert!(!marker.exists(), "the recorded command ran");

    // custom worlds: M4
    for (name, target, via) in [
        ("worlds/mine.py:Mine", "/x/worlds/mine.py:Mine", "dev"),
        ("bundle.tar", "bundle.tar", "installed"),
    ] {
        write(
            &run,
            files::WORLD,
            serde_json::to_vec(&world_json(name, target, via, cmd.clone(), "sha256:0")).unwrap(),
        );
        let e = refused(&run);
        assert!(e.to_string().contains(CUSTOM_WORLDS), "{e}");
        assert_eq!(e.kind(), "worldRegistry");
    }
    assert!(!marker.exists());
    std::fs::remove_dir_all(&run).unwrap();
}

#[test]
fn undeclared_unknown_and_legacy_formats_are_refused_before_anything_is_read() {
    let run = recording("format", &echo_world());
    let mut c = config();
    c["recordFormat"]["version"] = json!(2);
    write(&run, files::CONFIG, serde_json::to_vec(&c).unwrap());
    let e = refused(&run);
    assert_eq!(
        e.to_string(),
        "recording format openswarm-run/2: no reader in this binary (readers: openswarm-run/1)"
    );
    c.as_object_mut().unwrap().remove("recordFormat");
    write(&run, files::CONFIG, serde_json::to_vec(&c).unwrap());
    let e = refused(&run);
    assert_eq!(e.to_string(), "recording format undeclared: config.json declares no recordFormat");
    write(&run, "arena-config.json", "{}");
    let e = refused(&run);
    assert!(
        matches!(e, RecordError::Legacy { .. }) &&
            e.to_string().contains("python -m openswarm.replay"),
        "{e}"
    );
    std::fs::remove_dir_all(&run).unwrap();
}

/// Serde would take a positional array for a derived struct, an extra field on a unit variant, a
/// repeated field or trailing text; every record decoder goes through the strict reader first, so
/// none of those get through.
#[test]
fn decoders_refuse_arrays_extra_fields_duplicates_and_trailing_data() {
    use openswarm_record::strict;
    let run = recording("decoders", &echo_world());
    let good = lines(&run, files::INPUTS);

    // config.json, world.json, final.json, manifest.json: an array where an object is expected,
    // trailing data
    for (name, bytes) in [
        (files::CONFIG, b"[\"agents\", 2]\n".to_vec()),
        (files::WORLD, b"[\"native-echo\",\"echo\",\"native\",[],\"x\",0]\n".to_vec()),
        (files::FINAL, b"[]\n".to_vec()),
        (files::MANIFEST, b"[]\n".to_vec()),
        (
            files::CONFIG,
            format!("{} trailing", serde_json::to_string(&config()).unwrap()).into_bytes(),
        ),
        (
            files::WORLD,
            format!("{}{{}}", serde_json::to_string(&echo_world()).unwrap()).into_bytes(),
        ),
    ] {
        let keep = std::fs::read(run.join(name)).ok();
        write(&run, name, &bytes);
        let e = refused(&run);
        assert!(
            matches!(&e, RecordError::Validation { .. } | RecordError::Format { .. }),
            "{name}: {e}"
        );
        assert!(e.to_string().contains(name), "{name}: {e}");
        match keep {
            Some(k) => write(&run, name, k),
            None => std::fs::remove_file(run.join(name)).unwrap(),
        }
    }
    assert!(verify(&run, &hosts()).is_ok());

    // a repeated known field in world.json and final.json (serde would keep the last)
    let w = serde_json::to_string(&echo_world())
        .unwrap()
        .replace("\"via\":\"native\"", "\"via\":\"dev\",\"via\":\"native\"");
    write(&run, files::WORLD, w);
    assert!(refused(&run).to_string().contains("duplicate key \"via\""));
    write(&run, files::WORLD, serde_json::to_vec(&echo_world()).unwrap());
    let f = std::fs::read_to_string(run.join(files::FINAL))
        .unwrap()
        .replace("\"state\":\"closed\"", "\"state\":\"open\",\"state\":\"closed\"");
    write(&run, files::FINAL, f);
    assert!(refused(&run).to_string().contains("duplicate key \"state\""));
    let mut eng =
        Engine::new(&config(), Box::new(EchoWorld::new()), Recorder::new().sinks()).unwrap();
    eng.open(1000);
    eng.act(1002, "agent-1", &json!({"a": "ping", "x": 1}));
    eng.act(1500, "agent-2", &json!({"a": "ping", "x": 2}));
    eng.act(1800, "agent-2", &json!({"a": "nope"}));
    eng.close(5000, "all agents done");
    let mut fin = serde_json::to_vec(&eng.final_state()).unwrap();
    fin.push(b'\n');
    write(&run, files::FINAL, fin);
    assert!(verify(&run, &hosts()).is_ok());

    // inputs: an array line, an extra field on the unit-like open, a repeated known field, trailing
    // text
    for (bad, why) in [
        ("[1,1000,\"open\"]".to_string(), "not a JSON object"),
        (
            "{\"k\":\"open\",\"seq\":1,\"t\":1000,\"extra\":1}".to_string(),
            "unknown field \"extra\"",
        ),
        ("{\"k\":\"open\",\"seq\":1,\"seq\":1,\"t\":1000}".to_string(), "duplicate key \"seq\""),
        (format!("{} x", good[0]), "trailing"),
    ] {
        let mut l = good.clone();
        l[0] = bad;
        put_lines(&run, files::INPUTS, &l);
        let e = refused(&run);
        assert!(
            matches!(&e, RecordError::Validation { file: "inputs.jsonl", line: Some(1), .. }),
            "{e}"
        );
        assert!(e.to_string().contains(why), "{why}: {e}");
    }
    put_lines(&run, files::INPUTS, &good);
    // events: the same shapes
    let ev = lines(&run, files::EVENTS);
    for (bad, why) in [
        ("[1,1,0,\"arena\",\"task.post\",{}]".to_string(), "not a JSON object"),
        (ev[0].replace("\"n\":1", "\"n\":1,\"n\":1"), "duplicate key \"n\""),
        (ev[0].replace("\"n\":1", "\"n\":1,\"planted\":true"), "unknown field \"planted\""),
    ] {
        let mut l = ev.clone();
        l[0] = bad;
        put_lines(&run, files::EVENTS, &l);
        let e = refused(&run);
        assert!(
            matches!(&e, RecordError::Validation { file: "events.jsonl", line: Some(1), .. }),
            "{e}"
        );
        assert!(e.to_string().contains(why), "{why}: {e}");
    }
    put_lines(&run, files::EVENTS, &ev);
    assert!(verify(&run, &hosts()).is_ok());
    // the strict reader itself, on the raw text: duplicates are seen before any Value exists
    assert!(strict::object(b"{\"a\":1,\"a\":1}")
        .unwrap_err()
        .to_string()
        .contains("duplicate key"));
    assert!(strict::object(b"[]").is_err());
    assert!(strict::object(b"{} {}").is_err());
    std::fs::remove_dir_all(&run).unwrap();
}

/// A pre-planted `replay.json` (a symlink to a victim, a FIFO) is never followed or opened: a
/// refused record is not written into, a verified one gets its verdict through the publication
/// helper (the entry is replaced, the victim untouched); a pre-planted world program log in the
/// evidence directory refuses before any world starts.
#[test]
fn planted_verdict_and_log_destinations_are_never_followed() {
    let run = recording("planted", &echo_world());
    let victim = run.join("victim.txt");
    write(&run, "victim.txt", "untouched");
    let verdict = run.join(files::REPLAY);
    // refused record, symlink planted: untouched, still a symlink
    std::os::unix::fs::symlink(&victim, &verdict).unwrap();
    let good = lines(&run, files::INPUTS);
    let mut l = good.clone();
    l[1] = l[1].replace("\"seq\":2", "\"seq\":999999");
    put_lines(&run, files::INPUTS, &l);
    let e = refused(&run);
    assert_eq!(e.kind(), "validation");
    assert!(std::fs::symlink_metadata(&verdict).unwrap().file_type().is_symlink());
    assert_eq!(std::fs::read_to_string(&victim).unwrap(), "untouched");
    // verified record, symlink planted: replaced by a regular file through the helper; the victim
    // untouched
    put_lines(&run, files::INPUTS, &good);
    let v = replay_run(&run, &hosts(), None).unwrap();
    assert!(v.matched, "{v:?}");
    assert!(std::fs::symlink_metadata(&verdict).unwrap().file_type().is_file());
    assert_eq!(std::fs::read_to_string(&victim).unwrap(), "untouched");
    // a FIFO planted: never opened (no hang); refused record leaves it, verified record replaces it
    std::fs::remove_file(&verdict).unwrap();
    assert!(std::process::Command::new("mkfifo").arg(&verdict).status().unwrap().success());
    put_lines(&run, files::INPUTS, &l);
    let e = refused(&run);
    assert_eq!(e.kind(), "validation");
    assert!(std::fs::symlink_metadata(&verdict).unwrap().file_type().is_fifo());
    put_lines(&run, files::INPUTS, &good);
    let v = replay_run(&run, &hosts(), None).unwrap();
    assert!(v.matched, "{v:?}");
    assert!(std::fs::symlink_metadata(&verdict).unwrap().file_type().is_file());
    // a FIFO planted as the evidence verdict: the helper writes a temporary and renames over it
    let evidence = run.join("evidence");
    std::fs::create_dir_all(&evidence).unwrap();
    assert!(std::process::Command::new("mkfifo")
        .arg(evidence.join(files::REPLAY))
        .status()
        .unwrap()
        .success());
    let v = replay_run(&run, &hosts(), Some(&evidence)).unwrap();
    assert!(v.matched);
    assert!(std::fs::symlink_metadata(evidence.join(files::REPLAY)).unwrap().file_type().is_file());
    // the world program's log: never under the record (a planted logs symlink there is not
    // touched), and in the evidence directory it must be a new file (a planted symlink or FIFO
    // refuses before the world starts)
    let pinned = openswarm_record::world::resolve("market", Path::new("/"), &dev_hosts()).unwrap();
    write(
        &run,
        files::WORLD,
        serde_json::to_vec(&world_json("market", "market", "dev", vec![], &pinned.source_sha256))
            .unwrap(),
    );
    std::os::unix::fs::symlink(&victim, run.join("logs")).unwrap();
    let e = verify(&run, &dev_hosts()).unwrap_err();
    assert!(matches!(&e, RecordError::World { .. }), "{e}");
    assert_eq!(std::fs::read_to_string(&victim).unwrap(), "untouched");
    assert!(std::fs::symlink_metadata(run.join("logs")).unwrap().file_type().is_symlink());
    let log = evidence.join(openswarm_record::replay::REPLAY_LOG);
    std::os::unix::fs::symlink(&victim, &log).unwrap();
    let v = replay_run(&run, &dev_hosts(), Some(&evidence)).unwrap();
    assert_eq!(v.refused.as_deref(), Some("unsafeFile"), "{v:?}");
    assert!(v.error.as_deref().unwrap().contains("replay log must be a new file"), "{v:?}");
    assert_eq!(std::fs::read_to_string(&victim).unwrap(), "untouched");
    std::fs::remove_file(&log).unwrap();
    assert!(std::process::Command::new("mkfifo").arg(&log).status().unwrap().success());
    let v = replay_run(&run, &dev_hosts(), Some(&evidence)).unwrap();
    assert_eq!(v.refused.as_deref(), Some("unsafeFile"), "{v:?}");
    std::fs::remove_dir_all(&run).unwrap();
}

/// Root's reproduction (`.runs/rust-migration/m1-audit/replay-output-repro.json`): a directory that
/// is not a recording at all (no `config.json`) with `replay.json` planted as a symlink to an
/// external sentinel, then as a FIFO. The format refusal must neither follow the link nor open the
/// FIFO (no hang), with or without an evidence directory.
#[test]
fn an_undeclared_record_with_a_planted_verdict_touches_nothing_and_does_not_hang() {
    let run = dir("undeclared");
    let outside = dir("undeclared-sentinel");
    let sentinel = outside.join("sentinel.txt");
    std::fs::write(&sentinel, "sentinel").unwrap();
    std::os::unix::fs::symlink(&sentinel, run.join(files::REPLAY)).unwrap();
    for evidence in [None, Some(outside.join("evidence"))] {
        if let Some(e) = &evidence {
            std::fs::create_dir_all(e).unwrap();
        }
        let v = replay_run(&run, &hosts(), evidence.as_deref()).unwrap();
        assert_eq!(v.refused.as_deref(), Some("format"), "{v:?}");
        assert_eq!(
            std::fs::read_to_string(&sentinel).unwrap(),
            "sentinel",
            "the sentinel was written through"
        );
        assert!(std::fs::symlink_metadata(run.join(files::REPLAY))
            .unwrap()
            .file_type()
            .is_symlink());
        if let Some(e) = &evidence {
            let on_disk: Verdict =
                serde_json::from_slice(&std::fs::read(e.join(files::REPLAY)).unwrap()).unwrap();
            assert_eq!(on_disk, v);
        }
    }
    std::fs::remove_file(run.join(files::REPLAY)).unwrap();
    assert!(std::process::Command::new("mkfifo")
        .arg(run.join(files::REPLAY))
        .status()
        .unwrap()
        .success());
    let t0 = std::time::Instant::now();
    let v = replay_run(&run, &hosts(), None).unwrap();
    assert_eq!(v.refused.as_deref(), Some("format"));
    assert!(t0.elapsed() < std::time::Duration::from_secs(2), "the FIFO was opened");
    assert!(std::fs::symlink_metadata(run.join(files::REPLAY)).unwrap().file_type().is_fifo());
    std::fs::remove_dir_all(&run).unwrap();
    std::fs::remove_dir_all(&outside).unwrap();
}

fn d(c: char) -> String {
    format!("sha256:{}", c.to_string().repeat(64))
}

fn guest_world() -> Value {
    json!({
        "name": "echo",
        "via": "guest",
        "kind": "builtin",
        "image_digest": d('1'),
        "python": d('2'),
        "sdk_sha256": d('3'),
        "recipe": {"live": d('4'), "replay": d('5')},
        "source_sha256": d('6'),
        "spec_sha256": d('7'),
    })
}

fn guest_recording(tag: &str, world: &Value) -> PathBuf {
    let run = recording(tag, &echo_world());
    write(&run, files::WORLD, serde_json::to_vec(world).unwrap());
    run
}

#[test]
fn a_guest_record_replays_only_inside_its_deployment() {
    let run = guest_recording("guest-outside", &guest_world());
    match refused(&run) {
        RecordError::WorldRegistry { name, why } => {
            assert_eq!(name, "echo");
            assert_eq!(why, openswarm_record::registry::GUEST_OUTSIDE_DEPLOYMENT);
            assert_eq!(why, "guest worlds replay only inside their registered deployment");
        }
        e => panic!("not a worldRegistry refusal: {e}"),
    }
    // inside the deployment the caller supplies the world (here: the same echo, in process)
    let ok = openswarm_record::replay::verify_with(&run, Box::new(EchoWorld::new())).unwrap();
    assert_eq!(ok.world, ["guest:echo"]);
    assert!(ok.events > 0 && ok.inputs > 0);
    let _ = std::fs::remove_dir_all(&run);
}

#[test]
fn guest_world_records_are_validated_by_profile() {
    let field = |e: RecordError| match e {
        RecordError::Validation { file, field, .. } => (file, field),
        e => panic!("not a validation refusal: {e}"),
    };
    let mut cases: Vec<(Value, Option<&str>)> = Vec::new();
    let mut argv = guest_world();
    argv["argv"] = json!(["/bin/sh"]);
    cases.push((argv, Some("argv")));
    let mut empty_argv = guest_world();
    empty_argv["argv"] = json!([]);
    cases.push((empty_argv, Some("argv")));
    let mut builtin_bundle = guest_world();
    builtin_bundle["bundle_sha256"] = json!("a".repeat(64));
    cases.push((builtin_bundle, Some("bundle_sha256")));
    let mut bundle_without = guest_world();
    bundle_without["kind"] = json!("bundle");
    cases.push((bundle_without, Some("bundle_sha256")));
    let mut bundle_bad = guest_world();
    bundle_bad["kind"] = json!("bundle");
    bundle_bad["bundle_sha256"] = json!("A".repeat(64));
    cases.push((bundle_bad, Some("bundle_sha256")));
    let mut kind = guest_world();
    kind["kind"] = json!("other");
    cases.push((kind, Some("kind")));
    let mut missing = guest_world();
    missing.as_object_mut().unwrap().remove("spec_sha256");
    cases.push((missing, None));
    let mut extra = guest_world();
    extra["target"] = json!("echo");
    cases.push((extra, None));
    let mut empty = guest_world();
    empty["image_digest"] = json!("");
    cases.push((empty, Some("image_digest")));
    let mut not_digest = guest_world();
    not_digest["recipe"]["replay"] = json!("sha256:replay");
    cases.push((not_digest, Some("recipe.replay")));
    for (i, (w, want)) in cases.into_iter().enumerate() {
        let run = guest_recording(&format!("guest-bad-{i}"), &w);
        let (file, got) = field(refused(&run));
        assert_eq!(file, files::WORLD, "case {i}");
        assert_eq!(got, want, "case {i}");
        // the supplied-world path validates the same way, before any world runs
        let e = openswarm_record::replay::verify_with(&run, Box::new(EchoWorld::new()))
            .expect_err("refused");
        assert!(matches!(e, RecordError::Validation { .. }), "case {i}: {e}");
        let _ = std::fs::remove_dir_all(&run);
    }
    // a bundle world with its digest is accepted (and still refused outside its deployment)
    let mut bundle = guest_world();
    bundle["kind"] = json!("bundle");
    bundle["bundle_sha256"] = json!("a".repeat(64));
    let run = guest_recording("guest-bundle", &bundle);
    assert!(matches!(refused(&run), RecordError::WorldRegistry { .. }));
    let _ = std::fs::remove_dir_all(&run);
    // a host-program record refuses the guest fields
    let mut dev = serde_json::to_value(echo_world()).unwrap();
    dev["image_digest"] = json!("sha256:image");
    let run = guest_recording("guest-on-native", &dev);
    let (file, _) = field(refused(&run));
    assert_eq!(file, files::WORLD);
    let _ = std::fs::remove_dir_all(&run);
}

#[test]
fn world_json_and_the_manifest_copy_must_agree_for_both_profiles() {
    let registry = |e: RecordError| match e {
        RecordError::WorldRegistry { why, .. } => why,
        e => panic!("not a worldRegistry refusal: {e}"),
    };
    let program = serde_json::to_value(echo_world()).unwrap();
    let mut bundle = guest_world();
    bundle["kind"] = json!("bundle");
    bundle["bundle_sha256"] = json!("a".repeat(64));
    let with = |w: &Value, k: &str, v: Value| {
        let mut w = w.clone();
        if let Some((outer, inner)) = k.split_once('.') {
            w[outer][inner] = v;
        } else {
            w[k] = v;
        }
        w
    };
    let mut program_source = program.clone();
    program_source["source_sha256"] = json!("native:other");
    let cases: Vec<(&str, Value, Value)> = vec![
        ("recipe.replay", guest_world(), with(&guest_world(), "recipe.replay", json!(d('9')))),
        ("image_digest", guest_world(), with(&guest_world(), "image_digest", json!(d('9')))),
        ("bundle_sha256", bundle.clone(), with(&bundle, "bundle_sha256", json!("b".repeat(64)))),
        ("guest world, program manifest", guest_world(), program.clone()),
        ("program world, guest manifest", program.clone(), guest_world()),
        ("program source_sha256", program, program_source),
    ];
    for (i, (what, world, manifest)) in cases.into_iter().enumerate() {
        let run = guest_recording(&format!("agree-{i}"), &world);
        write(
            &run,
            files::MANIFEST,
            serde_json::to_vec(&json!({"world": manifest, "recordFormat": format::declaration()}))
                .unwrap(),
        );
        let is_guest = world["via"] == "guest";
        let why = registry(refused(&run));
        if is_guest {
            // `openswarm replay` says the deployment refusal for any guest record, first
            assert_eq!(why, openswarm_record::registry::GUEST_OUTSIDE_DEPLOYMENT, "{what}");
        } else {
            assert_eq!(why, "manifest.json and world.json disagree about the world", "{what}");
        }
        let e = openswarm_record::replay::verify_with(&run, Box::new(EchoWorld::new()))
            .expect_err(what);
        assert_eq!(registry(e), "manifest.json and world.json disagree about the world", "{what}");
        let _ = std::fs::remove_dir_all(&run);
    }
    // a matching guest manifest is accepted by verify_with; a host program record never is
    let run = guest_recording("agree-ok", &guest_world());
    write(
        &run,
        files::MANIFEST,
        serde_json::to_vec(&json!({"world": guest_world(), "recordFormat": format::declaration()}))
            .unwrap(),
    );
    assert!(openswarm_record::replay::verify_with(&run, Box::new(EchoWorld::new())).is_ok());
    let _ = std::fs::remove_dir_all(&run);
    let run = recording("supplied-program", &echo_world());
    let e = openswarm_record::replay::verify_with(&run, Box::new(EchoWorld::new()))
        .expect_err("program");
    assert_eq!(registry(e), openswarm_record::registry::SUPPLIED_GUEST_ONLY);
    let _ = std::fs::remove_dir_all(&run);
}

/// A snapshot line of the world state record, as the world server writes it.
fn snapshot(eng: &mut Engine, point: &str) -> Value {
    let StateAnswer::Value(s) = eng.world_state(256 << 10) else { panic!("echo keeps state") };
    json!({"n": eng.moves(), "kind": "snapshot", "t": 0, "g": eng.now(), "state": s,
           "digest": state_digest(&s), "point": point})
}

/// The world state record (OpenSwarm #8 A12): a recording with `world/state.jsonl` matches when
/// every snapshot's digest is its own state's and the replayed world's at the same move, and is a
/// `state` mismatch when either differs; a record line out of shape is refused.
#[test]
fn state_snapshots_are_compared_at_the_same_move() {
    let run = dir("state");
    let mut cfg = config();
    cfg["state"] = json!({"every": 2, "maxBytes": 262_144});
    let rec = Recorder::new();
    let mut eng = Engine::new(&cfg, Box::new(EchoWorld::new()), rec.sinks()).unwrap();
    let mut state = Vec::new();
    eng.open(1000);
    state.push(snapshot(&mut eng, "open"));
    eng.act(1002, "agent-1", &json!({"a": "ping", "x": 1}));
    let StateAnswer::Value(d) = eng.take_diff() else { panic!("a ping has a diff") };
    state.push(json!({"n": 1, "kind": "diff", "t": 0, "g": eng.now(), "state": d,
                      "digest": state_digest(&d)}));
    eng.act(1500, "agent-2", &json!({"a": "ping", "x": 2}));
    eng.take_diff();
    state.push(snapshot(&mut eng, "move"));
    eng.act(1800, "agent-2", &json!({"a": "nope"}));
    eng.close(5000, "all agents done");
    state.push(snapshot(&mut eng, "close"));
    let fin = eng.final_state();
    write(&run, files::CONFIG, serde_json::to_vec(&cfg).unwrap());
    write(&run, files::WORLD, serde_json::to_vec_pretty(&echo_world()).unwrap());
    write(&run, files::INPUTS, jsonl(&rec.inputs()));
    write(&run, files::EVENTS, jsonl(&rec.events()));
    write(
        &run,
        files::FINAL,
        serde_json::to_vec(&fin).unwrap().into_iter().chain([b'\n']).collect::<Vec<u8>>(),
    );
    std::fs::create_dir_all(run.join("world")).unwrap();
    write(&run, files::STATE, jsonl(&state));
    let v = verify(&run, &hosts()).unwrap();
    assert_eq!(v.inputs, 5, "{v:?}");

    // a state that differs, with its digest made to match it: the replayed world disagrees
    let mut changed = state.clone();
    changed[2]["state"]["counts"]["agent-2"] = json!(7);
    changed[2]["digest"] = state_digest(&changed[2]["state"]).into();
    write(&run, files::STATE, jsonl(&changed));
    match verify(&run, &hosts()) {
        Err(RecordError::Mismatch { index: 2, what: "state", expected, got }) => {
            assert!(expected.unwrap().starts_with("n=2 move: sha256:"));
            assert_eq!(got, Some(format!("n=2 move: {}", state[2]["digest"].as_str().unwrap())));
        }
        other => panic!("a state mismatch, not {other:?}"),
    }
    let v = replay_run(&run, &hosts(), None).unwrap();
    assert!(!v.matched);
    assert_eq!(v.first_mismatch.unwrap().what, "state");

    // the digest alone changed: the line does not match its own state
    let mut forged = state.clone();
    forged[3]["digest"] = json!(format!("sha256:{}", "1".repeat(64)));
    write(&run, files::STATE, jsonl(&forged));
    match verify(&run, &hosts()) {
        Err(RecordError::Mismatch { index: 3, what: "state", got, .. }) => {
            assert!(got.unwrap().ends_with("(the recorded state's own digest)"));
        }
        other => panic!("a state mismatch, not {other:?}"),
    }

    // a snapshot at a move the replay never reaches: a mismatch naming it, never unchecked
    let mut extra = state.clone();
    let mut beyond = state[2].clone();
    beyond["n"] = json!(9);
    extra.push(beyond);
    write(&run, files::STATE, jsonl(&extra));
    match verify(&run, &hosts()) {
        Err(RecordError::Mismatch { index: 4, what: "state", expected, got }) => {
            assert_eq!(
                expected,
                Some(format!("n=9 move: {}", state[2]["digest"].as_str().unwrap()))
            );
            assert_eq!(got.as_deref(), Some("the replay took 3 of 4 recorded snapshots"));
        }
        other => panic!("a state mismatch, not {other:?}"),
    }

    // out of shape: refused, not compared
    let mut bad = state.clone();
    bad[1]["kind"] = json!("nonsense");
    write(&run, files::STATE, jsonl(&bad));
    let e = refused(&run);
    assert!(e.to_string().contains("world/state.jsonl"), "{e}");
    std::fs::remove_dir_all(&run).unwrap();
}
