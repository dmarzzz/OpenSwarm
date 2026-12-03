//! M1 durability acceptance (`src/docs/RUST_MIGRATION.md`): an input whose write or fsync fails is
//! never acknowledged, and the world server ends with a named failure rather than a success; a
//! final state that cannot be published ends the server the same way.

use std::{
    collections::BTreeSet,
    io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Instant,
};

use openswarm_engine::{EchoWorld, Engine, Sinks};
use openswarm_world::{
    core::{Core, CoreParts, Shared},
    log::{create_log, Backing, EventLog, Fatal, FileInputLog, InputLog},
    Clock, DURABILITY,
};
use serde_json::json;

/// A backing that fails the `n`th write or fsync with the given error.
struct Faulty {
    fail_write_at: Option<usize>,
    fail_sync_at: Option<usize>,
    writes: usize,
    syncs: usize,
}

fn faulty(fail_write_at: Option<usize>, fail_sync_at: Option<usize>) -> Box<dyn Backing> {
    Box::new(Faulty { fail_write_at, fail_sync_at, writes: 0, syncs: 0 })
}

impl Backing for Faulty {
    fn write_all(&mut self, _: &[u8]) -> io::Result<()> {
        self.writes += 1;
        if self.fail_write_at == Some(self.writes) {
            return Err(io::Error::new(
                io::ErrorKind::StorageFull,
                "injected: no space left on device",
            ));
        }
        Ok(())
    }

    fn sync(&mut self) -> io::Result<()> {
        self.syncs += 1;
        if self.fail_sync_at == Some(self.syncs) {
            return Err(io::Error::other("injected: fsync failed (EIO)"));
        }
        Ok(())
    }
}

