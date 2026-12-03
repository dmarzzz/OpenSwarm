//! The input sink gates every input (ADR `src/docs/RUST_RECORDING.md` §6): when the sink says an
//! input is not durable, the engine applies nothing for it, its counters and state are as they
//! were, the reply is never ok, and every later input is refused the same way. The sink here fails
//! on cue, as a failed append, fsync or Witness acknowledgment would.

use std::sync::{Arc, Mutex};

use openswarm_engine::{EchoWorld, Engine, SinkError, Sinks, State};
use openswarm_proto::{Event, Input};
use serde_json::{json, Value};

type Kept<T> = Arc<Mutex<Vec<T>>>;

/// Sinks that keep inputs and events and fail the input whose `seq` is `fail_at` with `why`.
fn sinks(fail_at: u64, why: &'static str) -> (Sinks, Kept<Input>, Kept<Event>) {
    let inputs: Kept<Input> = Arc::default();
    let events: Kept<Event> = Arc::default();
    let (i, e) = (inputs.clone(), events.clone());
    let s = Sinks {
        on_input: Box::new(move |r| {
            if r.seq == fail_at {
                return Err(SinkError::new(why));
            }
            i.lock().unwrap().push(r.clone());
            Ok(())
        }),
        on_event: Box::new(move |r| e.lock().unwrap().extend_from_slice(r)),
    };
    (s, inputs, events)
}

fn engine(fail_at: u64, why: &'static str) -> (Engine, Kept<Input>, Kept<Event>) {
    let (s, i, e) = sinks(fail_at, why);
    // the echo world posts a tick every 5 s of game time: a timer whose events are visible
    let config = json!({"agents": ["agent-1", "agent-2"], "durationS": 60, "seed": 1, "params": {"tickMs": 5000}});
    (Engine::new(&config, Box::new(EchoWorld::new()), s).unwrap(), i, e)
}

fn ping(x: i64) -> Value {
    json!({"a": "ping", "x": x})
}

/// The request id an act arrived under is recorded on its input and nowhere else: the engine
/// ignores it, and an act without one records none.
#[test]
fn an_act_records_the_request_id_it_arrived_under() {
    let (mut eng, inputs, _) = engine(0, "never");
    assert!(eng.open(1000));
    assert_eq!(eng.act_for(1100, "agent-1", &ping(1), Some("agent-1-4"))["ok"], true);
    assert_eq!(eng.act(1200, "agent-2", &ping(2))["ok"], true);
    assert_eq!(eng.act_for(1300, "agent-1", &ping(3), Some(""))["ok"], true);
    let got: Vec<Option<String>> = inputs.lock().unwrap().iter().map(|i| i.req.clone()).collect();
    assert_eq!(got, [None, Some("agent-1-4".into()), None, None]);
}

/// A replay applies each recorded input with its request id, so what it re-records is the record
/// line for line: accepted and refused acts under an id, and a legacy act without one.
#[test]
fn a_replay_re_records_the_request_ids_it_was_given() {
    let (mut eng, inputs, _) = engine(0, "never");
    assert!(eng.open(1000));
    assert_eq!(eng.act_for(1100, "agent-1", &ping(1), Some("agent-1-9"))["ok"], true);
    assert_eq!(eng.act(1200, "agent-2", &ping(2))["ok"], true);
    assert_eq!(eng.act_for(1300, "agent-2", &json!({"a": "nope"}), Some("agent-2-3"))["ok"], false);
    eng.close(1400, "done");
    let recorded = inputs.lock().unwrap().clone();
    let config = json!({"agents": ["agent-1", "agent-2"], "durationS": 60, "seed": 1, "params": {"tickMs": 5000}});
    let rec = openswarm_engine::Recorder::new();
    let mut again = Engine::new(&config, Box::new(EchoWorld::new()), rec.sinks()).unwrap();
    for i in &recorded {
        match i.k.as_str() {
            "open" => {
                again.open(i.t);
            }
            "act" => {
                again.act_for(
                    i.t,
                    i.agent.as_deref().unwrap(),
                    i.body.as_ref().unwrap(),
                    i.req.as_deref(),
                );
            }
            _ => {
                again.close(i.t, i.why.as_deref().unwrap_or("closed"));
            }
        }
    }
    assert_eq!(
        rec.inputs(),
        recorded,
        "the replay's inputs are the record's, request ids included"
    );
    let reqs: Vec<Option<&str>> = recorded.iter().map(|i| i.req.as_deref()).collect();
    assert_eq!(reqs, [None, Some("agent-1-9"), None, Some("agent-2-3"), None]);
}

