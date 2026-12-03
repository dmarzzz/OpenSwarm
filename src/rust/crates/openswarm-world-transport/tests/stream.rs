//! `LineWorld<StreamCarrier>` against an in-process line-protocol world on the other end of a
//! `UnixStream` pair: the same checks and error strings as the process carrier, plus the call
//! hook's order (begin before the line leaves, complete only after the answer passed).

use std::{
    io::{BufRead, BufReader, Write},
    os::unix::net::UnixStream,
    sync::{Arc, Mutex},
    thread,
    time::Duration,
};

use openswarm_engine::{ActOutcome, StateAnswer, World};
use openswarm_world_transport::{CallHook, LineWorld};
use serde_json::{json, Map, Value};

/// Answer every request with `answer(op, id)`; `None` stalls (reads on, never answers).
fn fake(answer: fn(&str, u64) -> Option<String>) -> UnixStream {
    let (ours, theirs) = UnixStream::pair().expect("pair");
    thread::spawn(move || {
        let mut out = theirs.try_clone().expect("clone");
        for line in BufReader::new(theirs).lines() {
            let Ok(line) = line else { return };
            let req: Value = serde_json::from_str(&line).expect("request JSON");
            let (op, id) = (req["op"].as_str().unwrap_or(""), req["id"].as_u64().unwrap_or(0));
            if let Some(a) = answer(op, id) &&
                out.write_all(format!("{a}\n").as_bytes()).is_err()
            {
                return;
            }
        }
    });
    ours
}

fn good(op: &str, id: u64) -> Option<String> {
    let result = match op {
        "hello" => json!({"name": "fake"}),
        _ => Value::Null,
    };
    Some(json!({"id": id, "ok": true, "result": result, "effects": []}).to_string())
}

fn config() -> Map<String, Value> {
    json!({"agents": ["a"], "durationS": 10}).as_object().cloned().unwrap_or_default()
}

fn world(
    answer: fn(&str, u64) -> Option<String>,
) -> LineWorld<openswarm_world_transport::StreamCarrier> {
    LineWorld::over_stream(fake(answer), Duration::from_millis(300), Duration::from_millis(300))
        .expect("stream world")
}

#[test]
fn hello_and_calls_round_trip_over_a_stream() {
    let mut w = world(good);
    assert_eq!(w.hello(&config()).expect("hello").name, "fake");
    assert!(w.setup().expect("setup").is_empty());
    assert!(w.stopped().is_none());
}

#[test]
fn a_stalled_world_times_out_and_stays_stopped() {
    let mut w = world(|op, id| if op == "hello" { good(op, id) } else { None });
    w.hello(&config()).expect("hello");
    let e = w.setup().expect_err("stall");
    assert_eq!(e.0, "setup took longer than 300 ms");
    let e = w.setup().expect_err("stopped");
    assert!(e.0.starts_with("the world program is stopped: "), "{}", e.0);
}

#[test]
fn an_oversize_answer_fails_the_world() {
    let mut w = world(|_, id| Some(format!("{{\"id\":{id},\"pad\":\"{}\"}}", "x".repeat(2 << 20))));
    let e = w.hello(&config()).expect_err("oversize");
    assert!(e.0.starts_with("an answer to hello is over "), "{}", e.0);
}

#[test]
fn a_closed_peer_is_an_exit() {
    let (ours, theirs) = UnixStream::pair().expect("pair");
    drop(theirs);
    let mut w =
        LineWorld::over_stream(ours, Duration::from_millis(300), Duration::from_millis(300))
            .expect("stream world");
    let e = w.hello(&config()).expect_err("closed");
    assert!(
        e.0 == "the world program exited during hello" || e.0 == "the world program is not reading",
        "{}",
        e.0
    );
}

#[derive(Default)]
struct Log(Arc<Mutex<Vec<String>>>, bool);

impl CallHook for Log {
    fn begin(&mut self, call: u64, op: &str, request: &Value) -> Result<(), String> {
        self.0.lock().map_err(|_| "poisoned")?.push(format!("begin {call} {op} {}", request["id"]));
        Ok(())
    }

    fn complete(&mut self, call: u64, _answer: &[u8], effects: &[Value]) -> Result<(), String> {
        self.0.lock().map_err(|_| "poisoned")?.push(format!("complete {call} {}", effects.len()));
        if self.1 {
            Err("refused".into())
        } else {
            Ok(())
        }
    }
}

#[test]
fn the_hook_wraps_every_call_and_its_refusal_fails_the_world() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let mut w = world(good).with_hook(Box::new(Log(log.clone(), false)));
    w.hello(&config()).expect("hello");
    w.setup().expect("setup");
    assert_eq!(
        *log.lock().expect("log"),
        ["begin 1 hello 1", "complete 1 0", "begin 2 setup 2", "complete 2 0"]
    );
    let mut w = world(good).with_hook(Box::new(Log(log, true)));
    assert_eq!(w.hello(&config()).expect_err("refused").0, "refused");
    assert!(w.stopped().is_some());
}