fn dir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("osw-durability-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// A Witness-backed input log that misses its acknowledgment deadline for input `fail_at` (the
/// native seam).
struct WitnessStub {
    fail_at: u64,
}

impl InputLog for WitnessStub {
    fn append(
        &mut self,
        input: &openswarm_proto::Input,
    ) -> Result<openswarm_world::Ack, openswarm_world::DurabilityError> {
        if input.seq == self.fail_at {
            return Err(openswarm_world::DurabilityError {
                path: PathBuf::from("witness://run/inputs"),
                op: "ack",
                source: io::Error::new(
                    io::ErrorKind::TimedOut,
                    "injected: no acknowledgment within 50 ms",
                ),
            });
        }
        Ok(openswarm_world::Ack { seq: input.seq, digest: "sha256:stub".into() })
    }
}

/// A core over the echo world whose input log is `inputs` and whose event log is `events`.
fn core(out: &Path, inputs: Box<dyn Backing>, events: Box<dyn Backing>) -> (Core, Fatal) {
    let log = FileInputLog::with_backing(&out.join("inputs.jsonl"), inputs);
    core_with_log(out, Box::new(log), events)
}

/// A core over the echo world with the input log given (the seam the native Witness-backed log
/// uses).
fn core_with_log(
    out: &Path,
    mut log: Box<dyn InputLog>,
    events: Box<dyn Backing>,
) -> (Core, Fatal) {
    let config = json!({"agents": ["agent-1", "agent-2"], "durationS": 60, "seed": 1});
    let (events, feed) = EventLog::with_backing(&out.join("events.jsonl"), events);
    let events = Arc::new(Mutex::new(events));
    let fatal: Fatal = Arc::default();
    let sinks = {
        let (fatal, events) = (fatal.clone(), events.clone());
        Sinks {
            on_input: Box::new(move |i| match log.append(i) {
                Ok(_) => Ok(()),
                Err(e) => {
                    fatal.lock().unwrap().get_or_insert(e.to_string());
                    Err(openswarm_engine::SinkError::from_error(e))
                }
            }),
            on_event: Box::new(move |es| es.iter().for_each(|e| events.lock().unwrap().event(e))),
        }
    };
    let eng = Engine::new(&config, Box::new(EchoWorld::new()), sinks).unwrap();
    let shared =
        Shared::new("echo".into(), eng.agents().iter().cloned().collect::<BTreeSet<_>>(), feed);
    let stats = create_log(&out.join("stats.jsonl")).unwrap();
    let parts = CoreParts {
        eng,
        clock: Clock::start(),
        shared,
        events,
        fatal: fatal.clone(),
        out: out.to_path_buf(),
        stats,
        seal: None,
        state: None,
    };
    let (core, _handle, _rx) = Core::new(parts);
    (core, fatal)
}

fn act(core: &mut Core, agent: &str) -> (u16, serde_json::Value) {
    let (tx, rx) = tokio::sync::oneshot::channel();
    core.act(agent, json!({"a": "ping", "x": 1}), Instant::now(), None, tx);
    rx.blocking_recv().expect("a reply")
}

#[test]
fn the_durability_mode_is_explicit() {
    assert_eq!(DURABILITY.to_json(), json!({"mode": "fsync-each-input", "groupCommitMs": 0}));
}

#[test]
fn a_failed_fsync_of_an_input_is_never_acknowledged() {
    let out = dir("fsync");
    // the open is input 1 (write 1, fsync 1); the first act is input 2: its fsync fails
    let (mut core, fatal) = core(&out, faulty(None, Some(2)), faulty(None, None));
    let opened = core.open();
    assert_eq!(opened["ok"], true, "{opened}");
    let before = core.control_state();
    let (status, reply) = act(&mut core, "agent-1");
    assert_eq!(status, 500, "{reply}");
    assert_eq!(reply["ok"], false);
    let why = reply["error"].as_str().unwrap();
    assert!(
        why.contains("not recorded") &&
            why.contains("fsync") &&
            why.contains("inputs.jsonl") &&
            why.contains("EIO"),
        "{why}"
    );
    assert!(fatal.lock().unwrap().is_some());
    // nothing was applied: the input and event counters and the state are as before the act
    let after = core.control_state();
    assert_eq!(
        (after["inputs"].as_u64(), after["events"].as_u64(), after["state"].as_str()),
        (before["inputs"].as_u64(), before["events"].as_u64(), before["state"].as_str())
    );
    assert_eq!(after["inputs"], 1);
    // a later act, a close: never ok again; the server's loop ends with the named failure
    let (status, reply) = act(&mut core, "agent-2");
    assert_eq!((status, reply["ok"].as_bool()), (500, Some(false)));
    let closed = core.close("test");
    assert_eq!(closed["ok"], false, "{closed}");
    let (_tx, rx) = std::sync::mpsc::channel();
    let e = core.run(rx).unwrap_err();
    assert!(e.starts_with("fsync ") && e.contains("inputs.jsonl"), "{e}");
    assert!(!out.join("final.json").exists(), "no final state after a durability failure");
    std::fs::remove_dir_all(&out).unwrap();
}

#[test]
fn a_failed_write_of_an_input_is_never_acknowledged() {
    let out = dir("write");
    let (mut core, _) = core(&out, faulty(Some(2), None), faulty(None, None));
    assert_eq!(core.open()["ok"], true);
    let (status, reply) = act(&mut core, "agent-1");
    assert_eq!(status, 500, "{reply}");
    assert!(reply["error"].as_str().unwrap().contains("write "), "{reply}");
    let (_tx, rx) = std::sync::mpsc::channel();
    let e = core.run(rx).unwrap_err();
    assert!(e.contains("no space left"), "{e}");
    std::fs::remove_dir_all(&out).unwrap();
}

#[test]
fn a_failed_open_input_is_not_acknowledged() {
    let out = dir("open");
    let (mut core, _) = core(&out, faulty(None, Some(1)), faulty(None, None));
    let opened = core.open();
    assert_eq!(opened["ok"], false, "{opened}");
    assert!(opened["error"].as_str().unwrap().contains("fsync"), "{opened}");
    std::fs::remove_dir_all(&out).unwrap();
}

#[test]
fn a_final_state_that_cannot_be_published_ends_the_run_with_a_named_failure() {
    use std::os::unix::fs::PermissionsExt;
    let out = dir("final");
    let (mut core, fatal) = core(&out, faulty(None, None), faulty(None, None));
    assert_eq!(core.open()["ok"], true);
    assert_eq!(act(&mut core, "agent-1").0, 200);
    // the run directory can no longer take a file: the final state's publication fails
    std::fs::set_permissions(&out, std::fs::Permissions::from_mode(0o500)).unwrap();
    let closed = core.close("test");
    std::fs::set_permissions(&out, std::fs::Permissions::from_mode(0o755)).unwrap();
    if closed["ok"] == true {
        eprintln!(
            "running with the right to write into mode 500 directories: that case is skipped"
        );
        return;
    }
    let why = fatal.lock().unwrap().clone().unwrap();
    assert!(why.starts_with("create ") && why.contains("final.json"), "{why}");
    assert!(!out.join("final.json").exists());
    let (_tx, rx) = std::sync::mpsc::channel();
    assert_eq!(core.run(rx).unwrap_err(), why);
    std::fs::remove_dir_all(&out).unwrap();
}

#[test]
fn a_failed_event_fsync_blocks_the_final_state() {
    let out = dir("events");
    let (mut core, fatal) = core(&out, faulty(None, None), faulty(None, Some(1)));
    assert_eq!(core.open()["ok"], true);
    let closed = core.close("test");
    assert_eq!(closed["ok"], false, "{closed}");
    let why = fatal.lock().unwrap().clone().unwrap();
    assert!(why.starts_with("fsync ") && why.contains("events.jsonl"), "{why}");
    assert!(!out.join("final.json").exists());
    std::fs::remove_dir_all(&out).unwrap();
}

#[test]
fn a_missed_witness_acknowledgment_is_never_acknowledged_either() {
    let out = dir("witness");
    let (mut core, fatal) =
        core_with_log(&out, Box::new(WitnessStub { fail_at: 2 }), faulty(None, None));
    assert_eq!(core.open()["ok"], true);
    let before = core.control_state();
    let (status, reply) = act(&mut core, "agent-1");
    assert_eq!(status, 500, "{reply}");
    assert!(reply["error"].as_str().unwrap().contains("ack witness://run/inputs"), "{reply}");
    let after = core.control_state();
    assert_eq!(
        (after["inputs"].clone(), after["events"].clone(), after["state"].clone()),
        (before["inputs"].clone(), before["events"].clone(), before["state"].clone())
    );
    let closed = core.close("test");
    assert_eq!(closed["ok"], false, "{closed}");
    assert!(!out.join("final.json").exists());
    let (_tx, rx) = std::sync::mpsc::channel();
    let e = core.run(rx).unwrap_err();
    assert!(e.starts_with("ack ") && e.contains("no acknowledgment"), "{e}");
    assert!(fatal.lock().unwrap().is_some());
    std::fs::remove_dir_all(&out).unwrap();
}