#[test]
fn a_rejected_act_changes_nothing_and_halts_the_engine() {
    for why in [
        "write inputs.jsonl: no space left",
        "fsync inputs.jsonl: EIO",
        "ack: the Witness did not answer in 50 ms",
    ] {
        let (mut eng, inputs, events) = engine(3, why);
        assert!(eng.open(1000));
        let ok = eng.act(1100, "agent-1", &ping(1));
        assert_eq!(ok["ok"], true, "{ok}");
        let (seq, cursor, n_in, n_ev) =
            (eng.seq(), eng.cursor(), inputs.lock().unwrap().len(), events.lock().unwrap().len());
        assert_eq!((seq, n_in), (2, 2));
        let before = eng.final_state();

        let r = eng.act(1200, "agent-2", &ping(2));
        assert_eq!(r["ok"], false, "{r}");
        assert!(r["error"].as_str().unwrap().contains(why), "{r}");
        assert_eq!(r["cursor"], cursor);
        assert_eq!((eng.seq(), eng.cursor()), (seq, cursor), "counters moved on a rejected input");
        assert_eq!(
            (inputs.lock().unwrap().len(), events.lock().unwrap().len()),
            (n_in, n_ev),
            "the sink saw more"
        );
        assert_eq!(eng.state(), State::Open);
        assert_eq!(eng.halted().map(SinkError::message), Some(why));
        let after = eng.final_state();
        assert_eq!(after["actionsUsed"], before["actionsUsed"]);
        assert_eq!(after["scores"], before["scores"]);

        // halted: the next act, even one the sink would take, and the close are refused; the state
        // stays open
        let r = eng.act(1300, "agent-1", &ping(3));
        assert_eq!(r["ok"], false);
        assert!(r["error"].as_str().unwrap().contains("halted"), "{r}");
        assert!(!eng.close(2000, "operator"));
        assert_eq!(eng.state(), State::Open);
        assert_eq!((eng.seq(), eng.cursor()), (seq, cursor));
        assert_eq!(inputs.lock().unwrap().len(), n_in);
        assert_eq!(eng.final_state()["state"], "open");
    }
}

#[test]
fn a_rejected_open_leaves_the_game_waiting() {
    let (mut eng, inputs, events) = engine(1, "fsync inputs.jsonl: EIO");
    assert!(!eng.open(1000));
    assert_eq!(eng.state(), State::Waiting);
    assert_eq!(eng.opened(), None);
    assert_eq!((eng.seq(), eng.cursor()), (0, 0));
    assert!(inputs.lock().unwrap().is_empty() && events.lock().unwrap().is_empty());
    assert!(eng.halted().is_some());
}

#[test]
fn a_rejected_close_with_a_due_world_timer_fires_the_timer_and_refuses_the_close() {
    // the ticks at 5 s and 10 s are due when the close arrives at 12 s: they are time-derived
    // (replay regenerates them from the next input's time), so they fire; the close itself is
    // not durable and is not applied
    let (mut eng, inputs, events) = engine(2, "fsync inputs.jsonl: EIO");
    assert!(eng.open(1000));
    let n_before = events.lock().unwrap().len();
    assert!(!eng.close(13_000, "operator"));
    let ev = events.lock().unwrap();
    let ticks: Vec<&Event> =
        ev[n_before..].iter().filter(|e| e.t == 5_000 || e.t == 10_000).collect();
    assert_eq!(ticks.len(), 2, "{:?}", ev.iter().map(|e| (e.t, &e.kind)).collect::<Vec<_>>());
    assert!(ticks.iter().all(|e| e.seq == 1));
    assert!(
        ev[n_before..].iter().all(|e| e.kind != "task.post" || e.data["type"] != "close"),
        "a close event"
    );
    drop(ev);
    assert_eq!(eng.state(), State::Open);
    assert_eq!(eng.close_reason(), None);
    assert_eq!((eng.seq(), inputs.lock().unwrap().len()), (1, 1));
    assert!(eng.halted().is_some());
    // halted: time no longer moves anything
    let n = events.lock().unwrap().len();
    eng.advance(20_000);
    assert_eq!(events.lock().unwrap().len(), n);
    assert_eq!(eng.state(), State::Open);
}

