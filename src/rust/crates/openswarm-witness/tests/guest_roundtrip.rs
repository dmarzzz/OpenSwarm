//! `GuestWorld` composed directly with `WitnessClient` (no adapter) against a real `Witness`
//! behind `serve`: an in-process line-protocol world on the accepted slot stream, an `Engine`
//! whose input log is `WitnessJournal` over a second client, every world call acknowledged by the
//! Witness before its line leaves and recorded in `world-transcript.jsonl` with the digests the
//! world end can recompute from the bytes it saw.

use std::{
    io::{BufRead, BufReader, Write},
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
    thread,
    time::Duration,
};

use openswarm_engine::{Engine, SinkError, Sinks, World};
use openswarm_lifecycle::protocol::RecipeDigest;
use openswarm_proto::{canonical, Event};
use openswarm_service_auth::ExpectedPeer;
use openswarm_witness::{
    client::WitnessClient,
    journal::RunJournal,
    serve::{serve, ServiceTasks},
    state::Witness,
    Evidence, EvidenceFacts, Peers, PinnedConfig, Registration, State, TranscriptEntry,
    WitnessError, WitnessListeners,
};
use openswarm_world::{access::WitnessJournal, InputLog as _};
use openswarm_world_guest::{
    EventAck, ExchangeError, GuestFault, GuestSlot, GuestWorld, Sealed, WitnessExchange,
};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

static NEXT: AtomicU64 = AtomicU64::new(0);

fn sha(b: &[u8]) -> String {
    hex::encode(Sha256::digest(b))
}

