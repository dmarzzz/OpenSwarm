//! `GuestWorld` against a fake Witness exchange and an in-process line-protocol world connected
//! through a real Unix socket slot: one accept, peer-checked, then every call wrapped in
//! `begin`/`complete`. Each misbehaviour must be a typed fault with nothing partial returned.

use std::{
    io::{BufRead, BufReader, Write},
    os::unix::net::UnixStream,
    path::PathBuf,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    },
    thread,
    time::Duration,
};

use openswarm_engine::World;
use openswarm_proto::{canonical, Event};
use openswarm_service_auth::ExpectedPeer;
use openswarm_world_guest::{
    EventAck, ExchangeError, GuestDeadlines, GuestError, GuestFault, GuestSlot, GuestWorld, Sealed,
    SharedExchange, SlotWatch, WitnessExchange,
};
use openswarm_world_transport::observe::{Failure, Outcome, RpcObserver, Stage};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

fn sha(b: &[u8]) -> String {
    hex::encode(Sha256::digest(b))
}

#[derive(Clone, Copy, Default, PartialEq)]
enum Witness {
    #[default]
    Good,
    WrongDigest,
    RefuseComplete,
}

#[derive(Clone, Default)]
struct Fake {
    mode: Witness,
    seal_ok: bool,
    log: Arc<Mutex<Vec<String>>>,
}

impl WitnessExchange for Fake {
    fn begin(
        &mut self,
        call: u64,
        seq: u64,
        op: &str,
        request: &Value,
    ) -> Result<String, ExchangeError> {
        self.log.lock().expect("log").push(format!("begin {call} {seq} {op}"));
        if self.mode == Witness::WrongDigest {
            return Ok("0".repeat(64));
        }
        Ok(sha(canonical(request).as_bytes()))
    }

    fn complete(
        &mut self,
        call: u64,
        answer: &str,
        effects: &str,
        n: u64,
    ) -> Result<(), ExchangeError> {
        self.log.lock().expect("log").push(format!("complete {call} {answer} {effects} {n}"));
        if self.mode == Witness::RefuseComplete {
            return Err(ExchangeError::Refused { verb: "complete", why: "no".into() });
        }
        Ok(())
    }

    fn event(&mut self, event: &Event) -> Result<EventAck, ExchangeError> {
        Ok(EventAck { n: event.n, event_sha256: String::new() })
    }

    fn seal(&mut self, _: &Value, reason: &str) -> Result<Sealed, ExchangeError> {
        self.log.lock().expect("log").push(format!("seal {reason}"));
        if self.seal_ok {
            return Ok(Sealed {
                inputs: 0,
                events: 0,
                calls: 0,
                inputs_sha256: String::new(),
                events_sha256: String::new(),
                final_sha256: String::new(),
            });
        }
        Err(ExchangeError::Timeout)
    }
}

type Answer = fn(&str, u64) -> Option<String>;

fn good(op: &str, id: u64) -> Option<String> {
    let result = if op == "hello" { json!({"name": "fake"}) } else { Value::Null };
    Some(json!({"id": id, "ok": true, "result": result}).to_string())
}

/// The world end: answers with `answer`, counts the request lines it received.
fn serve(stream: UnixStream, answer: Answer, seen: Arc<AtomicUsize>) {
    thread::spawn(move || {
        let mut out = stream.try_clone().expect("clone");
        for line in BufReader::new(stream).lines() {
            let Ok(line) = line else { return };
            seen.fetch_add(1, Ordering::SeqCst);
            let req: Value = serde_json::from_str(&line).expect("request");
            let (op, id) = (req["op"].as_str().unwrap_or(""), req["id"].as_u64().unwrap_or(0));
            if let Some(a) = answer(op, id) &&
                out.write_all(format!("{a}\n").as_bytes()).is_err()
            {
                return;
            }
        }
    });
}

struct Rig {
    path: PathBuf,
    rt: tokio::runtime::Runtime,
}

