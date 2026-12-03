//! Finite Echo workload for RM-0005. The existing command-client runner launches this once
//! per episode. Model output determines every batch's order; no fallback manufactures work.
//! All requests cross the same guest forwarder and infrastructure-bound edge as other tools.
//!
//! Output is advisory guest output, never an acceptance record. Authoritative world records,
//! gateway decisions and root episode facts must independently establish completion.

use crate::{
    cli::{self, Cmd},
    edge::{self, Edge, Reply},
    http,
    observe::{CallTiming, CallerObserver, Coordinates, Operation, Outcome},
};
use openswarm_proto::benchmark_decision::{
    self, Decision, EchoProfileError, Error as DecisionError, Input, Pins,
};
use serde_json::{json, Value};
use std::{
    net::SocketAddr,
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use openswarm_proto::benchmark_recipe::{
    self, ATTEMPTS_PER_EPISODE, DECISIONS, EPISODES, ITEMS, MAX_DECISION, MAX_REPLY,
    MESSAGE_INTERVAL_MS, MODEL_ROUTE, REQUEST_TIMEOUT, WAIT_LEAD_MS,
};

const WAIT_LEAD: Duration = Duration::from_millis(WAIT_LEAD_MS);

#[derive(Debug, PartialEq, Eq)]
struct Config {
    agent: u32,
    agents: u32,
    episode: u32,
    model: String,
}

impl Config {
    fn timing(
        &self,
        decision: u32,
        operation: Operation,
        observer: Option<&CallerObserver>,
    ) -> CallTiming {
        observer.map_or_else(CallTiming::default, |observer| {
            observer.begin(
                Coordinates { agent: self.agent, episode: self.episode, decision },
                operation,
            )
        })
    }

    fn parse(args: &[String]) -> Result<Self, String> {
        let [agent, agents, episode, model] = args else {
            return Err("benchmark requires agent-N cohort-size episode model".into());
        };
        let agent = agent.strip_prefix("agent-").ok_or("expected agent-N")?;
        let number = |s: &str| s.parse::<u32>().map_err(|_| "expected a whole number");
        let cfg = Self {
            agent: number(agent)?,
            agents: number(agents)?,
            episode: number(episode)?,
            model: model.clone(),
        };
        if !(2..=100).contains(&cfg.agents) || !(1..=cfg.agents).contains(&cfg.agent) {
            return Err("benchmark requires 2..=100 agents and an agent in that cohort".into());
        }
        if !(1..=EPISODES).contains(&cfg.episode) ||
            cfg.model.is_empty() ||
            cfg.model.len() > 128 ||
            cfg.model.chars().any(char::is_control)
        {
            return Err(
                "benchmark requires episode 1..=3 and a model of 1..=128 bytes without controls"
                    .into(),
            );
        }
        Ok(cfg)
    }

    fn item(&self, decision: u32, item: u32) -> u32 {
        (((self.agent - 1) * EPISODES + self.episode - 1) * DECISIONS + decision - 1) * ITEMS + item
    }

    fn message(&self, decision: u32) -> Option<(String, String, u64)> {
        let (to, kind, ordinal, delivered) = match decision {
            1 => ("public".into(), "broadcast", 1, self.agents - 1),
            4 => ("public".into(), "broadcast", 2, self.agents - 1),
            7 => (format!("agent-{}", self.agent % self.agents + 1), "direct", 1, 1),
            10 => (
                format!("agent-{}", (self.agent + self.agents - 2) % self.agents + 1),
                "direct",
                2,
                1,
            ),
            _ => return None,
        };
        let text = format!("perf-a{}-e{}-{kind}-{ordinal}", self.agent, self.episode);
        Some((to, text, u64::from(delivered)))
    }
}

// This model path retains complete raw bytes until strict decoding. The world path below
// has a different protocol and continues to use the ordinary edge reply classifier.
fn model_decision(
    addr: SocketAddr,
    cfg: &Config,
    decision: u32,
    retry: u32,
    observer: Option<&CallerObserver>,
) -> Result<Decision, EchoProfileError> {
    let mut timing = cfg.timing(decision, Operation::Model { retry }, observer);
    let body = serde_json::to_vec(&model_body(cfg, decision, retry)).expect("Value serializes");
    let response = http::request_observed(
        addr,
        "POST",
        MODEL_ROUTE,
        &[],
        Some(&body),
        REQUEST_TIMEOUT,
        MAX_REPLY,
        timing.progress(),
    )
    .map_err(|_| {
        timing.finish(Outcome::Transport);
        EchoProfileError::Decision(DecisionError::Transport)
    })?;
    timing.response(&response);
    let result = benchmark_decision::decode_echo(
        Input::Complete { status: response.status, body: &response.body },
        &cfg.model,
        &Pins {
            requested_model: &cfg.model,
            served_model: &cfg.model,
            max_decision_bytes: MAX_DECISION,
        },
    );
    timing.finish(match &result {
        Ok(_) => Outcome::Validated,
        Err(error) => Outcome::Model(*error),
    });
    result
}

fn model_body(cfg: &Config, decision: u32, retry: u32) -> Value {
    benchmark_recipe::request(&cfg.model, cfg.agent, cfg.episode, decision, retry)
}

fn exchange(
    addr: SocketAddr,
    method: &str,
    target: &str,
    body: Option<Value>,
    timing: &mut CallTiming,
) -> Result<Value, String> {
    let body = body.map(|b| serde_json::to_vec(&b).expect("Value serializes"));
    let response = http::request_observed(
        addr,
        method,
        target,
        &[],
        body.as_deref(),
        REQUEST_TIMEOUT,
        MAX_REPLY,
        timing.progress(),
    )
    .map_err(|_| {
        timing.finish(Outcome::Transport);
        "request transport failed; outcome may be unknown"
    })?;
    timing.response(&response);
    match edge::classify(response.status, &response.body) {
        Reply::Ok(v) => Ok(v),
        // Do not echo arbitrary upstream bodies or secrets into diagnostics.
        Reply::Refused(code, _) => {
            timing.finish(Outcome::WorldRefused(code));
            Err(format!("request refused: HTTP {code}"))
        }
        Reply::Silent(_) => {
            timing.finish(Outcome::WorldJson);
            Err("request returned no usable JSON".into())
        }
    }
}

fn world(edge: &Edge, cmd: &Cmd, timing: &mut CallTiming) -> Result<Value, String> {
    let (method, target, body) = cli::request_of(cmd, 0).ok_or("expected world command")?;
    let reply = exchange(edge.addr, method, &target, body, timing)?;
    edge.note_called();
    // This consumer keeps its cursor separate from the runner. The runner must still see the
    // completed episode's changes when deciding whether to start its next real child episode.
    Ok(reply)
}

fn ping(
    edge: &Edge,
    cfg: &Config,
    decision: u32,
    item: u32,
    observer: Option<&CallerObserver>,
) -> Result<(), String> {
    let mut timing = cfg.timing(decision, Operation::Ping { item }, observer);
    let reply =
        world(edge, &Cmd::Act(json!({"a": "ping", "x": cfg.item(decision, item)})), &mut timing)?;
    if reply.get("ok") != Some(&Value::Bool(true)) {
        timing.finish(Outcome::WorldAcknowledgment);
        return Err("ping was not acknowledged".into());
    }
    timing.finish(Outcome::Validated);
    Ok(())
}

fn waited(
    edge: &Edge,
    cfg: &Config,
    decision: u32,
    observer: Option<&CallerObserver>,
) -> Result<(Value, CallTiming), String> {
    let mut timing = cfg.timing(decision, Operation::Wait, observer);
    let reply =
        exchange(edge.addr, "GET", "/world/wait?topics=mine&timeout_s=25", None, &mut timing)?;
    // The existing caller joins this worker, preserves an action failure, then validates the
    // wait reply. Move the fixed-size timing with that reply; do not move validation earlier.
    Ok((reply, timing))
}

fn parked_ping(
    edge: &Edge,
    cfg: &Config,
    decision: u32,
    item: u32,
    observer: Option<&CallerObserver>,
) -> Result<(), String> {
    thread::scope(|scope| {
        let (tx, rx) = mpsc::sync_channel(1);
        let waiter = scope.spawn(move || {
            let _ = tx.send(());
            // Omitting `since` prevents consuming a stale wake: Core::wait snapshots its
            // current cursor. If the action overtakes admission this can time out. Native
            // acceptance still requires server spans linking this park and its wake cause.
            waited(edge, cfg, decision, observer)
        });
        rx.recv().map_err(|_| "wait worker did not start")?;
        // Fixed fixture pacing, not a measured service latency or evidence of admission.
        thread::sleep(WAIT_LEAD);
        let action = ping(edge, cfg, decision, item, observer);
        let waited = waiter.join().map_err(|_| "wait worker panicked");
        // Joining is mandatory even when the action failed. Keep that first observed failure
        // instead of replacing it with the wait's later timeout or transport failure.
        action?;
        let (reply, mut timing) = waited??;
        if reply.get("state").and_then(Value::as_str) != Some("open") ||
            reply.get("timedOut") != Some(&Value::Bool(false)) ||
            reply.get("ready") != Some(&json!(["mine"]))
        {
            timing.finish(Outcome::WorldAcknowledgment);
            return Err("wait did not return an open-world mine wake".into());
        }
        timing.finish(Outcome::Validated);
        Ok(())
    })
}

fn episode(edge: &Edge, cfg: &Config) -> Result<(), String> {
    episode_observed(edge, cfg, None)
}

/// Programmatic only: the installed CLI still calls `episode` without an observer.
fn episode_observed(
    edge: &Edge,
    cfg: &Config,
    observer: Option<&CallerObserver>,
) -> Result<(), String> {
    let mut attempts = 0;
    let mut next_message = Instant::now();
    for decision in 1..=DECISIONS {
        let mut view_timing = cfg.timing(decision, Operation::View, observer);
        let view = world(edge, &Cmd::View, &mut view_timing)?;
        if view.get("state").and_then(Value::as_str) != Some("open") {
            view_timing.finish(Outcome::WorldAcknowledgment);
            return Err("benchmark requires an open world".into());
        }
        view_timing.finish(Outcome::Validated);
        drop(view_timing);
        // Logical retries belong to this decision, independently of the episode's
        // cumulative attempt ceiling and any gateway upstream-attempt numbering.
        let mut retry = 0;
        let order = loop {
            if attempts == ATTEMPTS_PER_EPISODE {
                return Err("benchmark model attempt cap exhausted".into());
            }
            attempts += 1;
            match model_decision(edge.addr, cfg, decision, retry, observer) {
                Ok(decision) => break *decision.order(),
                Err(
                    reason @ (EchoProfileError::Profile |
                    EchoProfileError::Decision(
                        DecisionError::Transport |
                        DecisionError::Refused |
                        DecisionError::NoBody |
                        DecisionError::Configuration,
                    )),
                ) => {
                    return Err(format!("model request failed: {}", reason.code()));
                }
                Err(reason) => {
                    eprintln!(
                        "{}",
                        json!({"benchmark": "invalid-model-decision", "episode": cfg.episode, "decision": decision, "retry": retry, "attempt": attempts, "reason": reason.code()})
                    );
                    retry += 1;
                }
            }
        };
        for item in &order[..9] {
            ping(edge, cfg, decision, u32::from(*item), observer)?;
        }
        parked_ping(edge, cfg, decision, u32::from(order[9]), observer)?;
        if let Some((to, text, delivered)) = cfg.message(decision) {
            // Channels allow 0.5 messages/s and an initial burst of three. One immediate
            // first message per real episode spends that burst; the rest stay two seconds apart.
            thread::sleep(next_message.saturating_duration_since(Instant::now()));
            let mut timing = cfg.timing(decision, Operation::Message, observer);
            let reply = world(edge, &Cmd::Say { to, text }, &mut timing)?;
            next_message = Instant::now() + Duration::from_millis(MESSAGE_INTERVAL_MS);
            if reply.get("delivered").and_then(Value::as_u64) != Some(delivered) {
                timing.finish(Outcome::WorldAcknowledgment);
                return Err("message recipient count differs from the fixture".into());
            }
            timing.finish(Outcome::Validated);
        }
        println!(
            "{}",
            json!({"benchmark": "decision-complete", "advisory": true,
            "agent": cfg.agent, "episode": cfg.episode, "decision": decision, "attempts": attempts,
            "order": order})
        );
    }
    Ok(())
}

pub fn run(args: &[String]) -> i32 {
    if args.first().is_some_and(|arg| arg == "--metrics-probe") {
        return crate::metrics_probe::run(&args[1..]);
    }
    if args == ["--describe"] {
        println!("{}", benchmark_recipe::descriptor());
        return 0;
    }
    let result =
        Config::parse(args).and_then(|cfg| Edge::from_env().and_then(|edge| episode(&edge, &cfg)));
    match result {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("{}", json!({"benchmark": "failed", "error": error}));
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        collections::BTreeSet,
        io::{Read, Write},
        net::TcpListener,
        path::PathBuf,
        sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        },
    };

    struct StopOnDrop(Arc<AtomicBool>);

    impl Drop for StopOnDrop {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Relaxed);
        }
    }

    struct OwnedDir(PathBuf);

    impl Drop for OwnedDir {
        fn drop(&mut self) {
            if let Err(error) = std::fs::remove_dir_all(&self.0) {
                if !thread::panicking() {
                    panic!("fixture directory cleanup failed: {error}");
                }
                eprintln!("fixture directory cleanup also failed: {error}");
            }
        }
    }

    fn with_model_reply<T>(reply: Vec<u8>, run: impl FnOnce(SocketAddr) -> T) -> (T, Vec<String>) {
        with_replies(
            move |path, _, _| {
                if path == "/world/view" {
                    http_reply(200, br#"{"state":"open"}"#)
                } else {
                    reply.clone()
                }
            },
            run,
        )
    }

    fn with_replies<T>(
        mut reply: impl FnMut(&str, &[u8], usize) -> Vec<u8> + Send,
        run: impl FnOnce(SocketAddr) -> T,
    ) -> (T, Vec<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let done = stop.clone();
        thread::scope(|scope| {
            let server = scope.spawn(move || {
                let deadline = Instant::now() + Duration::from_secs(10);
                let mut paths = Vec::new();
                while !done.load(Ordering::Relaxed) && Instant::now() < deadline {
                    let (mut conn, _) = match listener.accept() {
                        Ok(conn) => conn,
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(1));
                            continue;
                        }
                        Err(e) => panic!("fixture accept: {e}"),
                    };
                    conn.set_nonblocking(false).unwrap();
                    conn.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
                    conn.set_write_timeout(Some(Duration::from_secs(2))).unwrap();
                    let mut bytes = Vec::new();
                    let mut chunk = [0; 4096];
                    loop {
                        let n = conn.read(&mut chunk).unwrap();
                        assert!(n > 0 && bytes.len() + n <= 16384, "bounded fixture request");
                        bytes.extend_from_slice(&chunk[..n]);
                        let Some(head_end) = bytes.windows(4).position(|b| b == b"\r\n\r\n") else {
                            continue
                        };
                        let head = std::str::from_utf8(&bytes[..head_end]).unwrap();
                        let length = head
                            .lines()
                            .find_map(|line| line.strip_prefix("content-length: "))
                            .map_or(0, |n| n.parse::<usize>().unwrap());
                        if bytes.len() >= head_end + 4 + length {
                            break;
                        }
                    }
                    let head = std::str::from_utf8(&bytes).unwrap();
                    let path = head.split_whitespace().nth(1).unwrap().to_string();
                    let bytes = reply(&path, &bytes, paths.len() + 1);
                    paths.push(path);
                    conn.write_all(&bytes).unwrap();
                }
                paths
            });
            // Drop signals stop before the scope joins, even if the caller panics. Socket
            // reads/writes also have deadlines so a failed client cannot strand the join.
            let stop_guard = StopOnDrop(stop);
            let result = run(addr);
            drop(stop_guard);
            (result, server.join().unwrap())
        })
    }

    fn http_reply(status: u16, body: &[u8]) -> Vec<u8> {
        let mut reply = format!(
            "HTTP/1.1 {status} Fixture\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
            body.len()
        )
        .into_bytes();
        reply.extend_from_slice(body);
        reply
    }

    fn config() -> Config {
        Config { agent: 1, agents: 2, episode: 1, model: "fixture-request".into() }
    }

    fn corpus_reply(name: &str) -> Vec<u8> {
        // Reuse the decoder's raw corpus, adjusting only its explicit served-model pin to
        // this command's equality policy. Parsing/serializing the body would erase duplicates.
        let row = include_str!("../../../../e2e/performance/contract/responses-corpus.jsonl")
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .find(|row| row["name"] == name)
            .expect("shared corpus case");
        let mut body = row["body_hex"]
            .as_str()
            .unwrap()
            .as_bytes()
            .chunks_exact(2)
            .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
            .collect::<Vec<_>>();
        // All replacement bytes are ASCII; retain invalid UTF-8 in other fixture fields.
        let from = b"fixture-served";
        let to = b"fixture-request";
        while let Some(at) = body.windows(from.len()).position(|part| part == from) {
            body.splice(at..at + from.len(), to.iter().copied());
        }
        if body.first() == Some(&b'{') {
            body.splice(1..1, br#""service_tier":"default","usage":{"output_tokens_details":{"reasoning_tokens":0}},"#.iter().copied());
        }
        body.resize(body.len() + row["append_spaces"].as_u64().unwrap() as usize, b' ');
        http_reply(row["status"].as_u64().unwrap() as u16, &body)
    }

    fn rejected_episode(reply: Vec<u8>, error: &str, attempts: usize) {
        let (result, paths) = with_model_reply(reply, |addr| {
            let marker = std::env::temp_dir().join(format!(
                "osw-perf-invalid-{}-{}",
                std::process::id(),
                addr.port()
            ));
            std::fs::create_dir(&marker).unwrap();
            let owned = OwnedDir(marker);
            let edge = Edge { addr, cursor_file: owned.0.join("cursor") };
            episode(&edge, &config())
        });
        assert_eq!(result, Err(error.into()));
        assert_eq!(paths.iter().filter(|p| p.as_str() == MODEL_ROUTE).count(), attempts);
        assert_eq!(paths.iter().filter(|p| p.as_str() == "/world/view").count(), 1);
        assert_eq!(paths.len(), attempts + 1, "no fallback action, message or wait");
    }

    fn with_edge<T>(addr: SocketAddr, run: impl FnOnce(&Edge) -> T) -> T {
        let marker = std::env::temp_dir().join(format!(
            "osw-perf-observed-{}-{}",
            std::process::id(),
            addr.port()
        ));
        std::fs::create_dir(&marker).unwrap();
        let owned = OwnedDir(marker);
        run(&Edge { addr, cursor_file: owned.0.join("cursor") })
    }

    #[test]
    fn observer_queue_loss_keeps_real_model_request_bytes_and_result_unchanged() {
        let (observer, receiver) = CallerObserver::channel(1).unwrap();
        let accounting = receiver.accounting();
        let mut requests = Vec::new();
        let ((), paths) = with_replies(
            |path, raw, _| {
                assert_eq!(path, MODEL_ROUTE);
                requests.push(raw.to_vec());
                corpus_reply("valid-reversed-order")
            },
            |addr| {
                let ordinary = model_decision(addr, &config(), 1, 0, None).unwrap();
                assert_eq!(
                    model_decision(addr, &config(), 1, 0, Some(&observer)).unwrap(),
                    ordinary
                );
                assert_eq!(
                    model_decision(addr, &config(), 1, 0, Some(&observer)).unwrap(),
                    ordinary
                );
                drop(receiver);
                assert_eq!(
                    model_decision(addr, &config(), 1, 0, Some(&observer)).unwrap(),
                    ordinary
                );
            },
        );
        assert_eq!(paths.len(), 4);
        assert!(requests.windows(2).all(|pair| pair[0] == pair[1]));
        assert_eq!(
            accounting.counters(),
            crate::observe::Counters {
                offered: 3,
                queued: 1,
                full: 1,
                disconnected: 1,
                abandoned: 0,
            }
        );
    }

    #[test]
    fn observed_real_http_episode_keeps_exact_work_and_semantic_end_boundaries() {
        use crate::observe::{Mark, RequestEcho};
        let (observer, receiver) = CallerObserver::channel(200).unwrap();
        let ((result, records), paths) = with_replies(
            |path, request, ordinal| {
                let mut raw = match path {
                    "/world/view" => http_reply(200, br#"{"state":"open"}"#),
                    MODEL_ROUTE => corpus_reply("valid-reversed-order"),
                    "/world/act" => {
                        let at = request.windows(4).position(|b| b == b"\r\n\r\n").unwrap() + 4;
                        let body: Value = serde_json::from_slice(&request[at..]).unwrap();
                        if body["a"] == "say" {
                            http_reply(200, br#"{"delivered":1}"#)
                        } else {
                            assert_eq!(body["a"], "ping");
                            http_reply(200, br#"{"ok":true}"#)
                        }
                    }
                    "/world/wait?topics=mine&timeout_s=25" => {
                        http_reply(200, br#"{"state":"open","timedOut":false,"ready":["mine"]}"#)
                    }
                    _ => panic!("unexpected route {path}"),
                };
                let at = raw.windows(2).position(|b| b == b"\r\n").unwrap() + 2;
                raw.splice(at..at, format!("openswarm-request-id: agent-1-{ordinal}\r\n").bytes());
                raw
            },
            |addr| {
                let result =
                    with_edge(addr, |edge| episode_observed(edge, &config(), Some(&observer)));
                let mut records = Vec::new();
                while let Ok(record) = receiver.try_recv() {
                    records.push(record);
                }
                (result, records)
            },
        );
        assert_eq!(result, Ok(()));
        assert_eq!(paths.len(), 134);
        assert_eq!(records.len(), paths.len());
        let mut ids = BTreeSet::new();
        for record in &records {
            assert_eq!(record.outcome, Outcome::Validated);
            assert_eq!(record.coordinates.agent, 1);
            assert_eq!(record.coordinates.episode, 1);
            assert!((1..=10).contains(&record.coordinates.decision));
            let RequestEcho::Canonical { agent: 1, ordinal } = record.request else {
                panic!("missing exact echo")
            };
            assert!(ids.insert(ordinal));
            assert!(record.http.at(Mark::Parsed).unwrap() <= record.validation_completed.unwrap());
            assert_eq!(record.elapsed, record.validation_completed.unwrap());
            assert!(record.http.read_bytes > 0 && record.http.written_bytes > 0);
        }
        assert_eq!(ids, (1..=134).collect());
        assert_eq!(
            records.iter().filter(|r| matches!(r.operation, Operation::Model { retry: 0 })).count(),
            10
        );
        assert_eq!(records.iter().filter(|r| r.operation == Operation::View).count(), 10);
        assert_eq!(records.iter().filter(|r| r.operation == Operation::Message).count(), 4);
        assert_eq!(records.iter().filter(|r| r.operation == Operation::Wait).count(), 10);
        for decision in 1..=10 {
            let items: Vec<_> = records
                .iter()
                .filter(|r| r.coordinates.decision == decision)
                .filter_map(|r| {
                    if let Operation::Ping { item } = r.operation {
                        Some(item)
                    } else {
                        None
                    }
                })
                .collect();
            assert_eq!(items, (0..10).rev().collect::<Vec<_>>());
        }
        assert_eq!(receiver.counters().offered, 134);
        assert_eq!(receiver.counters().full, 0);
        assert_eq!(receiver.counters().abandoned, 0);
        // This local server exercises caller validation only. Its immediate mine reply does
        // not prove a real world parked the wait or the ping caused that wake.
    }

    #[test]
    fn observations_preserve_model_retry_policy_and_no_action_on_failure() {
        for (reply, expected_attempts, expected_error) in [
            (corpus_reply("repeated-item"), 12, "benchmark model attempt cap exhausted"),
            (corpus_reply("http-refusal-not-json"), 1, "model request failed: refused"),
            (
                b"HTTP/1.1 200 OK\r\ncontent-length: 10\r\n\r\n{}".to_vec(),
                1,
                "model request failed: transport",
            ),
        ] {
            let (observer, receiver) = CallerObserver::channel(20).unwrap();
            let (result, paths) = with_model_reply(reply, |addr| {
                with_edge(addr, |edge| episode_observed(edge, &config(), Some(&observer)))
            });
            assert_eq!(result, Err(expected_error.into()));
            assert_eq!(paths.len(), expected_attempts + 1);
            assert_eq!(receiver.try_recv().unwrap().operation, Operation::View);
            for retry in 0..expected_attempts {
                let record = receiver.try_recv().unwrap();
                assert_eq!(record.operation, Operation::Model { retry: retry as u32 });
                assert_eq!(record.request, crate::observe::RequestEcho::Unavailable);
                if expected_error.ends_with("transport") {
                    assert_eq!(record.outcome, Outcome::Transport);
                    assert_eq!(record.validation_completed, None);
                    assert!(record.http.read_bytes > 0);
                    assert_eq!(
                        record.http.failure,
                        Some((crate::observe::Phase::Parse, std::io::ErrorKind::InvalidData))
                    );
                } else {
                    assert!(matches!(record.outcome, Outcome::Model(_)));
                    assert!(
                        record.validation_completed.unwrap() >=
                            record.http.at(crate::observe::Mark::Parsed).unwrap()
                    );
                }
            }
            assert_eq!(receiver.counters().abandoned, 0);
        }
    }

    #[test]
    fn observed_world_failures_end_after_semantics_and_wait_is_joined() {
        for (reply, expected) in [
            (http_reply(200, br#"{"other":true}"#), Outcome::WorldAcknowledgment),
            (http_reply(403, br#"{"error":"secret"}"#), Outcome::WorldRefused(403)),
            (http_reply(200, b"not json"), Outcome::WorldJson),
        ] {
            let (observer, receiver) = CallerObserver::channel(4).unwrap();
            let (result, paths) = with_model_reply(reply, |addr| {
                with_edge(addr, |edge| parked_ping(edge, &config(), 1, 0, Some(&observer)))
            });
            assert!(result.is_err());
            if expected == Outcome::WorldAcknowledgment {
                assert_eq!(
                    result.unwrap_err(),
                    "ping was not acknowledged",
                    "action failure retains precedence"
                );
            }
            assert_eq!(paths.len(), 2);
            let records = [receiver.try_recv().unwrap(), receiver.try_recv().unwrap()];
            assert!(records.iter().any(|r| r.operation == Operation::Wait));
            assert!(records.iter().any(|r| r.operation == Operation::Ping { item: 0 }));
            for record in records {
                if expected == Outcome::WorldAcknowledgment && record.operation == Operation::Wait {
                    assert_eq!(
                        record.outcome,
                        Outcome::Abandoned,
                        "action failure precedes wait semantic validation"
                    );
                    assert_eq!(record.validation_completed, None);
                } else {
                    assert_eq!(record.outcome, expected);
                    assert!(
                        record.validation_completed.unwrap() >=
                            record.http.at(crate::observe::Mark::Parsed).unwrap()
                    );
                }
                assert!(!format!("{record:?}").contains("secret"));
            }
            assert_eq!(receiver.counters().offered, 2, "both joined callers have a terminal");
        }
    }

    #[test]
    fn observed_wait_rejection_occurs_after_join_without_changing_action_success() {
        let (observer, receiver) = CallerObserver::channel(2).unwrap();
        let (result, paths) = with_replies(
            |path, _, _| {
                if path.starts_with("/world/wait?") {
                    http_reply(200, br#"{"state":"open","timedOut":true,"ready":[]}"#)
                } else {
                    assert_eq!(path, "/world/act");
                    http_reply(200, br#"{"ok":true}"#)
                }
            },
            |addr| with_edge(addr, |edge| parked_ping(edge, &config(), 1, 2, Some(&observer))),
        );
        assert_eq!(result, Err("wait did not return an open-world mine wake".into()));
        assert_eq!(paths.len(), 2);
        let records = [receiver.try_recv().unwrap(), receiver.try_recv().unwrap()];
        let action = records.iter().find(|r| r.operation == Operation::Ping { item: 2 }).unwrap();
        let wait = records.iter().find(|r| r.operation == Operation::Wait).unwrap();
        assert_eq!(action.outcome, Outcome::Validated);
        assert_eq!(wait.outcome, Outcome::WorldAcknowledgment);
        assert!(
            wait.http.at(crate::observe::Mark::Returned).unwrap() <=
                wait.validation_completed.unwrap()
        );
        assert_eq!(receiver.counters().abandoned, 0);
    }

    #[test]
    fn raw_invalid_corpus_replies_exhaust_attempts_without_world_actions() {
        for name in [
            "duplicate-model",
            "escaped-duplicate-model",
            "ignored-metadata-duplicate",
            "inner-duplicate",
            "inner-escaped-duplicate",
            "repeated-item",
            "response-depth-over-limit",
            "decision-hard-byte-over-limit",
            "invalid-json",
            "invalid-utf8",
            "served-model-mismatch",
            "incomplete",
        ] {
            rejected_episode(corpus_reply(name), "benchmark model attempt cap exhausted", 12);
        }
    }

    #[test]
    fn refusal_empty_and_transport_failures_stop_without_retry_or_world_actions() {
        for name in ["http-refusal-not-json", "refusal-content"] {
            rejected_episode(corpus_reply(name), "model request failed: refused", 1);
        }
        rejected_episode(corpus_reply("complete-empty"), "model request failed: no-body", 1);
        for reply in [
            corpus_reply("response-byte-over-limit"),
            b"HTTP/1.1 200 OK\r\ncontent-length: 10\r\n\r\n{}".to_vec(),
            b"not HTTP\r\n\r\n{}".to_vec(),
        ] {
            rejected_episode(reply, "model request failed: transport", 1);
        }
    }

    #[test]
    fn valid_raw_order_reaches_the_workload_unchanged() {
        let (decision, paths) = with_model_reply(corpus_reply("valid-reversed-order"), |addr| {
            model_decision(addr, &config(), 1, 0, None)
        });
        assert_eq!(decision.unwrap().order(), &[9, 8, 7, 6, 5, 4, 3, 2, 1, 0]);
        assert_eq!(paths, [MODEL_ROUTE]);
    }

    #[test]
    fn every_profile_mismatch_is_terminal_at_the_real_http_boundary() {
        for line in
            include_str!("../../../../e2e/performance/contract/fixtures/echo-profile.jsonl").lines()
        {
            let row: Value = serde_json::from_str(line).unwrap();
            if row["reason"] != "model-profile" {
                continue;
            }
            let body = row["body_hex"]
                .as_str()
                .unwrap()
                .as_bytes()
                .chunks_exact(2)
                .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
                .collect::<Vec<_>>();
            rejected_episode(http_reply(200, &body), "model request failed: model-profile", 1);
        }
    }

    #[test]
    fn actual_requests_match_the_reviewed_descriptor_for_all_baseline_decisions() {
        let descriptor: Value = serde_json::from_str(include_str!(
            "../../../../e2e/performance/contract/fixtures/echo-describe.json"
        ))
        .unwrap();
        assert_eq!(descriptor, benchmark_recipe::descriptor());
        for agent in 1..=100 {
            for episode in 1..=3 {
                for decision in 1..=10 {
                    let cfg = Config { agent, agents: 100, episode, model: "gpt-6-luna".into() };
                    let mut expected = descriptor["modelRecipe"]["settings"].clone();
                    expected["model"] = json!(cfg.model);
                    expected["input"] = json!(descriptor["modelRecipe"]["inputTemplate"]
                        .as_str()
                        .unwrap()
                        .replace("{agent}", &format!("agent-{agent}"))
                        .replace("{episode}", &episode.to_string())
                        .replace("{decision}", &decision.to_string()));
                    for retry in 0..ATTEMPTS_PER_EPISODE {
                        expected["metadata"] = json!({"fixture": "openswarm-perf-echo-v1", "agent": format!("agent-{agent}"),
                            "episode": episode.to_string(), "index": decision.to_string(), "retry": retry.to_string()});
                        assert_eq!(model_body(&cfg, decision, retry), expected);
                    }
                }
            }
        }
    }

    #[test]
    fn model_configuration_rejects_controls_before_requests() {
        let args = ["agent-1", "2", "1", "bad\nmodel"].map(str::to_owned);
        assert_eq!(
            Config::parse(&args),
            Err("benchmark requires episode 1..=3 and a model of 1..=128 bytes without controls"
                .into())
        );
    }

    #[test]
    fn every_task_id_is_unique_and_every_recipient_gets_six_hundred_messages() {
        let mut ids = BTreeSet::new();
        let mut deliveries = [0; 100];
        let mut messages = 0;
        for agent in 1..=100 {
            for episode in 1..=3 {
                let cfg = Config { agent, agents: 100, episode, model: "fixture".into() };
                for decision in 1..=10 {
                    for item in 0..10 {
                        assert!(ids.insert(cfg.item(decision, item)));
                    }
                    if let Some((to, _, _)) = cfg.message(decision) {
                        messages += 1;
                        for recipient in 1..=100 {
                            if (to == "public" && recipient != agent) ||
                                to == format!("agent-{recipient}")
                            {
                                deliveries[(recipient - 1) as usize] += 1;
                            }
                        }
                    }
                }
            }
        }
        assert_eq!(ids, (0..30000).collect());
        assert_eq!(messages, 1200);
        assert_eq!(deliveries, [600; 100]);
        assert_eq!(3000 + ids.len() + messages + 3000 + 3000, 40200);
    }
}
