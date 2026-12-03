//! `WitnessClient` against a `Witness` served over a real Unix socket: the sequencer's
//! `WitnessJournal` over the client end to end, a wrong-UID peer dropped before any byte, and a
//! fake sequencer (the engine) proving nothing is observable before the acknowledgment.

use std::{
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex,
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

use openswarm_engine::{EchoWorld, Engine, Sinks, State as EngineState};
use openswarm_lifecycle::protocol::RecipeDigest;
use openswarm_proto::{canonical, Input};
use openswarm_service_auth::{authorize, ExpectedPeer};
use openswarm_witness::{
    client::WitnessClient,
    journal::RunJournal,
    proto::{decode_request, encode_reply, read_frame, write_frame, MAX_WORLD_REQUEST},
    state::Witness,
    Caller, Evidence, EvidenceFacts, PinnedConfig, Registration, State, WitnessError,
};
use openswarm_world::{
    access::{WitnessError as WorldWitnessError, WitnessInputLog, WitnessJournal},
    InputLog as _,
};
use serde_json::json;
use tokio::net::UnixListener;

/// Receipts that show the live world guest ready (nothing stopped yet).
struct LiveReady;

impl Evidence for LiveReady {
    fn verify_receipts(&mut self, _: &Registration) -> Result<EvidenceFacts, WitnessError> {
        Ok(EvidenceFacts {
            live: Some(openswarm_witness::GuestFacts {
                handle: openswarm_lifecycle::protocol::Handle::from_bytes([1; 16]),
                recipe: RecipeDigest::from_bytes([1; 32]),
                role: openswarm_lifecycle::protocol::Role::LiveWorld,
                startup_verified: true,
                launches_digest: None,
                ready: true,
                done: false,
                survivors: None,
                world: None,
                host_fault: false,
                stop_complete: false,
                stop_receipt_sha256: None,
            }),
            replay: None,
            receipts: 3,
            host_faults: 0,
        })
    }
}

fn dir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("osw-wc-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d.canonicalize().unwrap()
}

fn config() -> PinnedConfig {
    PinnedConfig::new(
        "1".repeat(64),
        json!({"agents": 2, "durationS": 10, "task": "echo", "seed": 1}),
    )
    .unwrap()
}

fn registration() -> Registration {
    Registration {
        run: "run-1".into(),
        helper_config: RecipeDigest::from_bytes([9; 32]),
        live_recipe: RecipeDigest::from_bytes([1; 32]),
        replay_recipe: RecipeDigest::from_bytes([2; 32]),
        agent_recipes: Vec::new(),
        world_sha256: "a".repeat(64),
        bundle_sha256: None,
        sdk_sha256: "b".repeat(64),
        python_sha256: "c".repeat(64),
        witness_gid: 31003,
    }
}

/// A one-socket test server: peer-checks, reads one request, serves it through the Witness as
/// `caller`, replies. `delay` holds every reply (the stalled Witness); `acked_at` records when
/// the last reply was written; `handled` counts requests that reached the Witness.
struct Server {
    socket: PathBuf,
    witness: Arc<Mutex<Witness>>,
    handled: Arc<AtomicU64>,
    acked_at: Arc<Mutex<Option<Instant>>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Server {
    fn start(
        dir: &std::path::Path,
        caller: Caller,
        expected: Option<u32>,
        delay: Duration,
    ) -> Server {
        let run = dir.join("run");
        std::fs::create_dir(&run).unwrap();
        let journal = RunJournal::create(&run, &config()).unwrap();
        let witness = Arc::new(Mutex::new(Witness::new(
            config(),
            registration(),
            Box::new(journal),
            Box::new(LiveReady),
        )));
        let socket = dir.join("w.sock");
        let handled = Arc::new(AtomicU64::new(0));
        let acked_at = Arc::new(Mutex::new(None));
        let stop = Arc::new(AtomicBool::new(false));
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (w, h, a, s, path) =
            (witness.clone(), handled.clone(), acked_at.clone(), stop.clone(), socket.clone());
        let thread = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            rt.block_on(async move {
                let listener = UnixListener::bind(&path).unwrap();
                let expected = match expected {
                    Some(uid) => ExpectedPeer::development(uid).unwrap(),
                    None => ExpectedPeer::development_current().unwrap(),
                };
                ready_tx.send(()).unwrap();
                loop {
                    let accepted =
                        tokio::time::timeout(Duration::from_millis(50), listener.accept()).await;
                    if s.load(Ordering::SeqCst) {
                        return;
                    }
                    let Ok(Ok((mut stream, _))) = accepted else { continue };
                    if authorize(&stream, expected).is_err() {
                        drop(stream);
                        continue;
                    }
                    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
                    let Ok(raw) = read_frame(&mut stream, MAX_WORLD_REQUEST, deadline).await else {
                        continue;
                    };
                    let reply = match decode_request(&raw) {
                        Ok(req) => {
                            h.fetch_add(1, Ordering::SeqCst);
                            w.lock().unwrap().handle(caller, &req)
                        }
                        Err(e) => openswarm_witness::proto::Reply::refused(e.to_string()),
                    };
                    tokio::time::sleep(delay).await;
                    *a.lock().unwrap() = Some(Instant::now());
                    let _ = write_frame(&mut stream, &encode_reply(&reply), deadline).await;
                }
            });
        });
        ready_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        Server { socket, witness, handled, acked_at, stop, thread: Some(thread) }
    }

    fn client(&self) -> WitnessClient {
        let me = ExpectedPeer::development(current_uid()).unwrap();
        WitnessClient::new(self.socket.clone(), me).unwrap().with_deadline(Duration::from_secs(2))
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            t.join().unwrap();
        }
    }
}