#[test]
fn a_rejected_close_leaves_the_game_open() {
    let (mut eng, inputs, _) = engine(2, "ack: wrong digest from the Witness");
    assert!(eng.open(1000));
    assert!(!eng.close(5000, "operator"));
    assert_eq!(eng.state(), State::Open);
    assert_eq!(eng.close_reason(), None);
    assert_eq!(inputs.lock().unwrap().len(), 1);
    assert_eq!(eng.seq(), 1);
}

#[test]
fn timers_due_before_an_act_fire_only_once_the_act_is_durable_and_keep_the_lab_order() {
    // the ticks at 5 s and 10 s fire inside the act at 12 s: their events carry the sequence number
    // before the act (as the lab's engine orders them) and come before the act's, and the act
    // is recorded before any of it
    let (mut eng, inputs, events) = engine(99, "never");
    assert!(eng.open(1000));
    let n_before = events.lock().unwrap().len();
    let r = eng.act(13_000, "agent-1", &ping(1));
    assert_eq!(r["ok"], true, "{r}");
    let ev = events.lock().unwrap();
    let timer_events: Vec<&Event> =
        ev[n_before..].iter().filter(|e| e.t == 5_000 || e.t == 10_000).collect();
    assert_eq!(
        timer_events.len(),
        2,
        "two ticks: {:?}",
        ev.iter().map(|e| (e.t, &e.kind)).collect::<Vec<_>>()
    );
    assert!(
        timer_events.iter().all(|e| e.seq == 1),
        "timer events carry the sequence before the act"
    );
    assert!(ev[n_before..].iter().filter(|e| e.t == 12_000).all(|e| e.seq == 2));
    assert_eq!(inputs.lock().unwrap().last().map(|i| (i.seq, i.t)), Some((2, 13_000)));
    drop(ev);
    // and when that act is not durable, no timer fired either
    let (mut eng, _, events) = engine(2, "fsync inputs.jsonl: EIO");
    assert!(eng.open(1000));
    let n_before = events.lock().unwrap().len();
    let r = eng.act(13_000, "agent-1", &ping(1));
    assert_eq!(r["ok"], false);
    assert_eq!(
        events.lock().unwrap().len(),
        n_before,
        "a timer fired for an input that was not durable"
    );
    assert_eq!(eng.now(), 0);
}

/// A score pass reaches the event sink as one slice, so a durable sink commits it at once; every
/// other event arrives alone, and the order is the record's either way.
#[test]
fn a_score_pass_reaches_the_sink_as_one_slice() {
    let calls: Arc<Mutex<Vec<Vec<Event>>>> = Arc::default();
    let c = calls.clone();
    let sinks = Sinks {
        on_input: Box::new(|_| Ok(())),
        on_event: Box::new(move |es| c.lock().unwrap().push(es.to_vec())),
    };
    let config = json!({"agents": ["agent-1", "agent-2", "agent-3"], "durationS": 60, "seed": 1, "params": {"tickMs": 5000}});
    let mut eng = Engine::new(&config, Box::new(EchoWorld::new()), sinks).unwrap();
    assert!(eng.open(1000));
    assert_eq!(eng.act(1100, "agent-1", &ping(1))["ok"], true);
    let calls = calls.lock().unwrap();
    let opening = calls.iter().find(|es| es.len() > 1).expect("the opening score pass");
    assert_eq!(opening.len(), 3);
    assert!(opening.iter().all(|e| e.kind == "score"));
    for es in calls.iter().filter(|es| es.len() > 1) {
        assert!(es.iter().all(|e| e.kind == "score"), "only score passes are batched: {es:?}");
    }
    let ns: Vec<u64> = calls.iter().flatten().map(|e| e.n).collect();
    assert_eq!(ns, (1..=ns.len() as u64).collect::<Vec<_>>(), "every event once, in order");
}