/// A short directory under /tmp (Darwin's `sockaddr_un` is small), canonical, removed on drop.
struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let path = PathBuf::from(format!(
            "/tmp/osw-gr-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        // the run journal refuses a symlink in the path (Darwin's /tmp is one)
        Self(path.canonicalize().unwrap())
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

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

fn pinned() -> PinnedConfig {
    PinnedConfig::new(
        "1".repeat(64),
        json!({"agents": 2, "durationS": 10, "task": "ping", "seed": 1}),
    )
    .unwrap()
}

/// The `config` hello must carry: the engine's expansion of the pinned config, as the Witness
/// computes it from the same `PinnedConfig`.
fn hello_config(config: &PinnedConfig) -> Map<String, Value> {
    match serde_json::from_str(&config.hello_config_canonical().unwrap()).unwrap() {
        Value::Object(m) => m,
        other => panic!("hello config is an object: {other}"),
    }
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

/// What the world end saw: each request line it read and each answer line it wrote (no LF).
#[derive(Clone, Default)]
struct Wire(Arc<Mutex<Vec<(String, String)>>>);

fn answer(op: &str, id: u64) -> Value {
    let result = match op {
        "hello" => json!({"name": "ping", "actions": {"ping": "one point"}}),
        "act" => json!({"accepted": true, "out": {"pong": true}}),
        "scores" => json!({"agent-1": 0, "agent-2": 0}),
        "view" | "final" => json!({}),
        _ => Value::Null,
    };
    json!({"id": id, "ok": true, "result": result, "effects": []})
}

/// The world end of the slot: a line-protocol world on its own thread.
fn world_end(stream: UnixStream, wire: Wire) {
    thread::spawn(move || {
        let mut out = stream.try_clone().unwrap();
        for line in BufReader::new(stream).lines() {
            let Ok(line) = line else { return };
            let req: Value = serde_json::from_str(&line).unwrap();
            let (op, id) = (req["op"].as_str().unwrap_or(""), req["id"].as_u64().unwrap_or(0));
            let a = answer(op, id).to_string();
            wire.0.lock().unwrap().push((line, a.clone()));
            if out.write_all(format!("{a}\n").as_bytes()).is_err() {
                return;
            }
        }
    });
}

/// A served Witness over a real run directory, the multi-thread runtime it runs on, and the
/// accepted guest slot whose other end is the in-process world.
struct Rig {
    dir: TempDir,
    rt: tokio::runtime::Runtime,
    tasks: Option<ServiceTasks>,
    listeners: WitnessListeners,
    wire: Wire,
}

impl Rig {
    fn start(tag: &str) -> Rig {
        let dir = TempDir::new(tag);
        let run = dir.path().join("run");
        std::fs::create_dir(&run).unwrap();
        let journal = RunJournal::create(&run, &pinned()).unwrap();
        let witness =
            Witness::new(pinned(), registration(), Box::new(journal), Box::new(LiveReady));
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let listeners = WitnessListeners::in_dir(dir.path());
        let tasks = rt
            .block_on(async {
                let peers = Peers::development_current().unwrap();
                serve(witness, &listeners, peers).await
            })
            .unwrap();
        Rig { dir, rt, tasks: Some(tasks), listeners, wire: Wire::default() }
    }

    fn me(&self) -> ExpectedPeer {
        self.rt.block_on(async { ExpectedPeer::development_current() }).unwrap()
    }

    fn world_client(&self) -> WitnessClient {
        WitnessClient::new(self.listeners.world.socket.clone(), self.me())
            .unwrap()
            .with_deadline(Duration::from_secs(5))
    }

    fn coordinator(&self) -> WitnessClient {
        WitnessClient::new(self.listeners.coordinator.socket.clone(), self.me())
            .unwrap()
            .with_deadline(Duration::from_secs(5))
    }

    /// The relay slot: bind, connect the world end, accept it peer-checked.
    fn slot(&self) -> GuestSlot {
        let path = self.dir.path().join("slot.sock");
        let wire = self.wire.clone();
        let me = self.me();
        let (slot, _watch) = self.rt.block_on(async {
            let listener = tokio::net::UnixListener::bind(&path).unwrap();
            world_end(UnixStream::connect(&path).unwrap(), wire);
            let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            GuestSlot::accept(listener, me, deadline).await.unwrap()
        });
        slot
    }

    fn transcript(&self) -> Vec<TranscriptEntry> {
        std::fs::read_to_string(self.dir.path().join("run").join("world-transcript.jsonl"))
            .unwrap_or_default()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        if let Some(tasks) = self.tasks.take() {
            self.rt.block_on(tasks.shutdown(Duration::from_secs(5)));
        }
    }
}

#[test]
fn hello_and_one_act_round_trip_through_the_real_witness() {
    let rig = Rig::start("rt");
    let config = pinned();
    let world = GuestWorld::accept(rig.slot(), Box::new(rig.world_client()))
        .unwrap()
        .pinned_config(&hello_config(&config));
    let exchange = world.exchange();
    let seq = world.seq_cursor();
    let mut journal = WitnessJournal::new(Box::new(rig.world_client()));
    let acked: Arc<Mutex<Vec<EventAck>>> = Arc::default();
    let event_faults: Arc<Mutex<Vec<ExchangeError>>> = Arc::default();
    let (acks, faults) = (acked.clone(), event_faults.clone());
    let sinks = Sinks {
        on_input: Box::new(move |i| {
            journal.append(i).map_err(SinkError::from_error)?;
            // the calls this input causes belong to it
            seq.store(i.seq, Ordering::SeqCst);
            Ok(())
        }),
        on_event: Box::new(move |es: &[Event]| {
            for e in es {
                match exchange.event(e) {
                    Ok(ack) => acks.lock().unwrap().push(ack),
                    Err(f) => faults.lock().unwrap().push(f),
                }
            }
        }),
    };
    let mut eng = Engine::new(&Value::Object(config.engine_config.clone()), Box::new(world), sinks)
        .expect("hello (call 1, the pinned config) and setup");
    assert!(eng.open(1_000));
    let reply = eng.act(1_500, "agent-1", &json!({"a": "ping"}));
    assert_eq!(reply["ok"], json!(true), "{reply}");
    assert_eq!(reply["pong"], json!(true), "{reply}");
    assert!(eng.halted().is_none());
    assert!(event_faults.lock().unwrap().is_empty(), "{:?}", event_faults.lock().unwrap());

    // the coordinator sees every count advance
    let status = rig.coordinator().status().unwrap();
    assert_eq!(status.state, State::Recording);
    assert_eq!(status.inputs, 2, "open and act");
    let events = u64::try_from(acked.lock().unwrap().len()).unwrap();
    assert!(events >= 1);
    assert_eq!(status.events, events);

    // every call the world end saw is in the transcript, in order, with its digests
    let wire = rig.wire.0.lock().unwrap().clone();
    let transcript = rig.transcript();
    assert_eq!(status.calls, u64::try_from(transcript.len()).unwrap());
    assert_eq!(transcript.len(), wire.len());
    for (i, (entry, (request, answer))) in transcript.iter().zip(&wire).enumerate() {
        let request: Value = serde_json::from_str(request).unwrap();
        assert_eq!(entry.call, u64::try_from(i + 1).unwrap());
        assert_eq!(entry.op, request["op"].as_str().unwrap());
        assert_eq!(
            entry.request_sha256,
            sha(canonical(&request).as_bytes()),
            "call {}",
            entry.call
        );
        assert_eq!(entry.answer_sha256, sha(answer.as_bytes()), "call {}", entry.call);
        assert_eq!(entry.effects_sha256, sha(b"[]"), "call {}", entry.call);
        assert_eq!(entry.effects, 0);
    }
    // `Engine::new` says hello (call 1, the pinned config) and sets up; `open` (input 1) calls
    // open and scores; the act (input 2) is one call
    let calls: Vec<(u64, u64, &str)> =
        transcript.iter().map(|e| (e.call, e.seq, e.op.as_str())).collect();
    assert_eq!(
        calls,
        [(1, 0, "hello"), (2, 0, "setup"), (3, 1, "open"), (4, 1, "scores"), (5, 2, "act")]
    );
    let hello = &transcript[0];
    assert_eq!((hello.call, hello.seq, hello.op.as_str()), (1, 0, "hello"));
    let sent: Value = serde_json::from_str(&wire[0].0).unwrap();
    assert_eq!(canonical(&sent["config"]), config.hello_config_canonical().unwrap());
    let act: Vec<&TranscriptEntry> = transcript.iter().filter(|e| e.op == "act").collect();
    assert_eq!(act.len(), 1);
    assert_eq!(act[0].seq, 2, "the act belongs to input 2");
}

/// The real client behind a wrapper that changes the request after the guest world digested it.
struct Tamper(WitnessClient);

impl WitnessExchange for Tamper {
    fn begin(
        &mut self,
        call: u64,
        seq: u64,
        op: &str,
        request: &Value,
    ) -> Result<String, ExchangeError> {
        let mut changed = request.clone();
        if let Value::Object(m) = &mut changed {
            m.insert("tampered".into(), json!(true));
        }
        WitnessExchange::begin(&mut self.0, call, seq, op, &changed)
    }

    fn complete(&mut self, call: u64, a: &str, e: &str, n: u64) -> Result<(), ExchangeError> {
        WitnessExchange::complete(&mut self.0, call, a, e, n)
    }

    fn event(&mut self, event: &Event) -> Result<EventAck, ExchangeError> {
        WitnessExchange::event(&mut self.0, event)
    }

    fn seal(&mut self, doc: &Value, reason: &str) -> Result<Sealed, ExchangeError> {
        WitnessExchange::seal(&mut self.0, doc, reason)
    }
}

#[test]
fn a_begin_digest_mismatch_is_a_typed_fault_and_no_line_is_sent() {
    let rig = Rig::start("tamper");
    let config = pinned();
    let expanded = hello_config(&config);
    let mut world = GuestWorld::accept(rig.slot(), Box::new(Tamper(rig.world_client())))
        .unwrap()
        .pinned_config(&expanded);
    let e = world.hello(&expanded).expect_err("the acknowledged digest is not ours");
    match world.fault() {
        Some(GuestFault::BeginDigest { call: 1, ours, acked }) => {
            assert_ne!(ours, acked);
            assert!(e.0.contains(&ours), "{}", e.0);
        }
        other => panic!("expected BeginDigest for call 1, got {other:?}"),
    }
    assert!(rig.wire.0.lock().unwrap().is_empty(), "no line reached the world");
    assert!(world.setup().is_err(), "a faulted world stays stopped");
    assert!(rig.wire.0.lock().unwrap().is_empty());
    assert_eq!(rig.coordinator().status().unwrap().calls, 0, "nothing completed");
    assert!(rig.transcript().is_empty());
}

#[test]
fn exchange_errors_keep_unavailable_and_refused_typed() {
    let rig = Rig::start("errs");
    // no Witness at this path: Unavailable, not a frame fault
    let mut gone = WitnessClient::new(rig.dir.path().join("missing.sock"), rig.me()).unwrap();
    let e = WitnessExchange::begin(&mut gone, 1, 0, "hello", &json!({"op": "hello"})).unwrap_err();
    assert!(matches!(e, ExchangeError::Unavailable { .. }), "{e}");
    // out of order on the real Witness: a refusal of the verb, its reason kept
    let mut client = rig.world_client();
    let e = WitnessExchange::begin(&mut client, 7, 0, "x", &json!({"op": "x"})).unwrap_err();
    assert!(
        matches!(&e, ExchangeError::Refused { verb: "begin", why } if why.contains("out of order")),
        "{e}"
    );
}
