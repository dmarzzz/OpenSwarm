//! Contract tests of `openswarm_witness::serve` under one test UID: the peer check before any
//! byte, the route ACL before the body is typed, the frame bounds, the deadlines, the per-role
//! budgets with the coordinator's reserved slot, the replay slot's single connection and the
//! bounded shutdown that joins everything. The state machine behind `Witness::handle` is exercised
//! only as far as `status`; its own tests are in `state.rs`.
//!
//! The native forbidden-UID matrix (`native_matrix`, ignored) needs the Linux root fixture named
//! by `OPENSWARM_WITNESS_NATIVE_FIXTURE` and fails loudly without it: it never passes vacuously.

use std::{
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

use openswarm_lifecycle::protocol::RecipeDigest;
use openswarm_proto::{Event, Input};
use openswarm_service_auth::ExpectedPeer;
use openswarm_witness::{
    proto::{self, FrozenHead, Reply, Request, Stream},
    serve::{serve, serve_with, Counters, ServeOptions, ServiceTasks},
    state::Witness,
    Ack, Counts, EventAck, Evidence, EvidenceFacts, Journal, Peers, PinnedConfig, Registration,
    Sealed, State, TranscriptEntry, Verdict, WitnessError, WitnessListeners,
};
use serde_json::{json, Value};
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::UnixStream,
    time::Instant,
};

static NEXT: AtomicU64 = AtomicU64::new(0);

