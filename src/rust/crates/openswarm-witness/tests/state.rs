//! The state machine without sockets: ordering refusals and poison, the pinned `hello`, seal,
//! status, the verdict gate on evidence, barriers and the observer's read verbs.

use std::path::PathBuf;

use openswarm_lifecycle::protocol::{Handle, RecipeDigest, Role};
use openswarm_proto::canonical;
use openswarm_record::format::RecordFormat;
use openswarm_witness::{
    journal::RunJournal,
    proto::{Extent, FrozenHead, Head, Projection, Reply, Request, Stream},
    sha256_hex,
    state::Witness,
    Caller, Evidence, EvidenceFacts, GuestFacts, PinnedConfig, Registration, State, WitnessError,
    WorldFact,
};
use serde_json::{json, Value};

struct Facts(Result<EvidenceFacts, String>);

impl Evidence for Facts {
    fn verify_receipts(&mut self, _: &Registration) -> Result<EvidenceFacts, WitnessError> {
        self.0.clone().map_err(WitnessError::evidence)
    }
}

fn dir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("osw-witness-state-{tag}-{}", std::process::id()));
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

fn guest(role: Role, stopped: bool) -> GuestFacts {
    GuestFacts {
        handle: Handle::from_bytes([if role == Role::LiveWorld { 1 } else { 2 }; 16]),
        recipe: if role == Role::LiveWorld {
            RecipeDigest::from_bytes([1; 32])
        } else {
            RecipeDigest::from_bytes([2; 32])
        },
        role,
        startup_verified: true,
        launches_digest: None,
        ready: true,
        done: stopped,
        survivors: stopped.then_some(0),
        world: Some(WorldFact {
            bundle_sha256: String::new(),
            python: "c".repeat(64),
            sdk_sha256: "b".repeat(64),
        }),
        host_fault: false,
        stop_complete: stopped,
        stop_receipt_sha256: stopped.then(|| format!("sha256:{}", "d".repeat(64))),
    }
}

fn facts(stopped: bool) -> EvidenceFacts {
    EvidenceFacts {
        live: Some(guest(Role::LiveWorld, stopped)),
        replay: Some(guest(Role::ReplayWorld, stopped)),
        receipts: 8,
        host_faults: 0,
    }
}

fn witness(tag: &str, evidence: Result<EvidenceFacts, String>) -> (Witness, PathBuf) {
    let d = dir(tag);
    let j = RunJournal::create(&d, &config()).unwrap();
    (Witness::new(config(), registration(), Box::new(j), Box::new(Facts(evidence))), d)
}

fn input(seq: u64, t: i64) -> Request {
    let v = if seq == 1 {
        json!({"seq": seq, "t": t, "k": "open"})
    } else {
        json!({"seq": seq, "t": t, "k": "act", "agent": "agent-1", "body": {"a": "ping"}})
    };
    Request::Input { seq, input: v, epoch_ms: (seq == 1).then_some(1_700_000_000_000) }
}

fn hello(cfg: &PinnedConfig) -> Request {
    let expanded: Value = serde_json::from_str(&cfg.hello_config_canonical().unwrap()).unwrap();
    let request = json!({"id": 1, "op": "hello", "t": 0, "api": 1, "config": expanded});
    Request::Begin {
        call: 1,
        seq: 0,
        op: "hello".into(),
        request_sha256: sha256_hex(canonical(&request).as_bytes()),
        request,
    }
}

fn event(n: u64, seq: u64) -> Request {
    Request::Event {
        n,
        seq,
        event: json!({"n": n, "seq": seq, "t": 0, "actor": "arena", "kind": "open", "data": {}}),
    }
}

fn refused(r: &Reply) -> &str {
    match r {
        Reply::Refused { why } => why,
        other => panic!("expected refused, got {other:?}"),
    }
}

#[test]
fn a_full_recording_seals_and_the_verdict_waits_for_both_stop_receipts() {
    let (mut w, d) = witness("full", Ok(facts(false)));
    assert!(matches!(w.handle(Caller::World, &hello(&config())), Reply::BeginAck { call: 1, .. }));
    assert!(matches!(
        w.handle(
            Caller::World,
            &Request::Complete {
                call: 1,
                answer_sha256: "e".repeat(64),
                effects_sha256: "f".repeat(64),
                effects: 0
            }
        ),
        Reply::CompleteAck { call: 1, .. }
    ));
    let Reply::InputAck { seq: 1, digest } = w.handle(Caller::World, &input(1, 1000)) else {
        panic!()
    };
    assert!(digest.starts_with("sha256:"));
    assert!(matches!(w.handle(Caller::World, &event(1, 1)), Reply::EventAck(a) if a.n == 1));
    assert!(matches!(w.handle(Caller::World, &input(2, 1002)), Reply::InputAck { seq: 2, .. }));
    let st = w.status();
    assert_eq!((st.state.clone(), st.inputs, st.events, st.calls), (State::Recording, 2, 1, 1));
    assert!(
        matches!(w.handle(Caller::Coordinator, &Request::Verdict {}), Reply::Pending { state } if state == "recording")
    );
    let fin = json!({"state": "closed", "closeReason": "done", "inputs": 2, "events": 1});
    let Reply::Sealed(s) = w
        .handle(Caller::World, &Request::Seal { final_document: fin, close_reason: "done".into() })
    else {
        panic!()
    };
    assert_eq!((s.inputs, s.events, s.calls), (2, 1, 1));
    assert_eq!(w.state(), &State::Sealed);
    // after seal every world verb is refused and poisons
    assert!(refused(&w.handle(Caller::World, &input(3, 1003))).contains("sealed, not recording"));
    assert!(matches!(w.state(), State::Poisoned { .. }));
    assert!(std::fs::read(d.join("final.json")).unwrap().ends_with(b"\n"));
    std::fs::remove_dir_all(&d).unwrap();
}