impl Rig {
    fn new(tag: &str) -> Rig {
        let path = std::env::temp_dir().join(format!("osg-{}-{tag}.sock", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("rt");
        Rig { path, rt }
    }

    fn me(&self) -> u32 {
        self.rt
            .block_on(async { ExpectedPeer::development_current() })
            .expect("development peer")
            .uid()
    }

    /// Bind the slot, connect the world end, accept as `peer` within `wait`.
    fn slot(
        &self,
        peer: u32,
        answer: Answer,
        seen: Arc<AtomicUsize>,
        wait: Duration,
    ) -> Result<(GuestSlot, SlotWatch), GuestError> {
        self.rt.block_on(async {
            let listener = tokio::net::UnixListener::bind(&self.path).expect("bind");
            let world = UnixStream::connect(&self.path).expect("connect");
            serve(world, answer, seen);
            let deadline = tokio::time::Instant::now() + wait;
            GuestSlot::accept(listener, ExpectedPeer::development(peer).expect("peer"), deadline)
                .await
        })
    }

    fn world(&self, mode: Witness, answer: Answer) -> (GuestWorld, Fake, Arc<AtomicUsize>) {
        let (w, fake, seen, _) = self.watched(mode, answer);
        (w, fake, seen)
    }

    fn watched(
        &self,
        mode: Witness,
        answer: Answer,
    ) -> (GuestWorld, Fake, Arc<AtomicUsize>, SlotWatch) {
        let seen = Arc::new(AtomicUsize::new(0));
        let (slot, watch) =
            self.slot(self.me(), answer, seen.clone(), Duration::from_secs(2)).expect("slot");
        let fake = Fake { mode, ..Fake::default() };
        let deadlines =
            GuestDeadlines { call: Duration::from_millis(300), init: Duration::from_millis(300) };
        let exchange = SharedExchange::new(Box::new(fake.clone()));
        let w = GuestWorld::accept_shared(slot, exchange, deadlines).expect("guest world");
        (w, fake, seen, watch)
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

fn config() -> Map<String, Value> {
    json!({"agents": ["a"], "durationS": 10}).as_object().cloned().unwrap_or_default()
}

#[test]
fn happy_path_acknowledges_every_call_in_order() {
    let rig = Rig::new("happy");
    let (w, fake, _) = rig.world(Witness::Good, good);
    let mut w = w.pinned_config(&config());
    assert_eq!(w.hello(&config()).expect("hello").name, "fake");
    assert!(w.setup().expect("setup").is_empty());
    let hello_answer = json!({"id": 1, "ok": true, "result": {"name": "fake"}}).to_string();
    let none = sha(b"[]");
    assert_eq!(
        *fake.log.lock().expect("log"),
        [
            "begin 1 0 hello".to_string(),
            format!("complete 1 {} {none} 0", sha(hello_answer.as_bytes())),
            "begin 2 0 setup".to_string(),
            format!("complete 2 {} {none} 0", sha(good("setup", 2).unwrap_or_default().as_bytes())),
        ]
    );
    assert_eq!(w.fault(), None);
}

#[test]
fn a_begin_digest_mismatch_is_a_fault_and_nothing_is_sent() {
    let rig = Rig::new("digest");
    let (mut w, fake, seen) = rig.world(Witness::WrongDigest, good);
    w.hello(&config()).expect_err("mismatch");
    assert!(matches!(w.fault(), Some(GuestFault::BeginDigest { call: 1, .. })), "{:?}", w.fault());
    assert_eq!(seen.load(Ordering::SeqCst), 0);
    assert!(w.setup().is_err());
    assert_eq!(fake.log.lock().expect("log").len(), 1);
}

#[test]
fn a_refused_complete_is_a_fault_and_returns_nothing() {
    let rig = Rig::new("complete");
    let (mut w, _, _) = rig.world(Witness::RefuseComplete, good);
    let e = w.hello(&config()).expect_err("refused");
    assert!(e.0.starts_with("witness complete of call 1: "), "{}", e.0);
    assert!(matches!(w.fault(), Some(GuestFault::Complete { call: 1, .. })));
    assert!(w.setup().is_err());
}

#[test]
fn an_oversize_answer_is_never_completed() {
    let rig = Rig::new("oversize");
    let (mut w, fake, _) = rig.world(Witness::Good, |_, id| {
        Some(format!("{{\"id\":{id},\"x\":\"{}\"}}", "x".repeat(2 << 20)))
    });
    w.hello(&config()).expect_err("oversize");
    assert!(
        matches!(w.fault(), Some(GuestFault::Protocol(ref m)) if m.starts_with("an answer to hello is over"))
    );
    assert_eq!(*fake.log.lock().expect("log"), ["begin 1 0 hello"]);
}

#[test]
fn a_stalled_world_times_out() {
    let rig = Rig::new("stall");
    let (mut w, fake, _) =
        rig.world(Witness::Good, |op, id| if op == "hello" { good(op, id) } else { None });
    w.hello(&config()).expect("hello");
    let e = w.setup().expect_err("stall");
    assert_eq!(e.0, "setup took longer than 300 ms");
    assert_eq!(w.fault(), Some(GuestFault::Protocol("setup took longer than 300 ms".into())));
    assert_eq!(fake.log.lock().expect("log").len(), 3);
}

#[test]
fn hello_must_carry_the_pinned_config() {
    let rig = Rig::new("pinned");
    let (w, fake, seen) = rig.world(Witness::Good, good);
    let mut other = config();
    other.insert("clock".into(), json!({"epochMs": 1}));
    let mut w = w.pinned_config(&config());
    w.hello(&other).expect_err("unpinned");
    assert_eq!(w.fault(), Some(GuestFault::Hello("hello config is not the pinned config")));
    assert!(fake.log.lock().expect("log").is_empty());
    assert_eq!(seen.load(Ordering::SeqCst), 0);
    assert!(w.hello(&config()).is_err(), "a stopped world stays stopped");
}

#[test]
fn a_second_authenticated_connection_poisons_the_world() {
    let rig = Rig::new("second");
    let (mut w, fake, _, watch) = rig.watched(Witness::Good, good);
    w.hello(&config()).expect("hello");
    let poisoner = w.poisoner();
    let second = rig.rt.block_on(async {
        let late = tokio::net::UnixStream::connect(&rig.path).await.expect("second connect");
        let e = watch.second().await;
        drop(late);
        e
    });
    assert!(matches!(second, GuestError::SecondConnection), "{second}");
    poisoner.poison(GuestFault::Second);
    assert!(w.setup().is_err());
    assert_eq!(w.fault(), Some(GuestFault::Second));
    assert_eq!(fake.log.lock().expect("log").len(), 2, "no begin after the poison");
}

#[test]
fn the_wrong_peer_is_closed_unread_and_does_not_poison() {
    let rig = Rig::new("peer");
    let seen = Arc::new(AtomicUsize::new(0));
    let e = rig
        .slot(rig.me().wrapping_add(1), good, seen.clone(), Duration::from_millis(200))
        .expect_err("peer");
    // the only connection came from an unexpected uid: closed before any byte, accept waited on
    assert!(matches!(e, GuestError::Peer(_)), "{e}");
    assert_eq!(seen.load(Ordering::SeqCst), 0);
}

#[test]
fn no_connection_is_an_accept_timeout() {
    let rig = Rig::new("timeout");
    let e = rig.rt.block_on(async {
        let listener = tokio::net::UnixListener::bind(&rig.path).expect("bind");
        let deadline = tokio::time::Instant::now() + Duration::from_millis(50);
        GuestSlot::accept(listener, ExpectedPeer::development(0).expect("peer"), deadline).await
    });
    assert!(matches!(e, Err(GuestError::AcceptTimeout)));
}

/// The world end for the poison test: answers `hello` at once; for `setup` it reports the
/// request on `got` and answers only once `release` fires.
struct GatedPeer {
    shutdown: UnixStream,
    thread: Option<thread::JoinHandle<()>>,
}

impl Drop for GatedPeer {
    fn drop(&mut self) {
        let _ = self.shutdown.shutdown(std::net::Shutdown::Both);
        if let Some(thread) = self.thread.take() {
            let result = thread.join();
            if !std::thread::panicking() {
                result.expect("gated peer joined");
            }
        }
    }
}

fn gated(
    stream: UnixStream,
    got: std::sync::mpsc::Sender<()>,
    release: std::sync::mpsc::Receiver<()>,
) -> GatedPeer {
    stream.set_read_timeout(Some(Duration::from_secs(2))).expect("read bound");
    stream.set_write_timeout(Some(Duration::from_secs(2))).expect("write bound");
    let shutdown = stream.try_clone().expect("shutdown handle");
    let thread = thread::spawn(move || {
        let mut out = stream.try_clone().expect("clone");
        for line in BufReader::new(stream).lines() {
            let Ok(line) = line else { return };
            let req: Value = serde_json::from_str(&line).expect("request");
            let (op, id) = (req["op"].as_str().unwrap_or(""), req["id"].as_u64().unwrap_or(0));
            if op != "hello" {
                let _ = got.send(());
                if release.recv_timeout(Duration::from_secs(2)).is_err() {
                    return;
                }
            }
            let fx =
                if op == "hello" { json!([]) } else { json!([{"scoreEvents": {"who": null}}]) };
            let a = json!({"id": id, "ok": true, "result": good(op, id).map(|_| Value::Null), "effects": fx});
            let a = if op == "hello" { good(op, id).unwrap_or_default() } else { a.to_string() };
            let _ = out.write_all(format!("{a}\n").as_bytes());
        }
    });
    GatedPeer { shutdown, thread: Some(thread) }
}

#[test]
fn a_poison_during_an_outstanding_call_releases_nothing() {
    let rig = Rig::new("inflight");
    let (got_tx, got) = std::sync::mpsc::channel();
    let (release, release_rx) = std::sync::mpsc::channel();
    let me = rig.me();
    let (slot, _watch, _peer) = rig.rt.block_on(async {
        let listener = tokio::net::UnixListener::bind(&rig.path).expect("bind");
        let world = UnixStream::connect(&rig.path).expect("connect");
        let peer = gated(world, got_tx, release_rx);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        let (slot, watch) =
            GuestSlot::accept(listener, ExpectedPeer::development(me).expect("peer"), deadline)
                .await
                .expect("slot");
        (slot, watch, peer)
    });
    let fake = Fake::default();
    let deadlines = GuestDeadlines { call: Duration::from_secs(2), init: Duration::from_secs(2) };
    let (observer, observations) = RpcObserver::channel(2).expect("observer");
    let mut w =
        GuestWorld::accept_shared(slot, SharedExchange::new(Box::new(fake.clone())), deadlines)
            .expect("guest world")
            .with_rpc_observer(observer);
    w.hello(&config()).expect("hello");
    assert_eq!(observations.try_recv().expect("hello timing").outcome, Outcome::Validated);
    let poisoner = w.poisoner();
    let (r, w) = thread::scope(|scope| {
        let call = scope.spawn(move || {
            let r = w.setup();
            (r, w)
        });
        got.recv_timeout(Duration::from_secs(2)).expect("setup reached the world");
        poisoner.poison(GuestFault::Second);
        let _ = release.send(());
        call.join().expect("call thread")
    });
    let e = r.expect_err("poisoned call releases nothing");
    assert_eq!(e.0, GuestFault::Second.to_string());
    assert_eq!(w.fault(), Some(GuestFault::Second));
    let log = fake.log.lock().expect("log").clone();
    assert_eq!(log.iter().filter(|l| l.starts_with("complete 2")).count(), 0, "{log:?}");
    assert!(log.contains(&"begin 2 0 setup".to_string()), "{log:?}");
    let observed = observations.try_recv().expect("cancelled RPC timing");
    assert_eq!(observed.call, Some(2));
    assert_eq!(observed.outcome, Outcome::Failed(Failure::ReceiveClosed));
    assert!(observed.duration(Stage::Receive).is_some());
    assert!(observed.duration(Stage::Complete).is_none());
    assert!(observed.duration(Stage::Cleanup).is_some());
    assert_eq!(observations.counters().offered, 2);
}

#[test]
fn begin_names_the_input_seq_the_cursor_holds() {
    let rig = Rig::new("cursor");
    let (w, fake, _) = rig.world(Witness::Good, good);
    let mut w = w;
    w.hello(&config()).expect("hello");
    w.seq_cursor().store(7, Ordering::SeqCst);
    w.on_open(5).expect("open");
    let log = fake.log.lock().expect("log").clone();
    assert_eq!(log[0], "begin 1 0 hello");
    assert_eq!(log[2], "begin 2 7 open", "{log:?}");
}

// --- the live carrier ends after the seal (the guest's init needs EOF to report Done) --------

/// The world end: answers every line (`final` and `scores` with `{}`), and sends on `eof` once
/// it reads EOF.
fn serve_until_eof(stream: UnixStream, eof: std::sync::mpsc::Sender<()>) {
    thread::spawn(move || {
        let mut out = stream.try_clone().expect("clone");
        for line in BufReader::new(stream).lines() {
            let Ok(line) = line else { break };
            let req: Value = serde_json::from_str(&line).expect("request");
            let (op, id) = (req["op"].as_str().unwrap_or(""), req["id"].as_u64().unwrap_or(0));
            let result = match op {
                "hello" => json!({"name": "fake"}),
                "final" | "scores" => json!({}),
                _ => Value::Null,
            };
            let a = json!({"id": id, "ok": true, "result": result});
            if out.write_all(format!("{a}\n").as_bytes()).is_err() {
                break;
            }
        }
        let _ = eof.send(());
    });
}

fn carried(rig: &Rig, seal_ok: bool) -> (GuestWorld, Fake, std::sync::mpsc::Receiver<()>) {
    let (tx, rx) = std::sync::mpsc::channel();
    let me = rig.me();
    let (slot, _watch) = rig
        .rt
        .block_on(async {
            let listener = tokio::net::UnixListener::bind(&rig.path).expect("bind");
            serve_until_eof(UnixStream::connect(&rig.path).expect("connect"), tx);
            let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
            GuestSlot::accept(listener, ExpectedPeer::development(me).expect("peer"), deadline)
                .await
        })
        .expect("slot");
    let fake = Fake { seal_ok, ..Fake::default() };
    let deadlines =
        GuestDeadlines { call: Duration::from_millis(500), init: Duration::from_millis(500) };
    let w = GuestWorld::accept_shared(slot, SharedExchange::new(Box::new(fake.clone())), deadlines)
        .expect("guest world");
    (w, fake, rx)
}

#[test]
fn the_world_reads_eof_once_the_final_state_is_sealed() {
    let rig = Rig::new("eof");
    let (mut w, fake, eof) = carried(&rig, true);
    let exchange = w.exchange();
    let carrier = w.shutdown_handle();
    let _poisoner = w.poisoner(); // the server keeps one: dropping the world alone is no EOF
    w.hello(&config()).expect("hello");
    w.close(5).expect("close");
    // the engine reads the final state and the scores after the close: the carrier is still up
    assert!(eof.recv_timeout(Duration::from_millis(200)).is_err(), "EOF before the final state");
    w.final_state().expect("final_state after close");
    w.scores().expect("scores after close");
    assert!(eof.recv_timeout(Duration::from_millis(200)).is_err(), "EOF before the seal");
    exchange.seal_and_end(&json!({}), "time", Some(&carrier)).expect("seal");
    eof.recv_timeout(Duration::from_secs(1)).expect("the world reads EOF after the seal");
    assert_eq!(w.fault(), None, "a sealed end is not a fault");
    let log = fake.log.lock().expect("log").clone();
    let order: Vec<&str> = log
        .iter()
        .filter(|l| l.starts_with("begin") || l.starts_with("seal"))
        .map(String::as_str)
        .collect();
    assert_eq!(
        order,
        ["begin 1 0 hello", "begin 2 0 close", "begin 3 0 final", "begin 4 0 scores", "seal time"]
    );
    assert_eq!(log.iter().filter(|l| l.starts_with("complete")).count(), 4);
}

#[test]
fn a_failed_seal_still_ends_the_carrier() {
    let rig = Rig::new("eof-fail");
    let (mut w, _fake, eof) = carried(&rig, false);
    let exchange = w.exchange();
    let carrier = w.shutdown_handle();
    let _poisoner = w.poisoner();
    w.hello(&config()).expect("hello");
    w.close(5).expect("close");
    w.final_state().expect("final_state");
    assert_eq!(
        exchange.seal_and_end(&json!({}), "time", Some(&carrier)).err(),
        Some(ExchangeError::Timeout)
    );
    eof.recv_timeout(Duration::from_secs(1)).expect("the world reads EOF after a failed seal");
}