/// The world state record (OpenSwarm #8 A12): `state` answers a snapshot, a skip or nothing; an
/// accepted `act` carries its diff, taken once; a `state` the world raised in completes its hooked
/// call and leaves the world serving, and an answer out of shape still fails it.
#[test]
fn state_answers_and_diffs_are_read_and_a_raised_state_is_soft() {
    fn answers(op: &str, id: u64) -> Option<String> {
        let (ok, result) = match op {
            "hello" => (true, json!({"name": "fake", "actions": {"go": "go"}})),
            "act" => (true, json!({"accepted": true, "out": {}, "diff": {"turn": "o"}})),
            "state" if id == 4 => (false, Value::Null),
            "state" if id == 5 => (true, json!({"skipped": "too-large", "bytes": 300000})),
            "state" if id == 6 => (true, json!({"state": {"turn": "o"}})),
            "state" => (true, json!({"state": "not an object"})),
            _ => (true, Value::Null),
        };
        let mut a = json!({"id": id, "ok": ok, "result": result, "effects": []});
        if !ok {
            a["error"] = "RuntimeError: no state today".into();
        }
        Some(a.to_string())
    }
    let log = Arc::new(Mutex::new(Vec::new()));
    let mut w = world(answers).with_hook(Box::new(Log(log.clone(), false)));
    w.hello(&config()).expect("hello");
    let body = json!({"a": "go"}).as_object().cloned().unwrap_or_default();
    let (outcome, _) = w.act(10, "a", "go", &body).expect("act");
    assert_eq!(outcome, ActOutcome::Accepted(Map::new()), "the diff is not part of the outcome");
    assert_eq!(w.take_diff(), StateAnswer::Value(json!({"turn": "o"})));
    assert_eq!(w.take_diff(), StateAnswer::None, "taken once");
    w.setup().expect("call 3");
    let e = w.state(1024).expect_err("raised");
    assert!(e.0.contains("no state today"), "{}", e.0);
    assert!(w.stopped().is_none(), "a raised state leaves the world serving");
    assert_eq!(
        w.state(1024).expect("skipped"),
        StateAnswer::Skipped { why: "too-large".into(), bytes: Some(300_000) }
    );
    assert_eq!(w.state(1024).expect("state"), StateAnswer::Value(json!({"turn": "o"})));
    let calls = log.lock().expect("log").clone();
    assert!(calls.contains(&"complete 4 0".to_string()), "the raised call completed: {calls:?}");
    assert!(w.state(1024).is_err() && w.stopped().is_some(), "out of shape fails the world");
}

#[test]
fn a_dribbling_reader_cannot_stretch_a_send_past_its_deadline() {
    let (ours, theirs) = UnixStream::pair().expect("pair");
    // the peer reads 64 bytes every millisecond: progress, but far too slow for the request
    let reader = thread::spawn(move || {
        let mut theirs = theirs;
        let mut buf = [0u8; 64];
        let until = std::time::Instant::now() + Duration::from_secs(3);
        while std::time::Instant::now() < until {
            match std::io::Read::read(&mut theirs, &mut buf) {
                Ok(0) | Err(_) => return,
                Ok(_) => thread::sleep(Duration::from_millis(1)),
            }
        }
    });
    let mut w =
        LineWorld::over_stream(ours, Duration::from_millis(300), Duration::from_millis(300))
            .expect("stream world");
    let mut big = config();
    big.insert("pad".into(), Value::String("x".repeat(512 << 10)));
    let start = std::time::Instant::now();
    let e = w.hello(&big).expect_err("too slow");
    let took = start.elapsed();
    assert_eq!(e.0, "hello took longer than 300 ms");
    assert!(took < Duration::from_millis(450), "the send overran its deadline: {took:?}");
    drop(w);
    let _ = reader.join();
}

/// Root's reproducer, as a carrier-level test: a 1 MiB line, a peer reading 4096 bytes every
/// 5 ms, a 50 ms deadline. Before the writer-thread carrier this send returned `Ok` after ~1.7 s.
#[test]
fn a_one_mib_send_to_a_slow_peer_fails_by_its_absolute_deadline() {
    use openswarm_world_transport::{Carrier, CarrierError, StreamCarrier};
    let (ours, mut theirs) = UnixStream::pair().expect("pair");
    let peer = thread::spawn(move || {
        let until = std::time::Instant::now() + Duration::from_secs(3);
        let mut buf = [0u8; 4096];
        let _ = theirs.set_read_timeout(Some(Duration::from_millis(100)));
        while std::time::Instant::now() < until {
            match std::io::Read::read(&mut theirs, &mut buf) {
                Ok(0) | Err(_) => break,
                Ok(_) => thread::sleep(Duration::from_millis(5)),
            }
        }
    });
    let deadline_ms = 50;
    let mut c = StreamCarrier::new(ours, Duration::from_millis(50), Duration::from_millis(50))
        .expect("carrier");
    let start = std::time::Instant::now();
    let r = c.send(vec![b'x'; 1 << 20], start + Duration::from_millis(deadline_ms));
    let took = start.elapsed();
    c.close();
    let _ = peer.join();
    println!("deadline_ms={deadline_ms} elapsed_ms={} result={r:?}", took.as_millis());
    assert_eq!(r, Err(CarrierError::Timeout));
    assert!(took < Duration::from_millis(2 * deadline_ms), "overran: {took:?}");
}