#[test]
fn out_of_order_counters_are_refused_and_poison_everything_after() {
    for (tag, first, second) in [
        ("seq", input(1, 0), input(3, 1)),
        (
            "call",
            hello(&config()),
            Request::Complete {
                call: 2,
                answer_sha256: "e".repeat(64),
                effects_sha256: "f".repeat(64),
                effects: 0,
            },
        ),
    ] {
        let (mut w, d) = witness(&format!("order-{tag}"), Ok(facts(false)));
        assert!(!matches!(w.handle(Caller::World, &first), Reply::Refused { .. }));
        let why = refused(&w.handle(Caller::World, &second)).to_string();
        assert!(why.contains("out of order"), "{why}");
        assert!(matches!(w.state(), State::Poisoned { .. }), "{:?}", w.state());
        let again = refused(&w.handle(Caller::World, &input(2, 5))).to_string();
        assert!(again.contains("poisoned:"), "{again}");
        // read verbs still answer
        assert!(matches!(w.handle(Caller::Coordinator, &Request::Status {}), Reply::Status(_)));
        assert!(matches!(
            w.handle(Caller::Coordinator, &Request::Verdict {}),
            Reply::Refused { .. }
        ));
        std::fs::remove_dir_all(&d).unwrap();
    }
    // an event out of order
    let (mut w, d) = witness("order-n", Ok(facts(false)));
    w.handle(Caller::World, &input(1, 0));
    assert!(refused(&w.handle(Caller::World, &event(2, 1))).contains("out of order"));
    std::fs::remove_dir_all(&d).unwrap();
}

#[test]
fn hello_must_carry_the_pinned_config_and_only_once() {
    let (mut w, d) = witness("hello", Ok(facts(false)));
    let other =
        PinnedConfig::new("1".repeat(64), json!({"agents": 3, "durationS": 10, "task": "echo"}))
            .unwrap();
    let why = refused(&w.handle(Caller::World, &hello(&other))).to_string();
    assert!(why.contains("differs from the pinned config"), "{why}");
    assert!(matches!(w.state(), State::Poisoned { .. }));
    std::fs::remove_dir_all(&d).unwrap();

    let (mut w, d) = witness("hello2", Ok(facts(false)));
    // a wrong request digest
    let Request::Begin { call, seq, op, request, .. } = hello(&config()) else { panic!() };
    let bad = Request::Begin { call, seq, op, request_sha256: "0".repeat(64), request };
    assert!(refused(&w.handle(Caller::World, &bad)).contains("request_sha256"));
    std::fs::remove_dir_all(&d).unwrap();

    let (mut w, d) = witness("hello3", Ok(facts(false)));
    let Request::Begin { request, .. } = hello(&config()) else { panic!() };
    let not_hello = Request::Begin {
        call: 1,
        seq: 0,
        op: "act".into(),
        request_sha256: sha256_hex(canonical(&request).as_bytes()),
        request,
    };
    assert!(refused(&w.handle(Caller::World, &not_hello)).contains("op differs"));
    std::fs::remove_dir_all(&d).unwrap();
}

#[test]
fn wrong_callers_are_refused_before_any_effect() {
    let (mut w, d) = witness("acl", Ok(facts(false)));
    // the coordinator and observer may not mutate; the world may not read the verdict
    assert!(refused(&w.handle(Caller::Coordinator, &input(1, 0))).contains("may not input"));
    assert!(refused(&w.handle(Caller::Observer, &input(1, 0))).contains("may not input"));
    assert_eq!(w.state(), &State::Recording, "a wrong read-side caller does not poison the record");
    assert!(refused(&w.handle(Caller::World, &Request::Verdict {})).contains("may not verdict"));
    assert_eq!(
        w.state(),
        &State::Recording,
        "a route refusal is transport-level: it never poisons"
    );
    assert_eq!(w.status().inputs, 0);
    // the snapshot answers the read verbs without the state machine
    let snap = w.snapshot();
    assert!(
        matches!(snap.read(&Request::Status {}), Some(Reply::Status(s)) if s.state == State::Recording)
    );
    assert!(matches!(snap.read(&Request::Verdict {}), Some(Reply::Pending { .. })));
    assert!(snap.read(&input(1, 0)).is_none());
    std::fs::remove_dir_all(&d).unwrap();
}

#[test]
fn malformed_record_payloads_are_refused() {
    let (mut w, d) = witness("payload", Ok(facts(false)));
    let bad = Request::Input {
        seq: 1,
        input: json!({"seq": 1, "t": 0, "k": "open", "argv": ["sh"]}),
        epoch_ms: None,
    };
    assert!(refused(&w.handle(Caller::World, &bad)).contains("fields the record does not"));
    std::fs::remove_dir_all(&d).unwrap();
    let (mut w, d) = witness("epoch", Ok(facts(false)));
    w.handle(Caller::World, &input(1, 0));
    let late_epoch = Request::Input {
        seq: 2,
        input: json!({"seq": 2, "t": 1, "k": "act", "agent": "agent-1", "body": {}}),
        epoch_ms: Some(5),
    };
    assert!(refused(&w.handle(Caller::World, &late_epoch)).contains("first input only"));
    std::fs::remove_dir_all(&d).unwrap();
}

fn barrier(w: &Witness, d: &std::path::Path, through_t: i64) -> FrozenHead {
    let inputs = std::fs::read(d.join("inputs.jsonl")).unwrap();
    let events = std::fs::read(d.join("events.jsonl")).unwrap();
    let st = w.status();
    let projection = Projection {
        state: "open".into(),
        seq: st.inputs,
        cursor: st.events,
        now: through_t,
        opened: Some(0),
        next_timer: None,
        final_document: None,
    };
    let materialized_sha256 =
        sha256_hex(canonical(&serde_json::to_value(&projection).unwrap()).as_bytes());
    FrozenHead {
        head: Head {
            schema: "openswarm.replica-head.v1".into(),
            record_format: RecordFormat::current(),
            source_id: "e".repeat(64),
            spec_sha256: "1".repeat(64),
            config_sha256: config().config_sha256(),
            world_sha256: "a".repeat(64),
            through_t,
            inputs: Extent {
                bytes: inputs.len() as u64,
                count: st.inputs,
                sha256: sha256_hex(&inputs),
            },
            events: Extent {
                bytes: events.len() as u64,
                count: st.events,
                sha256: sha256_hex(&events),
            },
            materialized_sha256,
        },
        materialized: projection,
    }
}

