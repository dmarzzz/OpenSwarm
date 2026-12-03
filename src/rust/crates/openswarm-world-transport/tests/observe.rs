//! Actual stream RPCs with optional diagnostics. Delays exercise stage boundaries, not throughput.

use std::{
    io::{BufRead, BufReader, Write},
    net::Shutdown,
    os::unix::net::UnixStream,
    panic::{catch_unwind, AssertUnwindSafe},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use openswarm_engine::World;
use openswarm_world_transport::{
    observe::{
        Counters, Failure, Observation, Observations, Operation, Outcome, RpcObserver, Stage,
    },
    CallHook, LineWorld, StreamCarrier,
};
use serde_json::{json, Map, Value};

const WAIT: Duration = Duration::from_secs(2);
const STAGES: [Stage; 9] = [
    Stage::Prepare,
    Stage::Begin,
    Stage::Encode,
    Stage::Send,
    Stage::Receive,
    Stage::Validate,
    Stage::Complete,
    Stage::Return,
    Stage::Cleanup,
];

struct Rig {
    world: LineWorld<StreamCarrier>,
    seen: Arc<AtomicUsize>,
    _peer: Peer,
}

struct Peer {
    shutdown: UnixStream,
    thread: Option<JoinHandle<()>>,
}

impl Rig {
    fn new(
        answer: impl Fn(&str, u64) -> Option<String> + Send + 'static,
        deadline: Duration,
    ) -> Self {
        let (ours, theirs) = UnixStream::pair().expect("pair");
        theirs.set_read_timeout(Some(WAIT)).expect("read timeout");
        theirs.set_write_timeout(Some(WAIT)).expect("write timeout");
        let shutdown = theirs.try_clone().expect("shutdown");
        let seen = Arc::new(AtomicUsize::new(0));
        let requests = seen.clone();
        let peer = thread::spawn(move || {
            let mut writer = theirs.try_clone().expect("writer");
            for line in BufReader::new(theirs).lines() {
                let Ok(line) = line else { return };
                let req: Value = serde_json::from_str(&line).expect("request");
                requests.fetch_add(1, Ordering::SeqCst);
                if let Some(answer) =
                    answer(req["op"].as_str().expect("op"), req["id"].as_u64().expect("id")) &&
                    writer.write_all(format!("{answer}\n").as_bytes()).is_err()
                {
                    return;
                }
            }
        });
        let peer = Peer { shutdown, thread: Some(peer) };
        let world = LineWorld::over_stream(ours, deadline, deadline).expect("world");
        Self { world, seen, _peer: peer }
    }

    fn observe(mut self, capacity: usize) -> (Self, Observations) {
        let (observer, observations) = RpcObserver::channel(capacity).expect("bounded observer");
        self.world = self.world.with_rpc_observer(observer);
        (self, observations)
    }

    fn hook(mut self, hook: Hook) -> Self {
        self.world = self.world.with_hook(Box::new(hook));
        self
    }
}

impl Drop for Peer {
    fn drop(&mut self) {
        let _ = self.shutdown.shutdown(Shutdown::Both);
        if let Some(peer) = self.thread.take() {
            let result = peer.join();
            if !thread::panicking() {
                result.expect("peer joined");
            }
        }
    }
}

fn good(op: &str, id: u64) -> Option<String> {
    let result = if op == "hello" { json!({"name": "fake"}) } else { Value::Null };
    Some(json!({"id": id, "ok": true, "result": result, "effects": []}).to_string())
}

fn config() -> Map<String, Value> {
    json!({"agents": ["a"], "durationS": 10}).as_object().cloned().expect("config")
}

#[test]
fn disabling_between_calls_retains_prior_samples_and_keeps_world_usable() {
    let (mut rig, observations) = Rig::new(good, WAIT).observe(4);
    rig.world.hello(&config()).expect("observed hello");
    observations.disable();
    rig.world.setup().expect("ordinary setup after capture");
    assert_eq!(rig.seen.load(Ordering::SeqCst), 2);
    assert_eq!(observations.try_recv().expect("prior hello retained").operation, Operation::Hello);
    assert!(observations.try_recv().is_err());
    assert_eq!(
        observations.counters(),
        Counters { offered: 1, queued: 1, full: 0, disconnected: 0 }
    );
}

#[derive(Default)]
struct Hook {
    begin: Duration,
    complete: Duration,
    reject_begin: bool,
    reject_complete: bool,
    panic_begin: bool,
}

impl CallHook for Hook {
    fn begin(&mut self, _: u64, _: &str, _: &Value) -> Result<(), String> {
        thread::sleep(self.begin);
        assert!(!self.panic_begin, "controlled hook panic");
        if self.reject_begin {
            Err("first begin fault".into())
        } else {
            Ok(())
        }
    }

    fn complete(&mut self, _: u64, _: &[u8], _: &[Value]) -> Result<(), String> {
        thread::sleep(self.complete);
        if self.reject_complete {
            Err("first complete fault".into())
        } else {
            Ok(())
        }
    }
}

fn record(observations: &Observations) -> Observation {
    let record = observations.try_recv().expect("terminal observation");
    let sum: Duration = STAGES.iter().filter_map(|s| record.duration(*s)).sum();
    assert_eq!(sum, record.elapsed, "intervals partition the measured RPC");
    record
}

#[test]
fn live_stages_include_hook_ack_waits_and_keep_the_existing_deadline_boundary() {
    let begin = Duration::from_millis(120);
    let complete = Duration::from_millis(30);
    let receive = Duration::from_millis(20);
    let (mut rig, observations) = Rig::new(
        move |op, id| {
            thread::sleep(receive);
            good(op, id)
        },
        Duration::from_millis(100),
    )
    .hook(Hook { begin, complete, ..Hook::default() })
    .observe(2);
    assert_eq!(rig.world.hello(&config()).expect("begin is outside carrier deadline").name, "fake");
    let observed = record(&observations);
    assert_eq!(observed.call, Some(1));
    assert_eq!(observed.operation, Operation::Hello);
    assert_eq!(observed.outcome, Outcome::Validated);
    assert!(observed.duration(Stage::Begin).expect("begin") >= begin);
    assert!(observed.duration(Stage::Complete).expect("complete") >= complete);
    // The peer's delay begins after reading the line, possibly before the sender gets its ACK.
    assert!(
        observed.duration(Stage::Send).expect("send") +
            observed.duration(Stage::Receive).expect("receive") >=
            receive
    );
    assert!(observed.duration(Stage::Encode).is_some());
    assert!(observed.duration(Stage::Validate).is_some());
    assert!(observed.duration(Stage::Cleanup).is_none());
    assert_eq!(observations.counters(), Counters { offered: 1, queued: 1, ..Counters::default() });
}

#[test]
fn saturated_and_disconnected_diagnostics_do_not_change_results() {
    let (mut rig, observations) = Rig::new(good, WAIT).observe(1);
    assert_eq!(rig.world.hello(&config()).expect("hello").name, "fake");
    for _ in 0..4 {
        assert!(rig.world.setup().expect("queue pressure cannot refuse work").is_empty());
    }
    let first = record(&observations);
    assert_eq!(first.call, Some(1));
    assert!(first.duration(Stage::Begin).is_none());
    assert!(first.duration(Stage::Complete).is_none());
    assert_eq!(
        observations.counters(),
        Counters { offered: 5, queued: 1, full: 4, disconnected: 0 }
    );
    let accounting = observations.accounting();
    drop(observations);
    assert!(rig.world.setup().expect("receiver disconnect cannot refuse work").is_empty());
    assert_eq!(accounting.counters(), Counters { offered: 6, queued: 1, full: 4, disconnected: 1 });
    assert_eq!(rig.seen.load(Ordering::SeqCst), 6);
}

#[test]
fn protocol_failures_record_partial_stages_and_preserve_first_error_and_cleanup() {
    let cases = [
        ("not JSON", Failure::Envelope),
        (r#"{"id":2,"ok":true}"#, Failure::WrongId),
        (r#"{"id":1,"ok":false,"error":"private refusal"}"#, Failure::RemoteRefusal),
        (r#"{"id":1,"ok":"yes"}"#, Failure::Envelope),
        (r#"{"id":1,"ok":true,"effects":[{}]}"#, Failure::Effects),
    ];
    for (reply, failure) in cases {
        let (mut rig, observations) = Rig::new(move |_, _| Some(reply.into()), WAIT).observe(2);
        let first = rig.world.hello(&config()).expect_err("invalid answer").0;
        let observed = record(&observations);
        assert_eq!(observed.outcome, Outcome::Failed(failure));
        assert_eq!(observed.call, Some(1));
        assert!(observed.duration(Stage::Validate).is_some());
        assert!(observed.duration(Stage::Complete).is_none());
        assert!(observed.duration(Stage::Cleanup).is_some());
        assert!(!format!("{observed:?}").contains("private refusal"));
        assert!(rig.world.setup().expect_err("world stays stopped").0.contains(&first));
        let stopped = record(&observations);
        assert_eq!(stopped.outcome, Outcome::Failed(Failure::Stopped));
        assert_eq!(stopped.call, None);
        assert!(stopped.duration(Stage::Send).is_none());
        assert_eq!(rig.world.stopped(), Some(first.as_str()));
        assert_eq!(rig.seen.load(Ordering::SeqCst), 1);
    }
}

#[test]
fn authoritative_hook_refusals_remain_failures_with_and_without_queue_space() {
    for reject_begin in [true, false] {
        let (mut rig, observations) = Rig::new(good, WAIT)
            .hook(Hook { reject_begin, reject_complete: !reject_begin, ..Hook::default() })
            .observe(1);
        let expected = if reject_begin { "first begin fault" } else { "first complete fault" };
        assert_eq!(rig.world.hello(&config()).expect_err("hook refused").0, expected);
        // Leave the failure in the sole slot, then attempt another call.
        assert!(rig.world.setup().expect_err("stopped").0.contains(expected));
        let observed = record(&observations);
        assert_eq!(
            observed.outcome,
            Outcome::Failed(if reject_begin { Failure::Begin } else { Failure::Complete })
        );
        assert_eq!(observed.duration(Stage::Send).is_none(), reject_begin);
        assert!(observed.duration(Stage::Cleanup).is_some());
        assert_eq!(rig.seen.load(Ordering::SeqCst), usize::from(!reject_begin));
        assert_eq!(observations.counters().full, 1);
    }
}

#[test]
fn send_and_receive_deadlines_are_distinct_observed_failures() {
    let deadline = Duration::from_millis(50);
    let (mut rig, observations) = Rig::new(|_, _| None, deadline).observe(1);
    assert_eq!(
        rig.world.hello(&config()).expect_err("receive timeout").0,
        "hello took longer than 50 ms"
    );
    let receive = record(&observations);
    assert_eq!(receive.outcome, Outcome::Failed(Failure::ReceiveTimeout));
    assert!(receive.duration(Stage::Validate).is_none());
    let (ours, _unread_peer) = UnixStream::pair().expect("pair");
    let (observer, observations) = RpcObserver::channel(1).expect("observer");
    let mut world = LineWorld::over_stream(ours, deadline, deadline)
        .expect("world")
        .with_rpc_observer(observer);
    let mut cfg = config();
    cfg.insert("pad".into(), json!("x".repeat(2 << 20)));
    assert_eq!(world.hello(&cfg).expect_err("send timeout").0, "hello took longer than 50 ms");
    let send = record(&observations);
    assert_eq!(send.outcome, Outcome::Failed(Failure::SendTimeout));
    assert!(send.duration(Stage::Receive).is_none());
    assert!(send.duration(Stage::Cleanup).is_some());
}

#[test]
fn world_result_validation_is_explicitly_outside_rpc_validation() {
    let (mut rig, observations) =
        Rig::new(|_, id| Some(json!({"id": id, "ok": true, "result": 42}).to_string()), WAIT)
            .observe(1);
    rig.world.hello(&config()).expect_err("hello result is not an object");
    assert_eq!(record(&observations).outcome, Outcome::Validated);
    assert!(rig.world.stopped().is_some(), "the existing result check still stops the world");
}

#[test]
fn unwinding_is_reported_without_claiming_abort_or_cleanup_coverage() {
    let (mut rig, observations) =
        Rig::new(good, WAIT).hook(Hook { panic_begin: true, ..Hook::default() }).observe(1);
    assert!(catch_unwind(AssertUnwindSafe(|| rig.world.hello(&config()))).is_err());
    let observed = record(&observations);
    assert_eq!(observed.outcome, Outcome::Unwound);
    assert!(observed.duration(Stage::Begin).is_some());
    assert!(observed.duration(Stage::Cleanup).is_none());
    assert_eq!(rig.seen.load(Ordering::SeqCst), 0);
}

#[test]
fn queue_capacity_is_bounded_before_allocation() {
    assert!(RpcObserver::channel(0).is_err());
    assert!(RpcObserver::channel(4097).is_err());
    assert!(RpcObserver::channel(usize::MAX).is_err());
    assert!(RpcObserver::channel(4096).is_ok());
}
