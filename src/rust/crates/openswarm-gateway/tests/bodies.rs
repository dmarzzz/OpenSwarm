//! `bodies.jsonl` against a local fake upstream: one line per settled call with the exact bodies,
//! joined to `calls.jsonl` and `spend.jsonl` by `call` and `t`; the per-side caps and their flags
//! for JSON and SSE; a failed call's line; no file with the flag off; the key never in it; its
//! bound stopping only the recording; a torn tail cut at reopen; the native public copy byte for
//! byte the private file, empty with the flag off.

mod common;

use std::time::Duration;

use bytes::Bytes;
use common::*;
use hyper::StatusCode;
use openswarm_gateway::bodies::{BODIES, MAX_SIDE};
use serde_json::{json, Value};

fn openai_config(up: &str, extra: &str) -> String {
    format!(
        r#"{{"mode":"openai","key_file":"KEYFILE","upstream":"{up}","models":["gpt-5"],
            "agent":{{"max_output_tokens":1000}},"drain_s":10,"timeout_s":10,"record_bodies":true{extra}}}"#
    )
}

/// Wait (bounded) until `bodies.jsonl` holds `n` lines, flushed, and return them.
async fn bodies(env: &Env, n: usize) -> Vec<Value> {
    let path = env.dir.join(BODIES);
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            env.gw.ledger().flush_bodies().await;
            let bytes = std::fs::read(&path).unwrap();
            // A live append can expose a partial line, including a partial UTF-8 code point.
            // The newline marks a complete record; validate its text and JSON only then.
            if bytes.ends_with(b"\n") {
                let text = std::str::from_utf8(&bytes).unwrap();
                if text.lines().count() >= n {
                    return text
                        .lines()
                        .map(|l| serde_json::from_str(l).unwrap())
                        .collect::<Vec<Value>>();
                }
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the bodies lines within 20 s")
}

fn json_reply() -> Behaviour {
    Behaviour::Reply {
        status: 200,
        content_type: "application/json",
        chunks: vec![
            "{\n  \"id\": \"r1\", \"output\": [{\"type\": \"message\", \"content\": \"the reply\"}],\n".into(),
            "  \"usage\": {\"input_tokens\": 10, \"output_tokens\": 3}\n}".into(),
        ],
    }
}

#[tokio::test]
async fn a_json_call_records_both_bodies_joined_to_its_call() {
    let up = upstream(json_reply()).await;
    let mut env = gateway(&openai_config(&up.url, "")).await;
    let req = json!({"model": "gpt-5", "input": "the prompt"});
    let (st, _) = env
        .call("POST", "/v1/responses", &env.tagged_as("local/agent-1", "req-a"), req.to_string())
        .await;
    assert_eq!(st, StatusCode::OK);
    let s = env.next_booked().await;
    let lines = bodies(&env, 1).await;
    assert_eq!(lines.len(), 1);
    let b = &lines[0];
    let sent = up.seen.lock().unwrap()[0].body.clone();
    assert_eq!(
        b["requestBody"], sent,
        "the body exactly as sent upstream, after the policy rewrite"
    );
    assert_eq!(b["requestBody"]["input"], "the prompt");
    assert_eq!(
        b["responseBody"],
        json!({"id": "r1", "output": [{"type": "message", "content": "the reply"}],
            "usage": {"input_tokens": 10, "output_tokens": 3}})
    );
    assert_eq!(
        (b["call"].as_u64(), b["t"].as_i64(), b["status"].as_u64()),
        (s.call, Some(s.at_ms), Some(200)),
        "joined to spend.jsonl by call and admission time"
    );
    let d = &env.calls_lines()[0];
    assert_eq!((d["call"].as_u64(), d["at_ms"].as_i64()), (b["call"].as_u64(), b["t"].as_i64()));
    assert_eq!(
        (b["agent"].as_str(), b["request"].as_str(), b["model"].as_str(), b["route"].as_str()),
        (Some("local/agent-1"), Some("req-a"), Some("gpt-5"), Some("/v1/responses"))
    );
    assert_eq!(b["truncated"], json!({"request": false, "response": false}));
    let text = std::fs::read_to_string(env.dir.join(BODIES)).unwrap();
    assert!(!text.contains(KEY), "the key is never recorded");
    assert!(
        !text.contains("dummy-guest-key") && !text.contains("x-openswarm"),
        "no header is recorded"
    );
    env.gw.shutdown().await.expect("the run seals with bodies recorded");
}

#[tokio::test]
async fn a_streamed_call_records_its_text_and_long_sides_are_cut() {
    let chunks = sse(&[
        ("response.created", json!({"type": "response.created", "response": {"id": "r1"}})),
        (
            "response.output_text.delta",
            json!({"type": "response.output_text.delta", "delta": "x".repeat(MAX_SIDE)}),
        ),
        (
            "response.completed",
            json!({"type": "response.completed", "response": {"usage": {"input_tokens": 4, "output_tokens": 2}}}),
        ),
    ]);
    let whole = chunks.concat();
    let up =
        upstream(Behaviour::Reply { status: 200, content_type: "text/event-stream", chunks }).await;
    let env = gateway(&openai_config(&up.url, "")).await;
    // A short streamed call first: its reply is the stream's text, whole.
    let short = sse(&[(
        "response.completed",
        json!({"type": "response.completed",
        "response": {"usage": {"input_tokens": 4, "output_tokens": 2}}}),
    )]);
    *up.behaviour.lock().unwrap() =
        Behaviour::Reply { status: 200, content_type: "text/event-stream", chunks: short.clone() };
    let req = json!({"model": "gpt-5", "stream": true, "input": "hi"});
    let (st, got) =
        env.call("POST", "/v1/responses", &env.tagged("local/a"), req.to_string()).await;
    assert_eq!((st, got), (StatusCode::OK, Bytes::from(short.concat())));
    let b = &bodies(&env, 1).await[0];
    assert_eq!(b["responseBody"], short.concat());
    assert_eq!(b["truncated"], json!({"request": false, "response": false}));

    // Then a long prompt and a long stream: the guest still gets every byte; the record keeps the
    // first MAX_SIDE.
    *up.behaviour.lock().unwrap() = Behaviour::Reply {
        status: 200,
        content_type: "text/event-stream",
        chunks: vec![whole.clone()],
    };
    let req = json!({"model": "gpt-5", "stream": true, "input": "p".repeat(MAX_SIDE + 10)});
    let (st, got) =
        env.call("POST", "/v1/responses", &env.tagged("local/a"), req.to_string()).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(got, Bytes::from(whole.clone()), "the guest's stream is whole");
    let b = &bodies(&env, 2).await[1];
    let resp = b["responseBody"].as_str().unwrap();
    assert_eq!(resp.len(), MAX_SIDE);
    assert!(whole.starts_with(resp));
    let reqb = b["requestBody"].as_str().expect("a cut request is a string");
    assert_eq!(reqb.len(), MAX_SIDE);
    assert!(reqb.starts_with(r#"{"model":"gpt-5""#), "{}", &reqb[..40]);
    assert_eq!(b["truncated"], json!({"request": true, "response": true}));
}

/// One call against an upstream that behaves as `b` (a failed call blocks its run, so each gets its
/// own): the status and the call's bodies line.
async fn one_call(b: Behaviour, extra: &str) -> (StatusCode, Value, Option<u64>) {
    let up = upstream(b).await;
    let mut env = gateway(&openai_config(&up.url, extra).replace(r#""timeout_s":10,"#, "")).await;
    let req = json!({"model": "gpt-5", "input": "never answered"});
    let (st, _) = env.call("POST", "/v1/responses", &env.tagged("local/a"), req.to_string()).await;
    let s = env.next_booked().await;
    let b = bodies(&env, 1).await.remove(0);
    assert_eq!(b["requestBody"]["input"], "never answered");
    assert_eq!(b["call"].as_u64(), s.call);
    let text = std::fs::read_to_string(env.dir.join(BODIES)).unwrap();
    assert!(!text.contains(KEY), "the key is never recorded");
    (st, b, s.call)
}

#[tokio::test]
async fn failed_calls_record_the_request_with_a_null_reply() {
    let (st, b, _) = one_call(Behaviour::CloseAfterRead, "").await;
    assert_eq!(
        (st, b["status"].as_u64(), &b["responseBody"]),
        (StatusCode::BAD_GATEWAY, Some(502), &Value::Null)
    );
    let (st, b, _) = one_call(Behaviour::Stall, r#","timeout_s":0.3"#).await;
    assert_eq!(
        (st, b["status"].as_u64(), &b["responseBody"]),
        (StatusCode::GATEWAY_TIMEOUT, Some(504), &Value::Null)
    );
    // An upstream error body is recorded as received, the key redacted.
    let err = Behaviour::Reply {
        status: 400,
        content_type: "application/json",
        chunks: vec![format!(r#"{{"error":{{"message":"bad key {KEY}"}}}}"#)],
    };
    let (st, b, _) = one_call(err, "").await;
    assert_eq!((st, b["status"].as_u64()), (StatusCode::BAD_REQUEST, Some(400)));
    assert_eq!(b["responseBody"], json!({"error": {"message": "bad key [redacted]"}}));
}

#[tokio::test]
async fn a_refusal_before_admission_has_no_line() {
    let up = upstream(json_reply()).await;
    let mut env = gateway(&openai_config(&up.url, "")).await;
    let (st, _) = env
        .call("POST", "/v1/responses", &env.tagged("local/a"), r#"{"model":"nope","input":"x"}"#)
        .await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    assert_eq!(env.next_booked().await.basis, "refused");
    let (st, _) = env
        .call("POST", "/v1/responses", &env.tagged("local/a"), r#"{"model":"gpt-5","input":"y"}"#)
        .await;
    assert_eq!(st, StatusCode::OK);
    let lines = bodies(&env, 1).await;
    assert_eq!(lines.len(), 1, "only the admitted call: {lines:?}");
    assert_eq!(lines[0]["requestBody"]["input"], "y");
}

#[tokio::test]
async fn mock_calls_are_recorded_and_the_flag_off_writes_no_file() {
    let env = gateway(r#"{"mode":"mock","record_bodies":true}"#).await;
    for stream in [false, true] {
        let req = json!({"model": "m", "stream": stream, "input": "go"});
        let (st, reply) =
            env.call("POST", "/v1/responses", &env.tagged("local/a"), req.to_string()).await;
        assert_eq!(st, StatusCode::OK);
        let b = &bodies(&env, usize::from(stream) + 1).await[usize::from(stream)];
        assert_eq!(b["requestBody"]["input"], "go");
        if stream {
            assert_eq!(b["responseBody"], String::from_utf8(reply.to_vec()).unwrap());
        } else {
            assert_eq!(b["responseBody"], serde_json::from_slice::<Value>(&reply).unwrap());
        }
    }

    let mut off = gateway(r#"{"mode":"mock"}"#).await;
    let (st, _) = off
        .call("POST", "/v1/responses", &off.tagged("local/a"), r#"{"model":"m","input":"go"}"#)
        .await;
    assert_eq!(st, StatusCode::OK);
    off.next_booked().await;
    off.gw.shutdown().await.unwrap();
    assert!(!off.dir.join(BODIES).exists(), "no bodies.jsonl without record_bodies");
}

#[tokio::test]
async fn the_bodies_bound_stops_recording_and_the_run_still_seals() {
    let mut env =
        gateway(r#"{"mode":"mock","record_bodies":true,"ledger":{"max_bodies_bytes":4194304}}"#)
            .await;
    let big = json!({"model": "m", "input": "q".repeat(MAX_SIDE)}).to_string();
    for _ in 0..8 {
        let (st, _) = env.call("POST", "/v1/responses", &env.tagged("local/a"), big.clone()).await;
        assert_eq!(st, StatusCode::OK, "admission is never touched by the bodies bound");
        env.next_booked().await;
        env.gw.ledger().flush_bodies().await;
    }
    assert_eq!(env.gw.ledger().bodies_stopped(), Some("cap"));
    assert_eq!(env.gw.ledger().failure(), None, "the ledger never fails over bodies");
    assert_eq!(env.gw.totals()["bodies"], json!({"stopped": "cap"}));
    let s = env.gw.shutdown().await.expect("the run seals");
    assert!(s.complete && s.sealed && s.storage_failures == 0, "{s:?}");
    let text = std::fs::read_to_string(env.dir.join(BODIES)).unwrap();
    assert!(text.len() as u64 <= 4 << 20, "never past the bound: {}", text.len());
    let lines: Vec<Value> = text.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    let last = lines.last().unwrap();
    assert_eq!(
        (&last["call"], last["stopped"].as_str()),
        (&Value::Null, Some("cap")),
        "the stop line is last"
    );
    assert!(lines.len() >= 2 && lines[..lines.len() - 1].iter().all(|l| l["call"].is_u64()));
    assert_eq!(lines.iter().filter(|l| l.get("stopped").is_some()).count(), 1, "written once");

    // Reopened, the run stays stopped: nothing more is written.
    let cfg = env.config.clone();
    env.reopen(Default::default(), &cfg).await;
    assert_eq!(env.gw.ledger().bodies_stopped(), Some("cap"));
    let (st, _) = env
        .call("POST", "/v1/responses", &env.tagged("local/a"), r#"{"model":"m","input":"x"}"#)
        .await;
    assert_eq!(st, StatusCode::OK);
    env.next_booked().await;
    env.gw.ledger().flush_bodies().await;
    assert_eq!(std::fs::read_to_string(env.dir.join(BODIES)).unwrap(), text);
    assert_eq!(
        std::fs::read(&env.public_bodies).unwrap(),
        text.as_bytes(),
        "the public copy holds the same lines and the same stop line"
    );
}

#[tokio::test]
async fn a_torn_tail_is_cut_at_reopen_and_the_next_line_starts_clean() {
    let mut env = gateway(r#"{"mode":"mock","record_bodies":true}"#).await;
    let (st, _) = env
        .call("POST", "/v1/responses", &env.tagged("local/a"), r#"{"model":"m","input":"one"}"#)
        .await;
    assert_eq!(st, StatusCode::OK);
    env.next_booked().await;
    let first = bodies(&env, 1).await;
    env.gw.shutdown().await.unwrap();
    // A kill mid-write: half a line, no newline.
    let path = env.dir.join(BODIES);
    let whole = std::fs::read_to_string(&path).unwrap();
    // the same kill tore the public copy the same way
    for p in [&path, &env.public_bodies] {
        std::fs::write(p, format!("{whole}{{\"call\":99,\"request\":\"torn")).unwrap();
    }
    let cfg = env.config.clone();
    env.reopen(Default::default(), &cfg).await;
    assert_eq!(std::fs::read_to_string(&path).unwrap(), whole, "the torn tail is cut off");
    assert_eq!(std::fs::read_to_string(&env.public_bodies).unwrap(), whole, "in the copy too");
    let (st, _) = env
        .call("POST", "/v1/responses", &env.tagged("local/a"), r#"{"model":"m","input":"two"}"#)
        .await;
    assert_eq!(st, StatusCode::OK);
    let lines = bodies(&env, 2).await;
    assert_eq!(lines[0], first[0]);
    assert_eq!(lines[1]["requestBody"]["input"], "two");
    assert!(lines.iter().all(|l| l["call"] != 99));
    assert_eq!(std::fs::read(&env.public_bodies).unwrap(), std::fs::read(&path).unwrap());
}

/// The native host's `public/bodies.jsonl` (LIVE_API N4): the writer thread appends each line it
/// wrote to `bodies.jsonl` there too, so the collector's copy is byte for byte the private record,
/// JSON and streamed calls alike; with `record_bodies` off nothing is written to it. A copy cut
/// short by an earlier process is completed from the record; one that differs ends with the
/// `public-copy` stop line, never looking complete; the private file goes on either way.
#[tokio::test]
async fn the_public_copy_is_the_private_file_byte_for_byte() {
    let mut env = gateway(r#"{"mode":"mock","record_bodies":true}"#).await;
    for (i, stream) in [false, true, false].into_iter().enumerate() {
        let req = json!({"model": "m", "stream": stream, "input": format!("go {i}")});
        let (st, _) =
            env.call("POST", "/v1/responses", &env.tagged("local/a"), req.to_string()).await;
        assert_eq!(st, StatusCode::OK);
    }
    bodies(&env, 3).await;
    env.gw.shutdown().await.unwrap();
    let private = std::fs::read(env.dir.join(BODIES)).unwrap();
    assert_eq!(private.iter().filter(|&&b| b == b'\n').count(), 3);
    assert_eq!(std::fs::read(&env.public_bodies).unwrap(), private, "byte for byte");
    let mode = std::fs::metadata(env.dir.join(BODIES)).unwrap().permissions();
    assert_eq!(
        std::os::unix::fs::PermissionsExt::mode(&mode) & 0o777,
        0o600,
        "the private record keeps its own mode"
    );

    // an earlier copy cut short (a prefix of the record, a torn line included): completed from
    // the record at open, then followed again, nothing lost
    std::fs::write(&env.public_bodies, &private[..private.len() / 2]).unwrap();
    let cfg = env.config.clone();
    env.reopen(Default::default(), &cfg).await;
    assert_eq!(std::fs::read(&env.public_bodies).unwrap(), private, "repaired at open");
    let (st, _) = env
        .call("POST", "/v1/responses", &env.tagged("local/a"), r#"{"model":"m","input":"x"}"#)
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(bodies(&env, 4).await.len(), 4);
    env.gw.shutdown().await.unwrap();
    let private = std::fs::read(env.dir.join(BODIES)).unwrap();
    assert_eq!(std::fs::read(&env.public_bodies).unwrap(), private, "and followed again");

    // a copy that is not a prefix (a line differs, and a torn tail): cut back to its last newline
    // and ended with the public-copy stop line, so it never reads as complete; nothing more
    // is published and the record goes on
    let first = private.iter().position(|&b| b == b'\n').unwrap() + 1;
    let mut other = br#"{"call":1,"other":true}"#.to_vec();
    other.push(b'\n');
    other.extend_from_slice(&private[first..]);
    other.extend_from_slice(br#"{"call":9,"torn"#);
    std::fs::write(&env.public_bodies, &other).unwrap();
    let cfg = env.config.clone();
    env.reopen(Default::default(), &cfg).await;
    let (st, _) = env
        .call("POST", "/v1/responses", &env.tagged("local/a"), r#"{"model":"m","input":"y"}"#)
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(bodies(&env, 5).await.len(), 5, "the record goes on");
    env.gw.shutdown().await.unwrap();
    let copy = String::from_utf8(std::fs::read(&env.public_bodies).unwrap()).unwrap();
    let kept =
        String::from_utf8(other[..other.len() - br#"{"call":9,"torn"#.len()].to_vec()).unwrap();
    assert!(copy.starts_with(&kept), "cut back to the last newline: {copy}");
    let lines: Vec<Value> = copy.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    assert_eq!(lines.len(), kept.lines().count() + 1, "one stop line after the kept lines");
    let last = lines.last().unwrap();
    assert_eq!((&last["call"], last["stopped"].as_str()), (&Value::Null, Some("public-copy")));
    assert!(last["t"].is_i64());
    // reopened again, the stopped copy is left as it is: one stop line, never two
    let cfg = env.config.clone();
    env.reopen(Default::default(), &cfg).await;
    env.gw.shutdown().await.unwrap();
    assert_eq!(std::fs::read_to_string(&env.public_bodies).unwrap(), copy);

    let mut off = gateway(r#"{"mode":"mock"}"#).await;
    let (st, _) = off
        .call("POST", "/v1/responses", &off.tagged("local/a"), r#"{"model":"m","input":"go"}"#)
        .await;
    assert_eq!(st, StatusCode::OK);
    off.next_booked().await;
    off.gw.shutdown().await.unwrap();
    assert_eq!(
        std::fs::read(&off.public_bodies).unwrap(),
        b"",
        "no bodies published without record_bodies"
    );
}