#[test]
fn barriers_gate_the_observer_and_never_move_on_reads() {
    let (mut w, d) = witness("barrier", Ok(facts(false)));
    assert!(
        refused(&w.handle(Caller::Observer, &Request::Head {})).contains("no completed barrier")
    );
    w.handle(Caller::World, &input(1, 0));
    w.handle(Caller::World, &event(1, 1));
    let frozen = barrier(&w, &d, 0);
    let Reply::BarrierAck { inputs: 1, events: 1, head_sha256, .. } =
        w.handle(Caller::World, &Request::CheckpointComplete { frozen: Box::new(frozen.clone()) })
    else {
        panic!()
    };
    // the observer may not submit a barrier; head answers the last one; page serves committed bytes
    let later = barrier(&w, &d, 5);
    assert!(refused(
        &w.handle(Caller::Observer, &Request::CheckpointComplete { frozen: Box::new(later) })
    )
    .contains("may not"));
    assert!(
        matches!(w.handle(Caller::Observer, &Request::Head {}), Reply::Head(h) if *h == frozen)
    );
    let watched = w.watch();
    assert!(
        matches!(watched.borrow().read(&Request::Head {}), Some(Reply::Head(h)) if *h == frozen)
    );
    // the events stream pages too
    let Reply::Page { data, next, .. } = w.handle(
        Caller::Observer,
        &Request::Page { stream: Stream::Events, offset: 0, max_bytes: 1 << 20 },
    ) else {
        panic!()
    };
    assert_eq!(data.as_bytes(), std::fs::read(d.join("events.jsonl")).unwrap());
    assert_eq!(next, data.len() as u64);
    let Reply::Page { offset: 0, next, data, head_sha256: h, .. } = w.handle(
        Caller::Observer,
        &Request::Page { stream: Stream::Inputs, offset: 0, max_bytes: 1 << 20 },
    ) else {
        panic!()
    };
    assert_eq!(h, head_sha256);
    assert_eq!(data.as_bytes(), std::fs::read(d.join("inputs.jsonl")).unwrap());
    assert_eq!(next, data.len() as u64);
    // a new input after the barrier is invisible until the next barrier
    w.handle(Caller::World, &input(2, 7));
    let Reply::Page { data, .. } = w.handle(
        Caller::Observer,
        &Request::Page { stream: Stream::Inputs, offset: 0, max_bytes: 1 << 20 },
    ) else {
        panic!()
    };
    assert_eq!(data.lines().count(), 1);
    // a barrier whose declarations do not match the journals is refused
    let mut wrong = barrier(&w, &d, 7);
    wrong.head.inputs.sha256 = "0".repeat(64);
    assert!(refused(
        &w.handle(Caller::World, &Request::CheckpointComplete { frozen: Box::new(wrong) })
    )
    .contains("digest"));
    assert_eq!(w.status().inputs, 2);
    // head is unchanged after the refused barrier (and the Witness is poisoned by it)
    assert!(matches!(w.snapshot().read(&Request::Head {}), Some(Reply::Head(h)) if *h == frozen));
    assert!(matches!(w.state(), State::Poisoned { .. }));
    std::fs::remove_dir_all(&d).unwrap();
}

#[test]
fn call_one_and_seal_require_the_live_guest_ready_in_evidence() {
    // no receipts at all: hello is refused before anything is recorded, and poisons
    let (mut w, d) = witness("ready-none", Err("wrong owner".into()));
    let why = refused(&w.handle(Caller::World, &hello(&config()))).to_string();
    assert!(why.contains("live world not ready in evidence"), "{why}");
    assert!(matches!(w.state(), State::Poisoned { .. }));
    assert_eq!(w.status().calls, 0);
    std::fs::remove_dir_all(&d).unwrap();
    // receipts without the live guest's ready fact
    let mut not_ready = facts(false);
    not_ready.live.as_mut().unwrap().ready = false;
    let (mut w, d) = witness("ready-no", Ok(not_ready));
    assert!(refused(&w.handle(Caller::World, &hello(&config()))).contains("not ready"));
    std::fs::remove_dir_all(&d).unwrap();
    // a retained host fault refuses too
    let mut faulted = facts(false);
    faulted.host_faults = 1;
    let (mut w, d) = witness("ready-fault", Ok(faulted));
    assert!(refused(&w.handle(Caller::World, &hello(&config()))).contains("not ready"));
    std::fs::remove_dir_all(&d).unwrap();
}

#[test]
fn verdict_is_refused_on_evidence_faults_and_stays_pending_until_stops() {
    let (mut w, d) = witness("verdict", Err("wrong owner".into()));
    assert!(matches!(w.handle(Caller::Coordinator, &Request::Verdict {}), Reply::Pending { .. }));
    assert_eq!(w.state(), &State::Recording, "the verdict asked too early changes nothing");
    std::fs::remove_dir_all(&d).unwrap();
}

#[test]
fn event_seq_never_goes_backwards() {
    let (mut w, d) = witness("event-seq", Ok(facts(false)));
    w.handle(Caller::World, &input(1, 0));
    w.handle(Caller::World, &input(2, 1));
    assert!(matches!(w.handle(Caller::World, &event(1, 2)), Reply::EventAck(_)));
    let why = refused(&w.handle(Caller::World, &event(2, 1))).to_string();
    assert!(why.contains("not the event's recorded input"), "{why}");
    assert!(matches!(w.state(), State::Poisoned { .. }));
    assert_eq!(w.status().events, 1, "the backwards event was never fsynced");
    std::fs::remove_dir_all(&d).unwrap();
}

#[test]
fn pending_calls_gate_begin_complete_seal_and_barriers() {
    let (mut w, d) = witness("pending", Ok(facts(false)));
    let c = |call| Request::Complete {
        call,
        answer_sha256: "e".repeat(64),
        effects_sha256: "f".repeat(64),
        effects: 0,
    };
    assert!(refused(&w.handle(Caller::World, &c(1))).contains("no call is pending"));
    std::fs::remove_dir_all(&d).unwrap();
    let (mut w, d) = witness("pending2", Ok(facts(false)));
    w.handle(Caller::World, &hello(&config()));
    let Request::Begin { request, .. } = hello(&config()) else { panic!() };
    let second = Request::Begin {
        call: 2,
        seq: 0,
        op: "act".into(),
        request_sha256: sha256_hex(canonical(&request).as_bytes()),
        request,
    };
    assert!(refused(&w.handle(Caller::World, &second)).contains("already pending"));
    std::fs::remove_dir_all(&d).unwrap();
    let (mut w, d) = witness("pending3", Ok(facts(false)));
    w.handle(Caller::World, &hello(&config()));
    let fin = json!({"state": "closed", "closeReason": "done", "inputs": 0, "events": 0});
    assert!(refused(&w.handle(
        Caller::World,
        &Request::Seal { final_document: fin, close_reason: "done".into() }
    ))
    .contains("pending"));
    std::fs::remove_dir_all(&d).unwrap();
    let (mut w, d) = witness("pending4", Ok(facts(false)));
    w.handle(Caller::World, &hello(&config()));
    let frozen = barrier(&w, &d, 0);
    assert!(refused(
        &w.handle(Caller::World, &Request::CheckpointComplete { frozen: Box::new(frozen) })
    )
    .contains("pending"));
    std::fs::remove_dir_all(&d).unwrap();
    let (mut w, d) = witness("pending5", Ok(facts(false)));
    w.handle(Caller::World, &hello(&config()));
    assert!(matches!(w.handle(Caller::World, &c(1)), Reply::CompleteAck { .. }));
    let Request::Begin { request, request_sha256, .. } = hello(&config()) else { panic!() };
    let again = Request::Begin { call: 2, seq: 0, op: "hello".into(), request_sha256, request };
    assert!(refused(&w.handle(Caller::World, &again)).contains("second hello"));
    std::fs::remove_dir_all(&d).unwrap();
}