fn current_uid() -> u32 {
    // the tokio socket pair's peer credentials, as the development profile discovers them
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    rt.block_on(async { ExpectedPeer::development_current().unwrap().uid() })
}

fn input(seq: u64, t: i64) -> Input {
    if seq == 1 {
        Input { seq, t, k: "open".into(), agent: None, body: None, why: None, req: None }
    } else {
        Input {
            seq,
            t,
            k: "act".into(),
            agent: Some("agent-1".into()),
            body: Some(json!({"a": "ping"})),
            why: None,
            req: None,
        }
    }
}

#[test]
fn the_sequencer_journal_appends_through_the_client_end_to_end() {
    let d = dir("e2e");
    let server = Server::start(&d, Caller::World, None, Duration::ZERO);
    let mut journal = WitnessJournal::new(Box::new(server.client()));
    let ack = journal.append(&input(1, 1000)).unwrap();
    let mut line = canonical(&serde_json::to_value(input(1, 1000)).unwrap()).into_bytes();
    line.push(b'\n');
    assert_eq!(
        ack,
        openswarm_world::Ack { seq: 1, digest: openswarm_witness::sha256_prefixed(&line) }
    );
    journal.append(&input(2, 1002)).unwrap();
    // an out-of-order input: refused by the Witness (poisoned), Storage for the world
    let e = journal.append(&input(4, 1004)).unwrap_err();
    assert_eq!(e.op, "ack");
    assert!(e.to_string().contains("out of order: expected 3, got 4"), "{e}");
    assert!(journal
        .append(&input(3, 1003))
        .unwrap_err()
        .to_string()
        .contains("closed after an earlier failure"));
    assert!(matches!(server.witness.lock().unwrap().state(), State::Poisoned { .. }));
    assert_eq!(server.witness.lock().unwrap().status().inputs, 2);
    assert_eq!(server.handled.load(Ordering::SeqCst), 3);
    // the exchange verbs through the same client
    let client = server.client();
    let e = client.begin(1, 0, "hello", &json!({"id": 1, "op": "hello"})).unwrap_err();
    assert!(e.to_string().contains("poisoned"), "{e}");
    drop(server);
    std::fs::remove_dir_all(&d).unwrap();
}

#[test]
fn the_exchange_verbs_round_trip_and_the_coordinator_reads_status() {
    let d = dir("exchange");
    let server = Server::start(&d, Caller::World, None, Duration::ZERO);
    let client = server.client();
    let expanded: serde_json::Value =
        serde_json::from_str(&config().hello_config_canonical().unwrap()).unwrap();
    let hello = json!({"id": 1, "op": "hello", "t": 0, "api": 1, "config": expanded});
    let digest = client.begin(1, 0, "hello", &hello).unwrap();
    assert_eq!(digest, openswarm_witness::sha256_hex(canonical(&hello).as_bytes()));
    client.complete(1, &"e".repeat(64), &"f".repeat(64), 0).unwrap();
    let mut j = WitnessJournal::new(Box::new(server.client()));
    j.append(&input(1, 1000)).unwrap();
    let ev = openswarm_proto::Event {
        n: 1,
        seq: 1,
        t: 0,
        actor: "arena".into(),
        kind: "open".into(),
        data: json!({}),
        reason: None,
    };
    let ack = client.event(&ev).unwrap();
    assert_eq!(ack.n, 1);
    // a score pass bigger than one `events` request: split, in order, every line once
    let pass: Vec<openswarm_proto::Event> = (2..=1501)
        .map(|n| openswarm_proto::Event {
            n,
            actor: format!("agent-{n}"),
            kind: "score".into(),
            data: json!({"value": 0.0, "rank": 1, "units": 0}),
            ..ev.clone()
        })
        .collect();
    let ack = client.events(&pass).unwrap();
    assert_eq!(ack.n, 1501);
    let sealed = client
        .seal(
            &json!({"state": "closed", "closeReason": "done", "inputs": 1, "events": 1501}),
            "done",
        )
        .unwrap();
    assert_eq!((sealed.inputs, sealed.events, sealed.calls), (1, 1501, 1));
    let run = d.join("run");
    assert_eq!(
        std::fs::read_to_string(run.join("world-transcript.jsonl")).unwrap().lines().count(),
        1
    );
    let ns: Vec<u64> = std::fs::read_to_string(run.join("events.jsonl"))
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap()["n"].as_u64().unwrap())
        .collect();
    assert_eq!(ns, (1..=1501).collect::<Vec<_>>());
    drop(server);
    let d2 = dir("coord");
    let coordinator = Server::start(&d2, Caller::Coordinator, None, Duration::ZERO);
    let c = coordinator.client();
    assert_eq!(c.status().unwrap().state, State::Recording);
    assert!(c.verdict().unwrap().is_none(), "pending");
    // a world verb on the coordinator socket is refused by the route ACL
    let mut j = WitnessJournal::new(Box::new(coordinator.client()));
    let e = j.append(&input(1, 0)).unwrap_err();
    assert!(e.to_string().contains("may not input"), "{e}");
    drop(coordinator);
    std::fs::remove_dir_all(&d).unwrap();
    std::fs::remove_dir_all(&d2).unwrap();
}