/// A unique short directory (Darwin's `sockaddr_un` is small), removed on drop.
struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let path = PathBuf::from(format!(
            "/tmp/os-witness-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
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

/// A journal that stores nothing and answers plausibly: serve's tests never reach the record.
struct NullJournal(PathBuf);

impl Journal for NullJournal {
    fn run_dir(&self) -> &Path {
        &self.0
    }
    fn append_input(&mut self, input: &Input) -> Result<Ack, WitnessError> {
        Ok(Ack { seq: input.seq, digest: "sha256:00".into() })
    }
    fn append_event(&mut self, event: &Event) -> Result<EventAck, WitnessError> {
        Ok(EventAck { n: event.n, event_sha256: "sha256:00".into() })
    }
    fn append_transcript(&mut self, _: &TranscriptEntry) -> Result<(), WitnessError> {
        Ok(())
    }
    fn append_barrier(&mut self, _: &FrozenHead) -> Result<(), WitnessError> {
        Ok(())
    }
    fn seal(&mut self, _: &Value, _: &str) -> Result<Sealed, WitnessError> {
        Err(WitnessError::refused("seal", "null journal"))
    }
    fn publish_verdict(
        &mut self,
        _: &Verdict,
        _: &openswarm_record::replay::Verdict,
    ) -> Result<(), WitnessError> {
        Err(WitnessError::refused("verdict", "null journal"))
    }
    fn counts(&self) -> Counts {
        Counts::default()
    }
    fn committed(&self, _: bool, _: u64, _: usize) -> Result<Vec<u8>, WitnessError> {
        Ok(Vec::new())
    }
}

struct NoEvidence;

impl Evidence for NoEvidence {
    fn verify_receipts(&mut self, _: &Registration) -> Result<EvidenceFacts, WitnessError> {
        Ok(EvidenceFacts::default())
    }
}

fn witness(dir: &Path) -> Witness {
    let config = PinnedConfig::new("a".repeat(64), json!({})).unwrap();
    let digest = RecipeDigest::from_bytes([7; 32]);
    let registration = Registration {
        run: "run-1".into(),
        helper_config: digest.clone(),
        live_recipe: digest.clone(),
        replay_recipe: digest,
        agent_recipes: Vec::new(),
        world_sha256: "b".repeat(64),
        bundle_sha256: None,
        sdk_sha256: "c".repeat(64),
        python_sha256: "d".repeat(64),
        witness_gid: 1,
    };
    Witness::new(
        config,
        registration,
        Box::new(NullJournal(dir.to_path_buf())),
        Box::new(NoEvidence),
    )
}

fn me() -> ExpectedPeer {
    ExpectedPeer::development_current().unwrap()
}

/// A development peer that is not this process's UID.
fn not_me() -> ExpectedPeer {
    let mine = me().uid();
    ExpectedPeer::development(if mine == 60_000 { 60_001 } else { 60_000 }).unwrap()
}

fn all_me() -> Peers {
    Peers::development_current().unwrap()
}

fn status_frame() -> Vec<u8> {
    proto::encode_request(&Request::Status {}).unwrap()
}

/// One request on `socket`: the reply, or `None` when the peer closed without a reply.
async fn exchange(socket: &Path, body: &[u8], reply_bound: usize) -> Option<Reply> {
    let mut s = UnixStream::connect(socket).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    proto::write_frame(&mut s, body, deadline).await.unwrap();
    match proto::read_frame(&mut s, reply_bound, deadline).await {
        Ok(raw) => Some(proto::decode_reply(&raw, reply_bound).unwrap()),
        Err(_) => None,
    }
}

/// Connect, write `bytes` raw, and count the bytes the peer sends before closing.
async fn bytes_back(socket: &Path, bytes: &[u8]) -> usize {
    let mut s = UnixStream::connect(socket).await.unwrap();
    s.write_all(bytes).await.unwrap();
    let mut got = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(10), s.read_to_end(&mut got)).await.unwrap();
    got.len()
}

async fn state(tasks: &ServiceTasks) -> State {
    tasks.witness().lock().await.state().clone()
}

/// Poll `counters` until `pred` holds or ten seconds pass.
async fn until(tasks: &ServiceTasks, pred: impl Fn(&Counters) -> bool) -> Counters {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let c = tasks.counters();
        if pred(&c) || Instant::now() >= deadline {
            return c;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn a_wrong_uid_peer_is_refused_before_any_byte_is_read_or_written() {
    let dir = TempDir::new();
    let listeners = WitnessListeners::in_dir(dir.path());
    let peers = Peers { world: not_me(), ..all_me() };
    let tasks = serve(witness(dir.path()), &listeners, peers).await.unwrap();
    let input = proto::encode_request(&Request::Input {
        seq: 1,
        input: json!({"seq":1,"t":0,"k":"open"}),
        epoch_ms: None,
    })
    .unwrap();
    let mut framed = (input.len() as u32).to_be_bytes().to_vec();
    framed.extend_from_slice(&input);
    assert_eq!(
        bytes_back(&listeners.world.socket, &framed).await,
        0,
        "a refused peer gets no byte"
    );
    let c = until(&tasks, |c| c.world_peer_refused == 1).await;
    assert_eq!(c.world_peer_refused, 1);
    assert_eq!((c.world_accepted, c.handled, c.route_refused, c.frame_refused), (0, 0, 0, 0));
    assert_eq!(state(&tasks).await, State::Recording, "the handler never ran");
    // the same UID on the coordinator socket is served
    let reply = exchange(&listeners.coordinator.socket, &status_frame(), proto::REPLY).await;
    assert!(matches!(&reply, Some(Reply::Status(s)) if s.state == State::Recording), "{reply:?}");
    let report = tasks.shutdown(Duration::from_secs(5)).await;
    assert_eq!(report.listeners, 4);
}

#[tokio::test]
async fn a_verb_the_role_may_not_send_is_refused_before_its_body_is_typed() {
    let dir = TempDir::new();
    let listeners = WitnessListeners::in_dir(dir.path());
    let tasks = serve(witness(dir.path()), &listeners, all_me()).await.unwrap();
    // `status` carries a body the typed parser would refuse: the ACL answers first, so the
    // refusal names the route, not the body, and the Witness is not poisoned
    let raw = br#"{"protocol":"openswarm.witness.v1","verb":"status","junk":{"deep":[1,2,3]}}"#;
    let reply = exchange(&listeners.world.socket, raw, proto::REPLY).await;
    assert!(
        matches!(&reply, Some(Reply::Refused { why }) if why.contains("World may not status")),
        "{reply:?}"
    );
    let reply = exchange(&listeners.observer.socket, &status_frame(), proto::REPLY).await;
    assert!(
        matches!(&reply, Some(Reply::Refused { why }) if why.contains("Observer may not status")),
        "{reply:?}"
    );
    let seal = proto::encode_request(&Request::Seal {
        final_document: json!({}),
        close_reason: "done".into(),
    })
    .unwrap();
    let reply = exchange(&listeners.coordinator.socket, &seal, proto::REPLY).await;
    assert!(
        matches!(&reply, Some(Reply::Refused { why }) if why.contains("Coordinator may not seal")),
        "{reply:?}"
    );
    let c = tasks.counters();
    assert_eq!((c.route_refused, c.handled, c.replies), (3, 0, 3));
    assert_eq!(state(&tasks).await, State::Recording);
    tasks.shutdown(Duration::from_secs(5)).await;
}

#[tokio::test]
async fn frames_over_the_bound_are_refused_at_the_bound() {
    let dir = TempDir::new();
    let listeners = WitnessListeners::in_dir(dir.path());
    let tasks = serve(witness(dir.path()), &listeners, all_me()).await.unwrap();
    // a prefix over the read socket's 4 KiB bound: refused from the prefix alone, body never read
    let len = (proto::MAX_READ_REQUEST as u32 + 1).to_be_bytes();
    let mut s = UnixStream::connect(&listeners.coordinator.socket).await.unwrap();
    s.write_all(&len).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    let raw = proto::read_frame(&mut s, proto::REPLY, deadline).await.unwrap();
    let reply = proto::decode_reply(&raw, proto::REPLY).unwrap();
    assert!(
        matches!(&reply, Reply::Refused { why } if why.contains("over the 4096 byte bound")),
        "{reply:?}"
    );
    // a world frame inside the listener's bound but over its verb's own bound
    let big = format!(
        r#"{{"protocol":"openswarm.witness.v1","verb":"complete","call":1,"answer_sha256":"{}","effects_sha256":"a","effects":0}}"#,
        "a".repeat(proto::COMPLETE_REQUEST)
    );
    let reply = exchange(&listeners.world.socket, big.as_bytes(), proto::REPLY).await;
    assert!(
        matches!(&reply, Some(Reply::Refused { why }) if why.contains("over its 4096 byte bound")),
        "{reply:?}"
    );
    // a world frame over the largest world bound: prefix refused
    let len = (proto::MAX_WORLD_REQUEST as u32 + 1).to_be_bytes();
    let mut s = UnixStream::connect(&listeners.world.socket).await.unwrap();
    s.write_all(&len).await.unwrap();
    let raw = proto::read_frame(&mut s, proto::REPLY, deadline).await.unwrap();
    assert!(matches!(proto::decode_reply(&raw, proto::REPLY).unwrap(), Reply::Refused { .. }));
    // not strict JSON
    let reply = exchange(&listeners.coordinator.socket, b"[1]", proto::REPLY).await;
    assert!(matches!(&reply, Some(Reply::Refused { why }) if why.contains("object")), "{reply:?}");
    let c = tasks.counters();
    assert_eq!((c.frame_refused, c.handled), (4, 0));
    assert_eq!(state(&tasks).await, State::Recording);
    tasks.shutdown(Duration::from_secs(5)).await;
}

#[tokio::test]
async fn a_silent_client_is_closed_at_the_deadline_without_a_reply() {
    let dir = TempDir::new();
    let listeners = WitnessListeners::in_dir(dir.path());
    let options = ServeOptions { deadline: Duration::from_millis(300), ..ServeOptions::default() };
    let tasks = serve_with(witness(dir.path()), &listeners, all_me(), options).await.unwrap();
    let started = Instant::now();
    assert_eq!(bytes_back(&listeners.observer.socket, b"").await, 0);
    let took = started.elapsed();
    assert!(took >= Duration::from_millis(250) && took < Duration::from_secs(5), "{took:?}");
    // a client that sends only part of a frame is cut the same way
    assert_eq!(bytes_back(&listeners.world.socket, &[0, 0, 0, 10, b'{']).await, 0);
    let c = until(&tasks, |c| c.frame_refused == 2).await;
    assert_eq!((c.frame_refused, c.replies, c.handled), (2, 0, 0));
    tasks.shutdown(Duration::from_secs(5)).await;
}

#[tokio::test]
async fn stalled_world_connections_never_take_the_coordinator_slot() {
    let dir = TempDir::new();
    let listeners = WitnessListeners::in_dir(dir.path());
    assert_eq!(listeners.world.budget, 5);
    let options = ServeOptions { deadline: Duration::from_secs(4), ..ServeOptions::default() };
    let tasks = serve_with(witness(dir.path()), &listeners, all_me(), options).await.unwrap();
    // seven world connections that send nothing: five hold the budget, two wait in the backlog
    let mut stalled = Vec::new();
    for _ in 0..7 {
        stalled.push(UnixStream::connect(&listeners.world.socket).await.unwrap());
    }
    let c = until(&tasks, |c| c.world_accepted == 5).await;
    assert_eq!(c.world_accepted, 5, "the budget admits exactly five");
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(tasks.counters().world_accepted, 5, "the sixth waits in the kernel backlog");
    // the coordinator is served at once
    let started = Instant::now();
    let reply = exchange(&listeners.coordinator.socket, &status_frame(), proto::REPLY).await;
    assert!(matches!(reply, Some(Reply::Status(_))), "{reply:?}");
    assert!(started.elapsed() < Duration::from_secs(2), "status waited behind the world");
    // and so is the observer
    let head = proto::encode_request(&Request::Head {}).unwrap();
    let reply = exchange(&listeners.observer.socket, &head, proto::HEAD_REPLY).await;
    assert!(reply.is_some(), "the observer slot is independent of the world's");
    // when the stalled ones time out, the backlog is admitted
    let c = until(&tasks, |c| c.world_accepted == 7).await;
    assert_eq!(c.world_accepted, 7);
    drop(stalled);
    let report = tasks.shutdown(Duration::from_secs(5)).await;
    assert_eq!(report.listeners, 4);
}

#[tokio::test]
async fn the_replay_slot_takes_one_connection_and_closes_the_rest_unread() {
    let dir = TempDir::new();
    let listeners = WitnessListeners::in_dir(dir.path());
    let peers = Peers { observer: not_me(), ..all_me() };
    let tasks = serve(witness(dir.path()), &listeners, peers).await.unwrap();
    let first = UnixStream::connect(&listeners.replay_slot.socket).await.unwrap();
    let c = until(&tasks, |c| c.replay_started == 1).await;
    assert_eq!((c.replay_accepted, c.replay_started, c.replay_closed_unread), (1, 1, 0));
    // the second passes the peer check and is still closed with nothing read
    assert_eq!(bytes_back(&listeners.replay_slot.socket, b"hello").await, 0);
    let c = until(&tasks, |c| c.replay_closed_unread == 1).await;
    assert_eq!((c.replay_accepted, c.replay_started, c.replay_closed_unread), (2, 1, 1));
    // a wrong UID on the slot is a peer refusal, not a closed-unread
    let mut probe = UnixStream::connect(&listeners.observer.socket).await.unwrap();
    let mut buf = [0u8; 1];
    assert_eq!(probe.read(&mut buf).await.unwrap(), 0);
    let c = until(&tasks, |c| c.observer_peer_refused == 1).await;
    assert_eq!(c.observer_peer_refused, 1);
    drop(first);
    let report = tasks.shutdown(Duration::from_secs(5)).await;
    assert_eq!(report.listeners, 4);
    assert_eq!(report.aborted, 0, "the replay task ended with its stream");
}

#[tokio::test]
async fn shutdown_joins_every_task_and_unlinks_only_its_sockets() {
    let dir = TempDir::new();
    let listeners = WitnessListeners::in_dir(dir.path());
    let metrics = tokio::runtime::Handle::current().metrics();
    let before = metrics.num_alive_tasks();
    let options = ServeOptions { deadline: Duration::from_secs(30), ..ServeOptions::default() };
    let tasks = serve_with(witness(dir.path()), &listeners, all_me(), options).await.unwrap();
    for p in tasks.paths() {
        assert!(p.exists(), "{}", p.display());
    }
    // two connections in flight, one of them stalled past the shutdown bound
    let stalled = UnixStream::connect(&listeners.world.socket).await.unwrap();
    let reply = exchange(&listeners.coordinator.socket, &status_frame(), proto::REPLY).await;
    assert!(matches!(reply, Some(Reply::Status(_))));
    until(&tasks, |c| c.world_accepted == 1).await;
    let paths: Vec<PathBuf> = tasks.paths().iter().map(|p| p.to_path_buf()).collect();
    let started = Instant::now();
    let report = tasks.shutdown(Duration::from_millis(500)).await;
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "shutdown is bounded: {:?}",
        started.elapsed()
    );
    assert_eq!(report.listeners, 4);
    // both connection tasks are joined: the finished `status` and the stalled one, which the stop
    // signal closes before the bound
    assert_eq!((report.finished, report.aborted), (2, 0), "{report:?}");
    // the stalled client sees its connection end
    let mut stalled = stalled;
    let mut buf = [0u8; 1];
    let n = tokio::time::timeout(Duration::from_secs(5), stalled.read(&mut buf))
        .await
        .unwrap()
        .unwrap_or(0);
    assert_eq!(n, 0);
    for p in &paths {
        assert!(!p.exists(), "{} was not unlinked", p.display());
        let mut lock = p.as_os_str().to_os_string();
        lock.push(".lock");
        assert!(Path::new(&lock).exists(), "the lock file outlives the listener");
    }
    // every task this owner spawned has ended
    let deadline = Instant::now() + Duration::from_secs(5);
    while metrics.num_alive_tasks() > before && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(metrics.num_alive_tasks(), before, "tasks leaked past shutdown");
    // nothing answers any more
    assert!(UnixStream::connect(&paths[1]).await.is_err());
}

#[tokio::test]
async fn a_live_listener_is_not_replaced_and_a_failed_bind_leaves_nothing_behind() {
    let dir = TempDir::new();
    let listeners = WitnessListeners::in_dir(dir.path());
    let first = serve(witness(dir.path()), &listeners, all_me()).await.unwrap();
    let e = serve(witness(dir.path()), &listeners, all_me()).await.err().unwrap();
    assert!(
        matches!(&e, WitnessError::Refused { verb: "listen", why } if why.contains("lock")),
        "{e}"
    );
    for p in first.paths() {
        assert!(p.exists(), "the refused bind unlinked {}", p.display());
    }
    assert!(matches!(
        exchange(&listeners.coordinator.socket, &status_frame(), proto::REPLY).await,
        Some(Reply::Status(_))
    ));
    first.shutdown(Duration::from_secs(5)).await;
    // a bind that fails on the third socket leaves no socket of its own
    let mut partial = WitnessListeners::in_dir(dir.path());
    partial.observer.socket = dir.path().join("missing").join("observer.sock");
    let e = serve(witness(dir.path()), &partial, all_me()).await.err().unwrap();
    assert!(matches!(e, WitnessError::Refused { verb: "listen", .. }), "{e}");
    assert!(!partial.world.socket.exists() && !partial.coordinator.socket.exists());
}

#[tokio::test]
async fn the_observer_reads_and_the_coordinator_asks_through_their_own_sockets() {
    let dir = TempDir::new();
    let listeners = WitnessListeners::in_dir(dir.path());
    let tasks = serve(witness(dir.path()), &listeners, all_me()).await.unwrap();
    let verdict = proto::encode_request(&Request::Verdict {}).unwrap();
    let reply = exchange(&listeners.coordinator.socket, &verdict, proto::REPLY).await;
    assert!(reply.is_some());
    let page =
        proto::encode_request(&Request::Page { stream: Stream::Inputs, offset: 0, max_bytes: 16 })
            .unwrap();
    let reply = exchange(&listeners.observer.socket, &page, proto::PAGE_REPLY).await;
    assert!(reply.is_some());
    let c = tasks.counters();
    assert_eq!((c.handled, c.replies, c.route_refused), (2, 2, 0));
    tasks.shutdown(Duration::from_secs(5)).await;
}

#[tokio::test]
async fn read_verbs_answer_from_the_snapshot_while_the_witness_is_held() {
    let dir = TempDir::new();
    let listeners = WitnessListeners::in_dir(dir.path());
    let options = ServeOptions { deadline: Duration::from_millis(500), ..ServeOptions::default() };
    let tasks = serve_with(witness(dir.path()), &listeners, all_me(), options).await.unwrap();
    // hold the state machine the way a replay does, for the whole test
    let witness = tasks.witness();
    let held = witness.lock().await;
    // `status` and `head` answer within the deadline from the snapshot
    let started = Instant::now();
    let reply = exchange(&listeners.coordinator.socket, &status_frame(), proto::REPLY).await;
    assert!(matches!(&reply, Some(Reply::Status(s)) if s.state == State::Recording), "{reply:?}");
    let head = proto::encode_request(&Request::Head {}).unwrap();
    let reply = exchange(&listeners.observer.socket, &head, proto::HEAD_REPLY).await;
    assert!(
        matches!(&reply, Some(Reply::Refused { why }) if why.contains("no completed barrier")),
        "{reply:?}"
    );
    assert!(started.elapsed() < Duration::from_millis(500), "{:?}", started.elapsed());
    // a mutating verb still needs the lock: refused as busy, after the deadline
    let input = proto::encode_request(&Request::Input {
        seq: 1,
        input: json!({"seq":1,"t":0,"k":"open"}),
        epoch_ms: None,
    })
    .unwrap();
    let started = Instant::now();
    let reply = exchange(&listeners.world.socket, &input, proto::REPLY).await;
    assert!(
        matches!(&reply, Some(Reply::Refused { why }) if why.contains("the Witness is busy")),
        "{reply:?}"
    );
    assert!(started.elapsed() >= Duration::from_millis(450), "{:?}", started.elapsed());
    let c = tasks.counters();
    assert_eq!((c.handled, c.replies), (3, 3));
    assert_eq!(held.state(), &State::Recording, "nothing changed under the held lock");
    drop(held);
    tasks.shutdown(Duration::from_secs(5)).await;
}

/// A barrier over the empty record `witness()` journals (the null journal commits no bytes).
fn empty_barrier() -> FrozenHead {
    use openswarm_proto::canonical;
    use openswarm_witness::{
        proto::{Extent, Head, Projection},
        sha256_hex,
    };
    let projection = Projection {
        state: "waiting".into(),
        seq: 0,
        cursor: 0,
        now: 0,
        opened: None,
        next_timer: None,
        final_document: None,
    };
    let materialized_sha256 =
        sha256_hex(canonical(&serde_json::to_value(&projection).unwrap()).as_bytes());
    let empty = || Extent { bytes: 0, count: 0, sha256: sha256_hex(b"") };
    FrozenHead {
        head: Head {
            schema: "openswarm.replica-head.v1".into(),
            record_format: openswarm_record::format::RecordFormat::current(),
            source_id: "e".repeat(64),
            spec_sha256: "a".repeat(64),
            config_sha256: PinnedConfig::new("a".repeat(64), json!({})).unwrap().config_sha256(),
            world_sha256: "b".repeat(64),
            through_t: 0,
            inputs: empty(),
            events: empty(),
            materialized_sha256,
        },
        materialized: projection,
    }
}

#[tokio::test]
async fn page_and_verdict_answer_from_the_snapshot_while_the_witness_is_held() {
    let dir = TempDir::new();
    let listeners = WitnessListeners::in_dir(dir.path());
    let options = ServeOptions { deadline: Duration::from_millis(500), ..ServeOptions::default() };
    let tasks = serve_with(witness(dir.path()), &listeners, all_me(), options).await.unwrap();
    // a completed barrier first, so `page` has a committed prefix to answer from
    let barrier =
        proto::encode_request(&Request::CheckpointComplete { frozen: Box::new(empty_barrier()) })
            .unwrap();
    let reply = exchange(&listeners.world.socket, &barrier, proto::REPLY).await;
    assert!(matches!(&reply, Some(Reply::BarrierAck { inputs: 0, events: 0, .. })), "{reply:?}");
    // hold the state machine the way a replay does
    let witness = tasks.witness();
    let held = witness.lock().await;
    let started = Instant::now();
    let page =
        proto::encode_request(&Request::Page { stream: Stream::Inputs, offset: 0, max_bytes: 16 })
            .unwrap();
    let reply = exchange(&listeners.observer.socket, &page, proto::PAGE_REPLY).await;
    assert!(
        matches!(&reply, Some(Reply::Page { stream: Stream::Inputs, offset: 0, next: 0, data, .. })
            if data.is_empty()),
        "{reply:?}"
    );
    assert!(started.elapsed() < Duration::from_millis(500), "{:?}", started.elapsed());
    // `verdict` waits for the lock up to the deadline, then answers the snapshot's `pending`
    let started = Instant::now();
    let verdict = proto::encode_request(&Request::Verdict {}).unwrap();
    let reply = exchange(&listeners.coordinator.socket, &verdict, proto::REPLY).await;
    assert!(
        matches!(&reply, Some(Reply::Pending { state }) if state == "recording"),
        "not busy, the snapshot's pending: {reply:?}"
    );
    let waited = started.elapsed();
    assert!(waited < Duration::from_secs(5), "the verdict outlived its deadline: {waited:?}");
    let c = tasks.counters();
    assert_eq!((c.handled, c.replies), (3, 3));
    assert_eq!(held.state(), &State::Recording, "nothing changed under the held lock");
    drop(held);
    tasks.shutdown(Duration::from_secs(5)).await;
}

/// The native forbidden-UID matrix: a child Witness as the registered Witness UID; for every
/// socket, a connection as each forbidden service UID (every other role, root where it is not the
/// relay, and an unregistered UID) that sends a valid `status` frame first; asserted: zero reply
/// bytes, the refusal counter up by one per probe, the authorized UID served, socket modes and
/// groups. It needs Linux, root and the fixture `OPENSWARM_WITNESS_NATIVE_FIXTURE` (a JSON file
/// naming the six role UIDs, the endpoint groups and the Witness binary); without them it FAILS.
#[test]
#[ignore = "needs the Linux root fixture named by OPENSWARM_WITNESS_NATIVE_FIXTURE"]
fn native_matrix() {
    let fixture = std::env::var_os("OPENSWARM_WITNESS_NATIVE_FIXTURE").unwrap_or_else(|| {
        panic!(
            "OPENSWARM_WITNESS_NATIVE_FIXTURE is not set: the native matrix cannot run and did not"
        )
    });
    // not a #[cfg] gate: off Linux the test must still run and fail, never vanish
    if std::env::consts::OS != "linux" {
        panic!("the native matrix runs on Linux only; this is {}", std::env::consts::OS);
    }
    assert_eq!(rustix::process::geteuid().as_raw(), 0, "the native matrix runs as root");
    let fixture = std::fs::read(&fixture).unwrap_or_else(|e| panic!("fixture {fixture:?}: {e}"));
    let _fixture: Value = serde_json::from_slice(&fixture).expect("fixture is JSON");
    // FOLLOW-UP: drive the binary as the Witness UID and probe each socket as each forbidden UID
    // (`std::os::unix::process::CommandExt::uid` on a probe child); the campaign's receipts go
    // under `.runs/rust-migration/native/`.
    panic!("the native matrix probes are not implemented yet: this test must not pass");
}