#[test]
fn seal_counts_must_match_and_poison_refuses_every_world_verb() {
    let (mut w, d) = witness("seal-count", Ok(facts(false)));
    w.handle(Caller::World, &input(1, 0));
    let fin = json!({"state": "closed", "closeReason": "done", "inputs": 2, "events": 0});
    assert!(refused(&w.handle(
        Caller::World,
        &Request::Seal { final_document: fin, close_reason: "done".into() }
    ))
    .contains("does not count"));
    assert!(matches!(w.state(), State::Poisoned { .. }));
    let fin = json!({"state": "closed", "closeReason": "done", "inputs": 1, "events": 0});
    let frozen = barrier(&w, &d, 0);
    for r in [
        Request::Seal { final_document: fin, close_reason: "done".into() },
        event(1, 1),
        Request::CheckpointComplete { frozen: Box::new(frozen) },
        input(2, 1),
    ] {
        assert!(refused(&w.handle(Caller::World, &r)).contains("poisoned"));
    }
    assert!(!d.join("final.json").exists());
    std::fs::remove_dir_all(&d).unwrap();
}

/// A journal whose input appends fail from a given seq: the Witness must poison, never ack.
struct Failing {
    inner: RunJournal,
    fail_inputs_from: u64,
}

impl openswarm_witness::Journal for Failing {
    fn run_dir(&self) -> &std::path::Path {
        self.inner.run_dir()
    }
    fn append_input(
        &mut self,
        input: &openswarm_proto::Input,
    ) -> Result<openswarm_witness::Ack, WitnessError> {
        if input.seq >= self.fail_inputs_from {
            return Err(WitnessError::Storage(openswarm_record::RecordError::Durability {
                path: "inputs.jsonl".into(),
                op: "fsync",
                source: std::io::Error::other("injected"),
            }));
        }
        self.inner.append_input(input)
    }
    fn append_event(
        &mut self,
        e: &openswarm_proto::Event,
    ) -> Result<openswarm_witness::EventAck, WitnessError> {
        self.inner.append_event(e)
    }
    fn append_transcript(
        &mut self,
        e: &openswarm_witness::TranscriptEntry,
    ) -> Result<(), WitnessError> {
        self.inner.append_transcript(e)
    }
    fn append_barrier(&mut self, h: &FrozenHead) -> Result<(), WitnessError> {
        self.inner.append_barrier(h)
    }
    fn seal(&mut self, f: &Value, r: &str) -> Result<openswarm_witness::Sealed, WitnessError> {
        self.inner.seal(f, r)
    }
    fn publish_verdict(
        &mut self,
        v: &openswarm_witness::Verdict,
        r: &openswarm_record::replay::Verdict,
    ) -> Result<(), WitnessError> {
        self.inner.publish_verdict(v, r)
    }
    fn counts(&self) -> openswarm_witness::Counts {
        self.inner.counts()
    }
    fn committed(&self, i: bool, o: u64, m: usize) -> Result<Vec<u8>, WitnessError> {
        self.inner.committed(i, o, m)
    }
}

#[test]
fn a_failed_fsync_is_a_refusal_that_poisons() {
    let d = dir("fsync");
    let journal =
        Failing { inner: RunJournal::create(&d, &config()).unwrap(), fail_inputs_from: 2 };
    let mut w = Witness::new(
        config(),
        registration(),
        Box::new(journal),
        Box::new(Facts(Ok(facts(false)))),
    );
    assert!(matches!(w.handle(Caller::World, &input(1, 0)), Reply::InputAck { .. }));
    let why = refused(&w.handle(Caller::World, &input(2, 1))).to_string();
    assert!(why.contains("fsync inputs.jsonl"), "{why}");
    assert!(matches!(w.state(), State::Poisoned { .. }));
    assert_eq!(w.status().inputs, 1);
    std::fs::remove_dir_all(&d).unwrap();
}

#[test]
fn an_identical_barrier_is_idempotent_and_a_stale_one_is_out_of_order() {
    let (mut w, d) = witness("barrier-idem", Ok(facts(false)));
    w.handle(Caller::World, &input(1, 0));
    let frozen = barrier(&w, &d, 3);
    let first =
        w.handle(Caller::World, &Request::CheckpointComplete { frozen: Box::new(frozen.clone()) });
    let again = w.handle(Caller::World, &Request::CheckpointComplete { frozen: Box::new(frozen) });
    assert!(matches!(&first, Reply::BarrierAck { .. }));
    assert_eq!(first, again, "the same barrier is acknowledged again without a write");
    let files = std::fs::read_dir(d.join("checkpoints")).unwrap().count();
    assert_eq!(files, 1, "one barrier file");
    assert_eq!(w.state(), &State::Recording);
    // the same time with different content, or an earlier time: out of order and poisoned
    let mut stale = barrier(&w, &d, 3);
    stale.materialized.now = 2;
    stale.head.materialized_sha256 =
        sha256_hex(canonical(&serde_json::to_value(&stale.materialized).unwrap()).as_bytes());
    let why =
        refused(&w.handle(Caller::World, &Request::CheckpointComplete { frozen: Box::new(stale) }))
            .to_string();
    assert!(why.contains("barrier out of order: expected 4, got 3"), "{why}");
    assert!(matches!(w.state(), State::Poisoned { .. }));
    assert_eq!(std::fs::read_dir(d.join("checkpoints")).unwrap().count(), 1);
    std::fs::remove_dir_all(&d).unwrap();
}