#[test]
fn a_wrong_uid_is_dropped_before_any_byte_on_either_side() {
    let d = dir("uid");
    let other = current_uid().wrapping_add(1).max(1);
    // the server expects another UID: our connection is dropped unread, the Witness never runs
    let server = Server::start(&d, Caller::World, Some(other), Duration::ZERO);
    let mut client = server.client();
    let e = client.append_acknowledged(&input(1, 0)).unwrap_err();
    assert!(
        matches!(e, WorldWitnessError::Storage { .. } | WorldWitnessError::Unavailable { .. }),
        "{e}"
    );
    assert_eq!(server.handled.load(Ordering::SeqCst), 0, "no request reached the Witness");
    assert_eq!(server.witness.lock().unwrap().status().inputs, 0);
    // the client expects another Witness UID: it sends nothing and reports Unavailable
    let mut impostor =
        WitnessClient::new(server.socket.clone(), ExpectedPeer::development(other).unwrap())
            .unwrap();
    let e = impostor.append_acknowledged(&input(1, 0)).unwrap_err();
    assert!(matches!(e, WorldWitnessError::Unavailable { .. }), "{e}");
    assert_eq!(server.handled.load(Ordering::SeqCst), 0);
    drop(server);
    // no Witness at all
    let mut gone = WitnessClient::new(
        d.join("missing.sock"),
        ExpectedPeer::development(current_uid()).unwrap(),
    )
    .unwrap();
    assert!(matches!(
        gone.append_acknowledged(&input(1, 0)).unwrap_err(),
        WorldWitnessError::Unavailable { .. }
    ));
    std::fs::remove_dir_all(&d).unwrap();
}

#[test]
fn a_late_witness_is_a_timeout_and_nothing_is_applied() {
    let d = dir("late");
    let server = Server::start(&d, Caller::World, None, Duration::from_millis(600));
    let mut client = server.client().with_deadline(Duration::from_millis(200));
    let e = client.append_acknowledged(&input(1, 0)).unwrap_err();
    assert!(matches!(e, WorldWitnessError::Timeout { .. }), "{e}");
    drop(server);
    std::fs::remove_dir_all(&d).unwrap();
}

#[test]
fn the_engine_applies_nothing_before_the_acknowledgment() {
    // a stalled Witness: every ack takes 300 ms; the first event must come after the ack
    let d = dir("apply");
    let server = Server::start(&d, Caller::World, None, Duration::from_millis(300));
    let mut journal = WitnessJournal::new(Box::new(server.client()));
    let first_event_at: Arc<Mutex<Option<Instant>>> = Arc::default();
    let seen = first_event_at.clone();
    let sinks = Sinks {
        on_input: Box::new(move |i| {
            journal.append(i).map(drop).map_err(openswarm_engine::SinkError::from_error)
        }),
        on_event: Box::new(move |_| {
            seen.lock().unwrap().get_or_insert_with(Instant::now);
        }),
    };
    let cfg = serde_json::Value::Object(config().engine_config);
    let mut eng = Engine::new(&cfg, Box::new(EchoWorld::new()), sinks).unwrap();
    let started = Instant::now();
    assert!(eng.open(1_000));
    let acked = server.acked_at.lock().unwrap().expect("the Witness acked");
    let event = first_event_at.lock().unwrap().expect("open emits an event");
    assert!(acked >= started + Duration::from_millis(250), "the ack was held");
    assert!(event >= acked, "the open event was emitted before the Witness acknowledged the input");
    assert_eq!(eng.state(), EngineState::Open);
    assert_eq!(server.witness.lock().unwrap().status().inputs, 1);

    // the Witness refuses (an act for an unknown agent fails its typed shape? no: poison it first)
    let poison = server.client();
    let _ = poison.begin(7, 0, "x", &json!({"op": "x"}));
    assert!(matches!(server.witness.lock().unwrap().state(), State::Poisoned { .. }));
    let reply = eng.act(1_500, "agent-1", &json!({"a": "ping"}));
    assert_eq!(reply["ok"], json!(false), "{reply}");
    assert!(reply["error"].as_str().unwrap().contains("not recorded"), "{reply}");
    assert!(eng.halted().is_some());
    assert_eq!(
        server.witness.lock().unwrap().status().inputs,
        1,
        "the refused act is not in the record"
    );
    drop(server);
    std::fs::remove_dir_all(&d).unwrap();
}