#[test]
fn barriers_are_counted_and_budgeted() {
    let d = dir("barrier-cap");
    let journal = RunJournal::create(&d, &config()).unwrap().with_max_barriers(2);
    let before = journal.budget_used();
    let mut w = Witness::new(
        config(),
        registration(),
        Box::new(journal),
        Box::new(Facts(Ok(facts(false)))),
    );
    w.handle(Caller::World, &input(1, 0));
    for t in 1..=2 {
        let frozen = barrier(&w, &d, t);
        assert!(matches!(
            w.handle(Caller::World, &Request::CheckpointComplete { frozen: Box::new(frozen) }),
            Reply::BarrierAck { .. }
        ));
    }
    let third = barrier(&w, &d, 3);
    let why =
        refused(&w.handle(Caller::World, &Request::CheckpointComplete { frozen: Box::new(third) }))
            .to_string();
    assert!(why.contains("more than 2 barriers"), "{why}");
    assert!(matches!(w.state(), State::Poisoned { .. }));
    assert_eq!(std::fs::read_dir(d.join("checkpoints")).unwrap().count(), 2);
    let _ = before;
    assert_eq!(openswarm_witness::journal::MAX_BARRIERS, 1024);
    std::fs::remove_dir_all(&d).unwrap();
}

/// A sealed-ready journal over a record the engine wrote: the replay reads it from `run`.
struct Canned {
    run: PathBuf,
    inputs: u64,
    events: u64,
}

impl Canned {
    /// Record a short echo game into a fresh `run` (canonical lines, as the Witness journals them).
    fn record(tag: &str) -> Canned {
        use openswarm_engine::{event_line, EchoWorld, Engine, Recorder};
        let run = dir(tag);
        let rec = Recorder::new();
        let mut eng = Engine::new(
            &Value::Object(config().engine_config),
            Box::new(EchoWorld::new()),
            rec.sinks(),
        )
        .unwrap();
        eng.open(1_000);
        eng.act(1_500, "agent-1", &json!({"a": "ping", "x": 1}));
        eng.act(4_000, "agent-2", &json!({"a": "ping", "x": 2}));
        eng.close(9_000, "closed by the test");
        let fin = eng.final_state();
        let (inputs, events) = (rec.inputs(), rec.events());
        let text: String =
            inputs.iter().map(|i| canonical(&serde_json::to_value(i).unwrap()) + "\n").collect();
        std::fs::write(run.join("inputs.jsonl"), text).unwrap();
        let text: String = events.iter().map(|e| event_line(e) + "\n").collect();
        std::fs::write(run.join("events.jsonl"), text).unwrap();
        std::fs::write(run.join("final.json"), canonical(&fin) + "\n").unwrap();
        Canned { run, inputs: inputs.len() as u64, events: events.len() as u64 }
    }

    fn seal_request(&self) -> Request {
        Request::Seal {
            final_document: json!({
                "state": "closed", "closeReason": "closed by the test",
                "inputs": self.inputs, "events": self.events,
            }),
            close_reason: "closed by the test".into(),
        }
    }
}

impl openswarm_witness::Journal for Canned {
    fn run_dir(&self) -> &std::path::Path {
        &self.run
    }
    fn append_input(
        &mut self,
        _: &openswarm_proto::Input,
    ) -> Result<openswarm_witness::Ack, WitnessError> {
        Err(WitnessError::refused("input", "canned"))
    }
    fn append_event(
        &mut self,
        _: &openswarm_proto::Event,
    ) -> Result<openswarm_witness::EventAck, WitnessError> {
        Err(WitnessError::refused("event", "canned"))
    }
    fn append_transcript(
        &mut self,
        _: &openswarm_witness::TranscriptEntry,
    ) -> Result<(), WitnessError> {
        Err(WitnessError::refused("complete", "canned"))
    }
    fn append_barrier(&mut self, _: &FrozenHead) -> Result<(), WitnessError> {
        Err(WitnessError::refused("checkpoint_complete", "canned"))
    }
    fn seal(&mut self, _: &Value, _: &str) -> Result<openswarm_witness::Sealed, WitnessError> {
        Ok(openswarm_witness::Sealed {
            inputs: self.inputs,
            events: self.events,
            calls: 0,
            inputs_sha256: format!("sha256:{}", "1".repeat(64)),
            events_sha256: format!("sha256:{}", "2".repeat(64)),
            final_sha256: format!("sha256:{}", "3".repeat(64)),
        })
    }
    fn publish_verdict(
        &mut self,
        _: &openswarm_witness::Verdict,
        _: &openswarm_record::replay::Verdict,
    ) -> Result<(), WitnessError> {
        Err(WitnessError::refused("verdict", "canned"))
    }
    fn counts(&self) -> openswarm_witness::Counts {
        openswarm_witness::Counts {
            inputs: self.inputs,
            events: self.events,
            calls: 0,
            barriers: 0,
        }
    }
    fn committed(&self, _: bool, _: u64, _: usize) -> Result<Vec<u8>, WitnessError> {
        Ok(Vec::new())
    }
}

/// Evidence answering `seq` in order, the last one repeated.
struct Seq(Vec<EvidenceFacts>, usize);

impl Evidence for Seq {
    fn verify_receipts(&mut self, _: &Registration) -> Result<EvidenceFacts, WitnessError> {
        let f = self.0[self.1.min(self.0.len() - 1)].clone();
        self.1 += 1;
        Ok(f)
    }
}

/// `f` with an active (ready, not terminal) replay guest: the replay start's view.
fn replay_active(mut f: EvidenceFacts) -> EvidenceFacts {
    f.replay = Some(guest(Role::ReplayWorld, false));
    f
}

/// A sealed Witness whose evidence shows an active replay guest at the seal and the replay
/// start, then `later` (the verdict's view).
fn sealed_then(journal: Canned, later: EvidenceFacts) -> Witness {
    let seal = journal.seal_request();
    let active = replay_active(later.clone());
    let e = Seq(vec![active.clone(), active, later], 0);
    let mut w = Witness::new(config(), registration(), Box::new(journal), Box::new(e));
    assert!(matches!(w.handle(Caller::World, &seal), Reply::Sealed(_)));
    w
}

/// A sealed Witness over a recorded game with the given evidence.
fn sealed(journal: Canned, evidence: EvidenceFacts) -> Witness {
    let seal = journal.seal_request();
    let mut w =
        Witness::new(config(), registration(), Box::new(journal), Box::new(Facts(Ok(evidence))));
    assert!(matches!(w.handle(Caller::World, &seal), Reply::Sealed(_)));
    w
}

#[test]
fn a_mismatch_whose_replay_json_cannot_be_published_still_fails_with_the_first_mismatch() {
    let journal = Canned::record("mismatch-publish");
    let run = journal.run.clone();
    // the recorded final differs from what a faithful echo replay computes: a final mismatch
    let mut fin: Value =
        serde_json::from_slice(&std::fs::read(run.join("final.json")).unwrap()).unwrap();
    fin["task_final"]["pings"] = json!(99);
    std::fs::write(run.join("final.json"), canonical(&fin) + "\n").unwrap();
    // replay.json is a non-empty directory: the rename of its publication fails
    std::fs::create_dir_all(run.join("replay.json").join("occupied")).unwrap();
    let mut w = sealed(journal, facts(false));
    let e = w.run_replay(Box::new(openswarm_engine::EchoWorld::new())).unwrap_err().to_string();
    assert!(e.contains("rename"), "the storage fault is the error: {e}");
    let State::Failed { why } = w.state().clone() else {
        panic!("a publish failure on mismatch left the Witness {:?}", w.state())
    };
    assert!(why.starts_with("replay does not match the record at final"), "{why}");
    assert!(why.contains("replay.json not published"), "{why}");
    // the snapshot the read verbs answer from carries the same terminal state
    let snap = w.snapshot();
    assert_eq!(snap.status.state, State::Failed { why: why.clone() });
    assert_eq!(refused(&snap.read(&Request::Verdict {}).unwrap()), why);
    assert_eq!(refused(&w.handle(Caller::Coordinator, &Request::Verdict {})), why);
    std::fs::remove_dir_all(&run).unwrap();
}

#[test]
fn a_published_mismatch_fails_with_the_first_mismatch_in_replay_json() {
    let journal = Canned::record("mismatch-published");
    let run = journal.run.clone();
    let mut fin: Value =
        serde_json::from_slice(&std::fs::read(run.join("final.json")).unwrap()).unwrap();
    fin["task_final"]["pings"] = json!(99);
    std::fs::write(run.join("final.json"), canonical(&fin) + "\n").unwrap();
    let mut w = sealed(journal, facts(false));
    assert!(w.run_replay(Box::new(openswarm_engine::EchoWorld::new())).is_err());
    let State::Failed { why } = w.state().clone() else { panic!("{:?}", w.state()) };
    assert!(why.starts_with("replay does not match the record at final"), "{why}");
    let replay: Value =
        serde_json::from_slice(&std::fs::read(run.join("replay.json")).unwrap()).unwrap();
    assert_eq!(replay["firstMismatch"]["what"], "final", "{replay}");
    std::fs::remove_dir_all(&run).unwrap();
}

/// Evidence where the live guest reported `survivors` and its chain is or is not complete.
fn survivors(n: u64, stopped: bool) -> EvidenceFacts {
    let mut f = facts(true);
    let live = f.live.as_mut().unwrap();
    live.survivors = Some(n);
    live.stop_complete = stopped;
    live.stop_receipt_sha256 = stopped.then(|| format!("sha256:{}", "d".repeat(64)));
    f
}

#[test]
fn survivors_on_a_complete_chain_are_terminal_and_an_incomplete_chain_stays_pending() {
    // complete: the live guest's stop receipt is present and it left 2 survivors
    let journal = Canned::record("survivors-terminal");
    let run = journal.run.clone();
    let mut w = sealed_then(journal, survivors(2, true));
    w.run_replay(Box::new(openswarm_engine::EchoWorld::new())).unwrap();
    assert_eq!(w.state(), &State::Replayed { matched: true });
    let why = refused(&w.handle(Caller::Coordinator, &Request::Verdict {})).to_string();
    assert_eq!(why, "survivors 2 for live_world");
    assert_eq!(w.state(), &State::Failed { why: why.clone() });
    assert_eq!(refused(&w.snapshot().read(&Request::Verdict {}).unwrap()), why);
    std::fs::remove_dir_all(&run).unwrap();

    // incomplete: survivors reported but the stop receipt has not arrived: not terminal yet
    let journal = Canned::record("survivors-pending");
    let run = journal.run.clone();
    let mut w = sealed_then(journal, survivors(2, false));
    w.run_replay(Box::new(openswarm_engine::EchoWorld::new())).unwrap();
    assert!(matches!(
        w.handle(Caller::Coordinator, &Request::Verdict {}),
        Reply::Pending { state } if state == "replayed"
    ));
    assert_eq!(w.state(), &State::Replayed { matched: true });
    std::fs::remove_dir_all(&run).unwrap();
}

/// Evidence that answers not-ready (live present, ready receipt not yet published) for its first
/// `not_ready` calls, then `then`; counts every call.
struct Late {
    role: Role,
    not_ready: usize,
    then: Result<EvidenceFacts, String>,
    calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

impl Evidence for Late {
    fn verify_receipts(&mut self, _: &Registration) -> Result<EvidenceFacts, WitnessError> {
        let n = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if n < self.not_ready {
            let mut f = facts(false);
            let g = if self.role == Role::LiveWorld { &mut f.live } else { &mut f.replay };
            g.as_mut().unwrap().ready = false;
            return Ok(f);
        }
        self.then.clone().map_err(WitnessError::evidence)
    }
}

fn late_witness(
    tag: &str,
    not_ready: usize,
    then: Result<EvidenceFacts, String>,
) -> (Witness, PathBuf, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
    let d = dir(tag);
    let j = RunJournal::create(&d, &config()).unwrap();
    let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let e = Late { role: Role::LiveWorld, not_ready, then, calls: calls.clone() };
    (Witness::new(config(), registration(), Box::new(j), Box::new(e)), d, calls)
}

fn polls(c: &std::sync::Arc<std::sync::atomic::AtomicUsize>) -> usize {
    c.load(std::sync::atomic::Ordering::SeqCst)
}

#[test]
fn call_1_waits_for_a_late_ready_receipt_then_proceeds_once() {
    // ready lands after ~300 ms (6 polls of 50 ms)
    let (mut w, d, calls) = late_witness("late-ready", 6, Ok(facts(false)));
    let started = std::time::Instant::now();
    let reply = w.handle(Caller::World, &hello(&config()));
    assert!(!matches!(reply, Reply::Refused { .. }), "{reply:?}");
    assert!(started.elapsed() >= std::time::Duration::from_millis(300));
    assert_eq!(polls(&calls), 7, "six not-ready checks, then the ready one");
    assert_eq!(w.status().calls, 0, "call 1 is begun, not completed");
    std::fs::remove_dir_all(&d).unwrap();
}

#[test]
fn call_1_refuses_after_the_bound_when_ready_never_lands() {
    let (mut w, d, calls) = late_witness("never-ready", usize::MAX, Ok(facts(false)));
    let before = w.status();
    let started = std::time::Instant::now();
    let why = refused(&w.handle(Caller::World, &hello(&config()))).to_string();
    let took = started.elapsed();
    assert!(why.contains("live world not ready in evidence"), "{why}");
    assert!(why.contains("waited"), "{why}");
    assert!(took + std::time::Duration::from_millis(200) >= openswarm_witness::state::READY_WAIT);
    assert!(took < openswarm_witness::DEADLINE, "the wait must leave the reply its deadline");
    assert!(matches!(w.state(), State::Poisoned { .. } | State::Recording), "{:?}", w.state());
    assert!(polls(&calls) > 1);
    let after = w.status();
    assert_eq!(
        (after.inputs, after.events, after.calls),
        (before.inputs, before.events, before.calls),
        "a refused call 1 mutates no journal"
    );
    std::fs::remove_dir_all(&d).unwrap();
}

#[test]
fn call_1_never_waits_without_a_waitable_live_handle() {
    // live handle absent
    let mut absent = facts(false);
    absent.live = None;
    let (mut w, d, calls) = late_witness("absent", 0, Ok(absent));
    let why = refused(&w.handle(Caller::World, &hello(&config()))).to_string();
    assert!(why.ends_with("live world not ready in evidence"), "{why}");
    assert_eq!(polls(&calls), 1, "no re-check");
    std::fs::remove_dir_all(&d).unwrap();
    // a host fault on the live handle
    let mut fault = facts(false);
    let l = fault.live.as_mut().unwrap();
    l.ready = false;
    l.host_fault = true;
    let (mut w, d, calls) = late_witness("fault", 0, Ok(fault));
    refused(&w.handle(Caller::World, &hello(&config())));
    assert_eq!(polls(&calls), 1);
    std::fs::remove_dir_all(&d).unwrap();
    // a terminal live guest that never became ready
    let mut done = facts(true);
    done.live.as_mut().unwrap().ready = false;
    let (mut w, d, calls) = late_witness("terminal", 0, Ok(done));
    refused(&w.handle(Caller::World, &hello(&config())));
    assert_eq!(polls(&calls), 1);
    std::fs::remove_dir_all(&d).unwrap();
    // a ready live guest that is already terminal (done, survivors, or a complete stop)
    for t in 0..3 {
        let mut f = facts(false);
        let l = f.live.as_mut().unwrap();
        match t {
            0 => l.done = true,
            1 => l.survivors = Some(0),
            _ => l.stop_complete = true,
        }
        let (mut w, d, calls) = late_witness(&format!("ready-terminal-{t}"), 0, Ok(f));
        let why = refused(&w.handle(Caller::World, &hello(&config()))).to_string();
        assert!(why.ends_with("live world not ready in evidence"), "{why}");
        assert_eq!(polls(&calls), 1);
        std::fs::remove_dir_all(&d).unwrap();
    }
    // malformed evidence: an immediate refusal
    let (mut w, d, calls) = late_witness("malformed", 0, Err("receipt 3: not strict JSON".into()));
    let why = refused(&w.handle(Caller::World, &hello(&config()))).to_string();
    assert!(why.contains("not strict JSON"), "{why}");
    assert_eq!(polls(&calls), 1);
    std::fs::remove_dir_all(&d).unwrap();
}

#[test]
fn evidence_turning_malformed_mid_wait_is_refused_at_once() {
    let (mut w, d, calls) =
        late_witness("malformed-mid", 3, Err("receipt 9: not strict JSON".into()));
    let started = std::time::Instant::now();
    let why = refused(&w.handle(Caller::World, &hello(&config()))).to_string();
    assert!(why.contains("not strict JSON"), "{why}");
    assert_eq!(polls(&calls), 4, "three waits, then the malformed chain ends it");
    assert!(started.elapsed() < std::time::Duration::from_secs(1));
    std::fs::remove_dir_all(&d).unwrap();
}

/// A sealed Witness whose replay guest's ready receipt is late: `not_ready` replay checks, then
/// `then`. The seal's own live check is the first evidence call (the live guest is ready).
fn sealed_late(
    tag: &str,
    not_ready: usize,
    then: Result<EvidenceFacts, String>,
) -> (Witness, PathBuf, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
    let journal = Canned::record(tag);
    let run = journal.run.clone();
    let seal = journal.seal_request();
    let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    // the seal's live check sees a not-ready replay guest (the live one is ready)
    let e = Late { role: Role::ReplayWorld, not_ready: not_ready + 1, then, calls: calls.clone() };
    let mut w = Witness::new(config(), registration(), Box::new(journal), Box::new(e));
    assert!(matches!(w.handle(Caller::World, &seal), Reply::Sealed(_)));
    assert_eq!(polls(&calls), 1);
    (w, run, calls)
}

#[test]
fn the_replay_waits_for_a_late_ready_receipt_then_runs_once() {
    let (mut w, run, calls) = sealed_late("replay-late", 6, Ok(facts(false)));
    let started = std::time::Instant::now();
    w.run_replay(Box::new(openswarm_engine::EchoWorld::new())).unwrap();
    assert!(started.elapsed() >= std::time::Duration::from_millis(300));
    assert_eq!(w.state(), &State::Replayed { matched: true });
    assert_eq!(polls(&calls), 1 + 7, "the seal, six not-ready checks, then the ready one");
    std::fs::remove_dir_all(&run).unwrap();
}

#[test]
fn the_replay_fails_after_the_bound_when_ready_never_lands() {
    let (mut w, run, _calls) = sealed_late("replay-never", usize::MAX - 1, Ok(facts(false)));
    let started = std::time::Instant::now();
    let e = w.run_replay(Box::new(openswarm_engine::EchoWorld::new())).unwrap_err().to_string();
    let took = started.elapsed();
    assert!(e.contains("the replay guest is not ready (waited"), "{e}");
    assert!(took + std::time::Duration::from_millis(200) >= openswarm_witness::state::READY_WAIT);
    assert!(took < openswarm_witness::DEADLINE);
    assert!(matches!(w.state(), State::Failed { .. }), "{:?}", w.state());
    std::fs::remove_dir_all(&run).unwrap();
}

#[test]
fn the_replay_fails_at_once_on_malformed_evidence_or_an_unwaitable_guest() {
    let (mut w, run, calls) =
        sealed_late("replay-malformed", 3, Err("receipt 9: not strict JSON".into()));
    let e = w.run_replay(Box::new(openswarm_engine::EchoWorld::new())).unwrap_err().to_string();
    assert!(e.contains("not strict JSON"), "{e}");
    assert_eq!(polls(&calls), 1 + 4, "three waits, then the malformed chain ends it");
    assert!(matches!(w.state(), State::Failed { .. }));
    std::fs::remove_dir_all(&run).unwrap();
    // a host fault on the replay guest: today's gate refusal, no polling
    let mut fault = facts(false);
    let r = fault.replay.as_mut().unwrap();
    r.ready = false;
    r.host_fault = true;
    let (mut w, run, calls) = sealed_late("replay-fault", 0, Ok(fault));
    let e = w.run_replay(Box::new(openswarm_engine::EchoWorld::new())).unwrap_err().to_string();
    assert!(e.contains("host fault"), "{e}");
    assert_eq!(polls(&calls), 2, "the seal, then one check");
    std::fs::remove_dir_all(&run).unwrap();
}

/// A world that counts every dispatch (hello is always the first).
struct Counting(openswarm_engine::EchoWorld, std::sync::Arc<std::sync::atomic::AtomicUsize>);

impl openswarm_engine::World for Counting {
    fn hello(
        &mut self,
        config: &serde_json::Map<String, Value>,
    ) -> openswarm_engine::WorldResult<openswarm_engine::WorldInfo> {
        self.1.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.0.hello(config)
    }
    fn act(
        &mut self,
        t: i64,
        agent: &str,
        action: &str,
        body: &serde_json::Map<String, Value>,
    ) -> openswarm_engine::WorldResult<(openswarm_engine::ActOutcome, Vec<openswarm_engine::Effect>)>
    {
        self.1.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.0.act(t, agent, action, body)
    }
    fn view(
        &mut self,
        t: i64,
        agent: &str,
    ) -> openswarm_engine::WorldResult<serde_json::Map<String, Value>> {
        self.1.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.0.view(t, agent)
    }
    fn scores(&mut self) -> openswarm_engine::WorldResult<std::collections::BTreeMap<String, i64>> {
        self.1.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.0.scores()
    }
}

#[test]
fn a_ready_but_terminal_replay_target_is_refused_before_any_dispatch() {
    use openswarm_engine::World as _;
    for t in 0..3 {
        let mut f = facts(false);
        let r = f.replay.as_mut().unwrap();
        match t {
            0 => r.done = true,
            1 => r.survivors = Some(0),
            _ => r.stop_complete = true,
        }
        let journal = Canned::record(&format!("replay-terminal-{t}"));
        let run = journal.run.clone();
        let mut w = sealed(journal, f);
        let dispatched = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let world = Counting(openswarm_engine::EchoWorld::new(), dispatched.clone());
        let e = w.run_replay(Box::new(world)).unwrap_err().to_string();
        assert!(e.contains("the replay guest is already terminal"), "{e}");
        assert_eq!(dispatched.load(std::sync::atomic::Ordering::SeqCst), 0, "no guest dispatch");
        assert!(matches!(w.state(), State::Failed { .. }), "{:?}", w.state());
        std::fs::remove_dir_all(&run).unwrap();
    }
    // the counter does count a dispatch
    let dispatched = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut probe = Counting(openswarm_engine::EchoWorld::new(), dispatched.clone());
    let _ = probe.scores();
    assert_eq!(dispatched.load(std::sync::atomic::Ordering::SeqCst), 1);
    // an absent replay guest: refused at once, nothing dispatched
    let mut f = facts(false);
    f.replay = None;
    let journal = Canned::record("replay-absent");
    let run = journal.run.clone();
    let mut w = sealed(journal, f);
    let dispatched = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let world = Counting(openswarm_engine::EchoWorld::new(), dispatched.clone());
    let started = std::time::Instant::now();
    assert!(w.run_replay(Box::new(world)).is_err());
    assert!(started.elapsed() < std::time::Duration::from_millis(500), "no wait");
    assert_eq!(dispatched.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert!(matches!(w.state(), State::Failed { .. }), "{:?}", w.state());
    std::fs::remove_dir_all(&run).unwrap();
}

fn event_value(n: u64, seq: u64) -> Value {
    json!({"n": n, "seq": seq, "t": 0, "actor": "arena", "kind": "open", "data": {}})
}

/// `events` writes exactly the lines `event` would, in one fsync, and acknowledges the last `n`
/// with the digest of all of them; a batch that would break the order is refused whole.
#[test]
fn events_commit_together_and_match_one_at_a_time() {
    let (mut one, d1) = witness("events-one", Ok(facts(false)));
    let (mut all, d2) = witness("events-all", Ok(facts(false)));
    for w in [&mut one, &mut all] {
        w.handle(Caller::World, &input(1, 0));
        w.handle(Caller::World, &input(2, 1));
    }
    for (n, seq) in [(1, 1), (2, 2), (3, 2)] {
        assert!(
            matches!(one.handle(Caller::World, &event(n, seq)), Reply::EventAck(a) if a.n == n)
        );
    }
    let batch = vec![event_value(1, 1), event_value(2, 2), event_value(3, 2)];
    let Reply::EventsAck(ack) = all.handle(Caller::World, &Request::Events { events: batch })
    else {
        panic!("events refused")
    };
    let a = std::fs::read(d1.join("events.jsonl")).unwrap();
    let b = std::fs::read(d2.join("events.jsonl")).unwrap();
    assert_eq!(a, b, "the same lines either way");
    assert_eq!(ack.n, 3);
    assert_eq!(ack.event_sha256, format!("sha256:{}", sha256_hex(&b)));
    assert_eq!(all.status().events, 3);

    // empty, and backwards inside a batch: refused, nothing written
    let empty = all.handle(Caller::World, &Request::Events { events: Vec::new() });
    assert!(refused(&empty).contains("1 to 1024 events"), "{empty:?}");
    let (mut w, d3) = witness("events-bad", Ok(facts(false)));
    w.handle(Caller::World, &input(1, 0));
    w.handle(Caller::World, &input(2, 1));
    let backwards = vec![event_value(1, 2), event_value(2, 1)];
    let why = refused(&w.handle(Caller::World, &Request::Events { events: backwards })).to_string();
    assert!(why.contains("not the event's recorded input"), "{why}");
    assert_eq!(w.status().events, 0, "no event of a refused batch was written");
    assert!(std::fs::read(d3.join("events.jsonl")).unwrap().is_empty());
    for d in [d1, d2, d3] {
        std::fs::remove_dir_all(&d).unwrap();
    }
}
