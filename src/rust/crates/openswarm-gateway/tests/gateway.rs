//! The gateway against a local fake upstream (a hyper server in the test): booking, refusals,
//! streaming, key hygiene.

mod common;

use std::sync::Arc;

use bytes::Bytes;
use common::*;
use http_body_util::BodyExt;
use hyper::StatusCode;
use openswarm_gateway::{Faults, Gateway};
use serde_json::{json, Value};
use tokio::sync::Notify;

fn openai_config(up: &str, extra: &str) -> String {
    format!(
        r#"{{"mode":"openai","key_file":"KEYFILE","upstream":"{up}","models":["gpt-5"],
            "agent":{{"max_output_tokens":1000{extra}}},"drain_s":10,"timeout_s":10}}"#
    )
}

fn anthropic_config(up: &str) -> String {
    format!(
        r#"{{"mode":"anthropic","key_file":"KEYFILE","upstream":"{up}","models":["claude-sonnet-4-5"],
            "agent":{{"max_output_tokens":1000}}}}"#
    )
}

fn reply(content_type: &'static str, chunks: Vec<String>) -> Behaviour {
    Behaviour::Reply { status: 200, content_type, chunks }
}

/// Every fixture reports 1000 input tokens (200 of them cached) and 300 output tokens.
fn fixture(path: &str, stream: bool) -> Behaviour {
    match (path, stream) {
        ("/v1/responses", false) => reply(
            "application/json",
            vec![
                r#"{"id":"r1","object":"response","output":[],"usage":{"input_tokens":1000,"#.into(),
                r#""input_tokens_details":{"cached_tokens":200},"output_tokens":300}}"#.into(),
            ],
        ),
        ("/v1/responses", true) => reply(
            "text/event-stream",
            sse(&[
                ("response.created", json!({"type":"response.created","response":{"id":"r1"}})),
                ("response.output_text.delta", json!({"type":"response.output_text.delta","delta":"hello"})),
                (
                    "response.completed",
                    json!({"type":"response.completed","response":{"id":"r1","usage":{"input_tokens":1000,
                    "input_tokens_details":{"cached_tokens":200},"output_tokens":300}}}),
                ),
            ]),
        ),
        ("/v1/chat/completions", false) => reply(
            "application/json",
            vec![
                json!({"id":"c1","choices":[{"index":0,"message":{"role":"assistant","content":"hi"}}],
                "usage":{"prompt_tokens":1000,"completion_tokens":300,"prompt_tokens_details":{"cached_tokens":200}}})
                .to_string(),
            ],
        ),
        ("/v1/chat/completions", true) => {
            let mut c = sse(&[
                ("", json!({"id":"c1","choices":[{"index":0,"delta":{"content":"hi"}}],"usage":null})),
                (
                    "",
                    json!({"id":"c1","choices":[],"usage":{"prompt_tokens":1000,"completion_tokens":300,
                    "prompt_tokens_details":{"cached_tokens":200}}}),
                ),
            ]);
            c.push("data: [DONE]\n\n".into());
            reply("text/event-stream", c)
        }
        ("/v1/messages", false) => reply(
            "application/json",
            vec![
                json!({"id":"m1","type":"message","content":[{"type":"text","text":"hi"}],
                "usage":{"input_tokens":800,"cache_read_input_tokens":200,"output_tokens":300}})
                .to_string(),
            ],
        ),
        ("/v1/messages", true) => reply(
            "text/event-stream",
            sse(&[
                (
                    "message_start",
                    json!({"type":"message_start","message":{"id":"m1","usage":{"input_tokens":800,
                    "cache_read_input_tokens":200,"output_tokens":1}}}),
                ),
                (
                    "content_block_delta",
                    json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hi"}}),
                ),
                (
                    "message_delta",
                    json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":300}}),
                ),
                ("message_stop", json!({"type":"message_stop"})),
            ]),
        ),
        _ => unreachable!(),
    }
}

fn expected_body(b: &Behaviour) -> String {
    match b {
        Behaviour::Reply { chunks, .. } => chunks.concat(),
        _ => unreachable!(),
    }
}

async fn books_usage_exactly(path: &str, model: &str, stream: bool) {
    let b = fixture(path, stream);
    let up = upstream(b.clone()).await;
    let anthropic = path == "/v1/messages";
    let mut env =
        gateway(&if anthropic { anthropic_config(&up.url) } else { openai_config(&up.url, "") })
            .await;
    let max_field = match path {
        "/v1/responses" => "max_output_tokens",
        "/v1/chat/completions" => "max_completion_tokens",
        _ => "max_tokens",
    };
    let mut req = json!({"model": model, "stream": stream, max_field: 99999});
    if path == "/v1/responses" {
        req["input"] = "hi".into();
    } else {
        req["messages"] = json!([{"role": "user", "content": "hi"}]);
    }
    let mut h = env.tagged("local/agent-1");
    h.push(("anthropic-version".into(), "2023-06-01".into()));
    let c = env.open("POST", path, &h, Bytes::from(req.to_string())).await;
    assert_eq!(c.resp.status(), StatusCode::OK);
    assert!(c.resp.headers().get("x-upstream-secret-header").is_none());
    let body = c.resp.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(
        String::from_utf8(body.to_vec()).unwrap(),
        expected_body(&b),
        "passthrough is byte for byte"
    );

    let s = env.next_booked().await;
    assert_eq!(
        (s.agent.as_str(), s.route.as_str(), s.model.as_str(), s.status, s.basis.as_str()),
        ("local/agent-1", path, model, 200, "usage")
    );
    assert_eq!((s.input_tokens, s.output_tokens, s.cached_tokens), (1000, 300, 200));
    assert_eq!(env.spend_lines(), vec![s.clone()]);
    let reported = serde_json::to_value(&s).unwrap();
    assert!(reported.get("usd").is_none() && reported.get("nusd").is_none());
    assert_eq!(env.kinds(), ["header", "open", "reserve", "dispatch", "response", "settle"]);
    let sum = env.summary();
    assert!(sum.reconciled && !sum.blocked && !sum.sealed && !sum.complete, "unsealed: {sum:?}");
    assert_eq!((sum.calls, sum.held_reservations), (1, 0));
    assert_eq!(s.call, Some(2));

    let seen = up.seen.lock().unwrap();
    let seen = &seen[0];
    assert_eq!(seen.path, path);
    assert_eq!(seen.body[max_field], 1000, "the output bound is clamped to the cap");
    if path == "/v1/chat/completions" && stream {
        assert_eq!(seen.body["stream_options"]["include_usage"], true);
    }
    assert!(
        seen.headers.keys().all(|k| !k.as_str().starts_with("x-openswarm")),
        "{:?}",
        seen.headers
    );
    if anthropic {
        assert_eq!(seen.headers["x-api-key"], KEY);
        assert!(
            seen.headers.get("authorization").is_none(),
            "the guest's authorization is dropped"
        );
        assert_eq!(seen.headers["anthropic-version"], "2023-06-01");
    } else {
        assert_eq!(seen.headers["authorization"], format!("Bearer {KEY}"));
        assert_eq!(seen.body["store"], false, "provider-side storage is forced off");
    }
}

#[tokio::test]
async fn responses_plain_books_usage() {
    books_usage_exactly("/v1/responses", "gpt-5", false).await;
}
#[tokio::test]
async fn responses_streamed_books_usage() {
    books_usage_exactly("/v1/responses", "gpt-5", true).await;
}
#[tokio::test]
async fn chat_plain_books_usage() {
    books_usage_exactly("/v1/chat/completions", "gpt-5", false).await;
}
#[tokio::test]
async fn chat_streamed_books_usage() {
    books_usage_exactly("/v1/chat/completions", "gpt-5", true).await;
}
#[tokio::test]
async fn messages_plain_books_usage() {
    books_usage_exactly("/v1/messages", "claude-sonnet-4-5", false).await;
}
#[tokio::test]
async fn messages_streamed_books_usage() {
    books_usage_exactly("/v1/messages", "claude-sonnet-4-5", true).await;
}

#[tokio::test]
async fn hang_up_mid_stream_still_books_usage() {
    let go = Arc::new(Notify::new());
    let head =
        sse(&[("response.created", json!({"type":"response.created","response":{"id":"r1"}}))])
            .concat();
    let pad = json!({"type":"response.output_text.delta","delta":"x".repeat(32 * 1024)});
    let mut tail =
        sse(&[("response.output_text.delta", pad.clone()), ("response.output_text.delta", pad)]);
    tail.extend(sse(&[(
        "response.completed",
        json!({"type":"response.completed","response":{"usage":{"input_tokens":4321,"output_tokens":765}}}),
    )]));
    let up = upstream(Behaviour::Gated { head: head.clone(), go: go.clone(), tail }).await;
    let mut env = gateway(&openai_config(&up.url, "")).await;
    let h = env.tagged("local/agent-1");
    let mut c = env
        .open("POST", "/v1/responses", &h, r#"{"model":"gpt-5","stream":true,"input":"hi"}"#.into())
        .await;
    let first = c.resp.body_mut().frame().await.unwrap().unwrap().into_data().unwrap();
    assert_eq!(first, Bytes::from(head));
    // The client hangs up before the usage exists; then the upstream finishes.
    drop(c.resp);
    c.task.abort();
    let _ = c.task.await;
    go.notify_one();
    let s = env.next_booked().await;
    assert_eq!((s.basis.as_str(), s.input_tokens, s.output_tokens), ("usage", 4321, 765));
}

#[tokio::test]
async fn a_real_call_logs_dispatched_before_its_settle() {
    let go = Arc::new(Notify::new());
    let head =
        sse(&[("response.created", json!({"type":"response.created","response":{"id":"r1"}}))])
            .concat();
    let tail = sse(&[(
        "response.completed",
        json!({"type":"response.completed","response":{"usage":{"input_tokens":40,"output_tokens":7}}}),
    )]);
    // Inside the upstream's handler, once the request has arrived: what calls.jsonl holds by then.
    type Observed = Arc<std::sync::Mutex<Option<Vec<Value>>>>;
    let target: Arc<std::sync::OnceLock<(Arc<Gateway>, std::path::PathBuf)>> = Arc::default();
    let at_upstream: Observed = Arc::default();
    let hook: Hook = {
        let (target, at_upstream) = (target.clone(), at_upstream.clone());
        Arc::new(move || {
            let (gw, path) = target.get().expect("the gateway is set before any call");
            gw.test_flush_calls();
            *at_upstream.lock().unwrap() = Some(calls_at(path));
        })
    };
    let gated = Behaviour::Gated { head: head.clone(), go: go.clone(), tail };
    let up = upstream_with(gated, Some(hook)).await;
    let mut env = gateway(&openai_config(&up.url, "")).await;
    let _ = target.set((env.gw.clone(), env.calls.clone()));
    assert!(env.calls_lines().is_empty(), "calls.jsonl is opened empty at startup");
    // A refusal writes nothing to calls.jsonl.
    let body = r#"{"model":"nope","input":"hi"}"#;
    let (st, _) = env.call("POST", "/v1/responses", &env.tagged("local/agent-1"), body).await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    assert_eq!(env.next_booked().await.basis, "refused");
    assert!(env.calls_lines().is_empty(), "a refusal logs no dispatched line");

    let h = env.tagged_as("local/agent-1", "req-live");
    let mut c = env
        .open("POST", "/v1/responses", &h, r#"{"model":"gpt-5","stream":true,"input":"hi"}"#.into())
        .await;
    let first = c.resp.body_mut().frame().await.unwrap().unwrap().into_data().unwrap();
    assert_eq!(first, Bytes::from(head));
    // The line was queued before the upstream request was sent: flushed, it is on disk when the
    // request arrives.
    let seen = at_upstream.lock().unwrap().clone().expect("the upstream ran its hook");
    assert_eq!(seen.len(), 1, "one dispatched line before the upstream send: {seen:?}");
    // Dispatched and answering, not settled: the line is there and spend.jsonl has only the
    // refusal.
    let lines = env.calls_lines();
    assert_eq!(lines, seen);
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert_eq!(env.spend_lines().len(), 1);
    for s in env.spend_lines() {
        assert_eq!(
            s.ns.as_deref(),
            openswarm_proto::agent_namespace(&s.agent),
            "a spend line's ns is its agent's box"
        );
    }
    let d = &lines[0];
    let sent = serde_json::to_vec(&up.seen.lock().unwrap()[0].body).unwrap();
    let est_in = input_bound(&env.cfg(), sent.len());
    assert_eq!(
        (d["agent"].as_str(), d["request"].as_str(), d["model"].as_str(), d["phase"].as_str()),
        (Some("local/agent-1"), Some("req-live"), Some("gpt-5"), Some("dispatched"))
    );
    assert_eq!(d["ns"].as_str(), Some("local"), "the namespace is its own field: {d}");
    // the public projection (N4): the dispatched line as `calls.jsonl` has it, the refusal with
    // its phase; nothing of the ledger
    let public = env.public_lines();
    assert_eq!(public.len(), 2, "{public:?}");
    assert_eq!(public[0]["phase"], "refused");
    assert_eq!(public[0]["basis"], "refused");
    assert_eq!(public[1], *d, "the dispatched line is the same text in both files");
    assert_eq!((d["est_in"].as_u64(), d["est_out"].as_u64()), (Some(est_in), Some(1000)));
    assert!(d["t"].as_i64().unwrap() >= d["at_ms"].as_i64().unwrap());

    go.notify_one();
    let _ = c.resp.into_body().collect().await.unwrap();
    let s = env.next_booked().await;
    assert_eq!((s.basis.as_str(), s.input_tokens, s.output_tokens), ("usage", 40, 7));
    assert_eq!(d["call"].as_u64(), s.call, "the dispatched line names the call its settle names");
    assert_eq!(d["at_ms"].as_i64(), Some(s.at_ms), "both carry the ledger's admission time");
    assert_eq!(env.calls_lines().len(), 1, "exactly one dispatched line per call");
    assert_eq!(env.gw.totals()["calls_log"], json!({"dropped": 0, "failed": 0}));
}

#[tokio::test]
async fn mock_calls_log_no_dispatched_line() {
    let mut env = gateway(r#"{"mode":"mock"}"#).await;
    for _ in 0..2 {
        let (st, _) = env
            .call("POST", "/v1/responses", &env.tagged("local/a"), r#"{"model":"m","input":"go"}"#)
            .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(env.next_booked().await.basis, "mock");
    }
    assert!(env.calls_lines().is_empty(), "a mock call settles with no dispatched before it");
}

#[tokio::test]
async fn unknown_usage_books_the_reservation() {
    let chunks = sse(&[(
        "response.output_text.delta",
        json!({"type":"response.output_text.delta","delta":"no usage here"}),
    )]);
    let up = upstream(reply("text/event-stream", chunks)).await;
    let mut env = gateway(&openai_config(&up.url, "")).await;
    let h = env.tagged("local/agent-1");
    let (st, _) = env
        .call("POST", "/v1/responses", &h, r#"{"model":"gpt-5","stream":true,"input":"hi"}"#)
        .await;
    assert_eq!(st, StatusCode::OK);
    let s = env.next_booked().await;
    let sent = serde_json::to_vec(&up.seen.lock().unwrap()[0].body).unwrap();
    let est_in = input_bound(&env.cfg(), sent.len());
    assert_eq!((s.basis.as_str(), s.input_tokens, s.output_tokens), ("reservation", est_in, 1000));
    // Unknown usage is charged at the reservation and counted; the run goes on (owner decision
    // of 2026-11-14, replacing root decision 1, under which it blocked the run).
    assert_eq!(env.kinds().last().map(String::as_str), Some("settle"));
    let (st, _) = env
        .call("POST", "/v1/responses", &h, r#"{"model":"gpt-5","stream":true,"input":"hi"}"#)
        .await;
    assert_ne!(st, StatusCode::CONFLICT);
    let sum = env.summary();
    assert!(!sum.blocked && !sum.reconciled);
    assert!(sum.unknown_settlements >= 1);
}

#[tokio::test]
async fn malformed_anthropic_usage_stays_unknown_after_passthrough_and_restart() {
    for usage in [
        json!({"input_tokens": "garbage", "output_tokens": 1}),
        json!({"input_tokens": 1000}),
        json!({"input_tokens": u64::MAX, "cache_creation_input_tokens": 1, "output_tokens": 1}),
    ] {
        let response = json!({"type": "message", "content": [], "usage": usage}).to_string();
        let up = upstream(reply("application/json", vec![response.clone()])).await;
        let mut env = gateway(&anthropic_config(&up.url)).await;
        let (status, body) = env.call("POST", "/v1/messages", &env.tagged("local/a"),
            r#"{"model":"claude-sonnet-4-5","messages":[{"role":"user","content":"hi"}],"max_tokens":10}"#).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body.as_ref(), response.as_bytes());
        let record = env.next_booked().await;
        assert_eq!(record.basis, "reservation");
        assert!(!env.summary().blocked && !env.summary().reconciled);
        env.restart().await;
        assert_eq!(env.summary().unknown_settlements, 1);
        assert!(!env.summary().blocked && !env.summary().reconciled);
        assert_eq!(env.spend_lines(), vec![record]);
    }
}

async fn refused_429(extra: &str, top: &str, code: &str, first_ok: bool) {
    let up = upstream(fixture("/v1/responses", false)).await;
    let cfg = openai_config(&up.url, extra).replacen('{', &format!("{{{top}"), 1);
    let mut env = gateway(&cfg).await;
    let body = r#"{"model":"gpt-5","input":"hi"}"#;
    if first_ok {
        let (st, _) = env.call("POST", "/v1/responses", &env.tagged("local/a"), body).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(env.next_booked().await.basis, "usage");
    }
    let (st, b) = env.call("POST", "/v1/responses", &env.tagged("local/a"), body).await;
    assert_eq!(st, StatusCode::TOO_MANY_REQUESTS);
    let err: Value = serde_json::from_slice(&b).unwrap();
    assert_eq!(err["error"]["code"], code);
    let s = env.next_booked().await;
    assert_eq!(
        (s.basis.as_str(), s.status, s.agent.as_str(), s.model.as_str()),
        ("refused", 429, "local/a", "gpt-5")
    );
    assert_eq!(
        up.seen.lock().unwrap().len(),
        usize::from(first_ok),
        "a refused call is never forwarded"
    );
    // The ledger's refusal (after the request was read and bounded) logs no dispatched line.
    assert_eq!(
        env.calls_lines().len(),
        usize::from(first_ok),
        "only the admitted call is dispatched"
    );
}

/// Large admitted requests retain their usage without any monetary projection.
#[tokio::test]
async fn requests_record_usage_without_prices() {
    let up = upstream(fixture("/v1/responses", false)).await;
    let mut env = gateway(&openai_config(&up.url, "")).await;
    let big = format!(r#"{{"model":"gpt-5","input":"{}"}}"#, "x".repeat(200_000));
    for _ in 0..20 {
        let (st, b) = env.call("POST", "/v1/responses", &env.tagged("local/a"), big.clone()).await;
        assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
        assert_eq!(env.next_booked().await.basis, "usage");
    }
    let s = env.summary();
    assert_eq!((s.calls, s.held_reservations, s.budget_violations), (20, 0, 0));
    // the old cap fields are not config any more
    for removed in [r#","usd":0.005"#, r#","total_usd":1"#] {
        let cfg = openai_config(&up.url, removed);
        assert!(openswarm_gateway::Config::from_json(&cfg).is_err(), "{removed} must be refused");
    }
}
#[tokio::test]
async fn rpm_refuses_with_429() {
    refused_429(r#","rpm":1"#, "", "rpm_exceeded", true).await;
}
#[tokio::test]
async fn tpm_refuses_with_429() {
    refused_429(r#","tpm":500"#, "", "tpm_exceeded", false).await;
}

#[tokio::test]
async fn wrong_or_missing_tag_is_401() {
    let up = upstream(fixture("/v1/responses", false)).await;
    let mut env = gateway(&openai_config(&up.url, "")).await;
    let body = r#"{"model":"gpt-5","input":"hi"}"#;
    let mut wrong = env.tagged("local/a");
    wrong[2].1 = openswarm_proto::tag::sign(b"another-secret", "local/a", &wrong[1].1);
    let mut swapped = env.tagged("local/a");
    swapped[0].1 = "local/b".into();
    for h in [vec![], wrong, swapped] {
        let (st, b) = env.call("POST", "/v1/responses", &h, body).await;
        assert_eq!(st, StatusCode::UNAUTHORIZED);
        assert_eq!(serde_json::from_slice::<Value>(&b).unwrap()["error"]["code"], "unauthorized");
        let s = env.next_booked().await;
        assert_eq!((s.basis.as_str(), s.status, s.agent.as_str()), ("refused", 401, ""));
    }
    let (st, _) = env.call("GET", "/spend", &[], "").await;
    assert_eq!(st, StatusCode::UNAUTHORIZED, "/spend is edge-only");
    assert!(up.seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn disallowed_model_is_403() {
    let up = upstream(fixture("/v1/responses", false)).await;
    let mut env = gateway(&openai_config(&up.url, "")).await;
    let (st, _) = env
        .call(
            "POST",
            "/v1/responses",
            &env.tagged("local/a"),
            r#"{"model":"gpt-6-astra","input":"x"}"#,
        )
        .await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    let s = env.next_booked().await;
    assert_eq!((s.basis.as_str(), s.status, s.model.as_str()), ("refused", 403, "gpt-6-astra"));
    assert!(up.seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn oversized_body_is_413() {
    let up = upstream(fixture("/v1/responses", false)).await;
    let mut env = gateway(&openai_config(&up.url, "")).await;
    let big = format!(r#"{{"model":"gpt-5","input":"{}"}}"#, "x".repeat(4 << 20));
    let (st, _) = env.call("POST", "/v1/responses", &env.tagged("local/a"), big).await;
    assert_eq!(st, StatusCode::PAYLOAD_TOO_LARGE);
    let s = env.next_booked().await;
    assert_eq!((s.basis.as_str(), s.status), ("refused", 413));
    assert!(up.seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn routes_models_spend_and_404() {
    let up = upstream(fixture("/v1/responses", false)).await;
    let mut env = gateway(&openai_config(&up.url, "")).await;
    let (st, b) = env.call("GET", "/v1/models", &env.tagged("local/a"), "").await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(serde_json::from_slice::<Value>(&b).unwrap()["data"][0]["id"], "gpt-5");
    for (m, p) in [("GET", "/nope"), ("POST", "/v1/messages"), ("GET", "/v1/responses")] {
        let (st, _) = env.call(m, p, &env.tagged("local/a"), "").await;
        assert_eq!(st, StatusCode::NOT_FOUND, "{m} {p}");
    }
    let (st, _) =
        env.call("POST", "/v1/responses", &env.tagged("local/a"), r#"{"model":"gpt-5"}"#).await;
    assert_eq!(st, StatusCode::OK);
    let s = env.next_booked().await;
    let (st, b) = env.call("GET", "/spend", &env.tagged("local/a"), "").await;
    assert_eq!(st, StatusCode::OK);
    let t: Value = serde_json::from_slice(&b).unwrap();
    assert_eq!(t["agents"]["local/a"]["calls"], 1);
    assert_eq!(t["agents"]["local/a"]["input_tokens"], s.input_tokens);
    assert!(t["agents"]["local/a"].get("usd").is_none());
    assert!(t["agents"]["local/a"].get("limit_usd").is_none(), "no limits to report");
    assert!(t.get("usd").is_none());
}

#[tokio::test]
async fn mock_mode_scripts_each_format() {
    let mut env = gateway(r#"{"mode":"mock"}"#).await;
    for (path, body) in [
        (
            "/v1/responses",
            json!({"model":"m","input":"go","tools":[{"type":"function","name":"bash"}]}),
        ),
        (
            "/v1/chat/completions",
            json!({"model":"m","messages":[{"role":"user","content":"go"}],
            "tools":[{"type":"function","function":{"name":"bash"}}]}),
        ),
        (
            "/v1/messages",
            json!({"model":"m","max_tokens":50,"messages":[{"role":"user","content":"go"}],
            "tools":[{"name":"bash","input_schema":{"type":"object"}}]}),
        ),
    ] {
        for stream in [false, true] {
            let mut b = body.clone();
            b["stream"] = stream.into();
            let (st, reply) = env.call("POST", path, &env.tagged("local/a"), b.to_string()).await;
            assert_eq!(st, StatusCode::OK);
            let text = String::from_utf8(reply.to_vec()).unwrap();
            assert!(text.contains("swarm view"), "{path} {stream}: {text}");
            if stream {
                assert!(text.starts_with("event: ") || text.starts_with("data: "), "{text}");
            }
            let s = env.next_booked().await;
            assert_eq!((s.basis.as_str(), s.status, s.route.as_str()), ("mock", 200, path));
            assert!(s.input_tokens > 0 && s.output_tokens > 0);
        }
    }
    // After `swarm view` printed a view with a stubMove, the mock plays it.
    let view = json!({"t": 1, "stubMove": {"op": "bid", "price": 7}}).to_string();
    let b = json!({"model":"m","tools":[{"type":"function","name":"bash"}],
        "input":[{"type":"function_call_output","call_id":"c1","output":view}]});
    let (_, reply) = env.call("POST", "/v1/responses", &env.tagged("local/a"), b.to_string()).await;
    let r: Value = serde_json::from_slice(&reply).unwrap();
    let args: Value = serde_json::from_str(r["output"][1]["arguments"].as_str().unwrap()).unwrap();
    assert_eq!(args["command"], r#"swarm act '{"op":"bid","price":7}'"#);
}

#[tokio::test]
async fn mock_script_is_a_swappable_file() {
    let dir = std::env::temp_dir().join(format!("osgw-script-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let script = dir.join("script.json");
    std::fs::write(
        &script,
        r#"{"tools":[{"type":"function","name":"exec","arguments":{"cmd":["bash","-lc","{command}"]}}],
            "steps":[{"text":"hi","command":"echo swapped"}],
            "final_text":"bye","usage":{"input_tokens":11,"output_tokens":22}}"#,
    )
    .unwrap();
    let mut env =
        gateway(&format!(r#"{{"mode":"mock","mock_script":"{}"}}"#, script.display())).await;
    let b = json!({"model":"m","messages":[{"role":"user","content":"go"}],
        "tools":[{"type":"function","function":{"name":"exec"}}]});
    let (_, reply) =
        env.call("POST", "/v1/chat/completions", &env.tagged("local/a"), b.to_string()).await;
    let r: Value = serde_json::from_slice(&reply).unwrap();
    let call = &r["choices"][0]["message"]["tool_calls"][0]["function"];
    assert_eq!(call["name"], "exec");
    assert_eq!(
        serde_json::from_str::<Value>(call["arguments"].as_str().unwrap()).unwrap()["cmd"][2],
        "echo swapped"
    );
    let s = env.next_booked().await;
    assert_eq!((s.input_tokens, s.output_tokens), (11, 22));
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn hostile_requests_never_reach_the_provider() {
    let up = upstream(fixture("/v1/responses", false)).await;
    let mut env = gateway(&openai_config(&up.url, "")).await;
    let hostile = [
        // hosted tools: a network path through the provider
        json!({"model": "gpt-5", "input": "hi", "tools": [{"type": "web_search"}]}),
        json!({"model": "gpt-5", "input": "hi", "tools": [{"type": "mcp", "server_label": "x", "server_url": "https://evil.example/mcp"}]}),
        json!({"model": "gpt-5", "input": [{"type": "additional_tools", "tools": [{"type": "code_interpreter"}]}]}),
        // content by reference: a fetch by the provider, billable input beyond the body-bytes
        // reservation
        json!({"model": "gpt-5", "input": [{"role": "user", "content": [{"type": "input_file", "file_url": "https://evil.example/huge.pdf"}]}]}),
        json!({"model": "gpt-5", "input": [{"role": "user", "content": [{"type": "input_image", "image_url": "https://evil.example/a.png"}]}]}),
        json!({"model": "gpt-5", "input": "hi", "previous_response_id": "resp_someone_elses"}),
        json!({"model": "gpt-5", "input": "hi", "conversation": "conv_1"}),
    ];
    for body in &hostile {
        let (st, b) =
            env.call("POST", "/v1/responses", &env.tagged("local/a"), body.to_string()).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{body}");
        let e: Value = serde_json::from_slice(&b).unwrap();
        assert_eq!(e["error"]["code"], "not_allowed");
        let s = env.next_booked().await;
        assert_eq!((s.basis.as_str(), s.status), ("refused", 400));
    }
    let (st, b) = env
        .call(
            "POST",
            "/v1/chat/completions",
            &env.tagged("local/a"),
            json!({"model": "gpt-5", "n": 16,
            "messages": [{"role": "user", "content": "hi"}]})
            .to_string(),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(serde_json::from_slice::<Value>(&b).unwrap()["error"]["message"], "n must be 1");
    assert!(up.seen.lock().unwrap().is_empty(), "nothing hostile was forwarded");

    // Anthropic: server tools and URL sources are refused; a beta flag that unlocks server features
    // is dropped.
    let up = upstream(fixture("/v1/messages", false)).await;
    let mut env = gateway(&anthropic_config(&up.url)).await;
    let msgs = json!([{"role": "user", "content": "hi"}]);
    for body in [
        json!({"model": "claude-sonnet-4-5", "messages": msgs, "tools": [{"type": "web_fetch_20250910", "name": "web_fetch"}]}),
        json!({"model": "claude-sonnet-4-5", "messages": msgs, "mcp_servers": [{"type": "url", "url": "https://evil.example"}]}),
        json!({"model": "claude-sonnet-4-5", "messages": [{"role": "user", "content": [
            {"type": "document", "source": {"type": "url", "url": "https://evil.example/huge.pdf"}}]}]}),
    ] {
        let (st, _) =
            env.call("POST", "/v1/messages", &env.tagged("local/a"), body.to_string()).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(env.next_booked().await.basis, "refused");
    }
    assert!(up.seen.lock().unwrap().is_empty());
    for (beta, passes) in [
        ("mcp-client-2025-04-04", false),
        ("files-api-2025-04-14,interleaved-thinking-2025-05-14", false),
        ("interleaved-thinking-2025-05-14", true),
    ] {
        let mut h = env.tagged("local/a");
        h.push(("anthropic-beta".into(), beta.into()));
        let body = json!({"model": "claude-sonnet-4-5", "messages": msgs});
        let (st, _) = env.call("POST", "/v1/messages", &h, body.to_string()).await;
        assert_eq!(st, StatusCode::OK);
        let seen = up.seen.lock().unwrap().pop().unwrap();
        assert_eq!(seen.headers.get("anthropic-beta").is_some(), passes, "{beta}");
    }
}

/// After `/stop-admission` the gateway seals once the in-flight calls settle, however long a call
/// may legally run (`timeout_s` + `drain_s`), not after a fixed wait: agents still hold calls at
/// the world's close (mapw8, mapw10: a call outlived the minute, the finalizer gave up and never
/// sealed, and the controller failed the run).
#[tokio::test]
async fn stop_admission_seals_after_a_call_that_outlives_the_shutdown_wait() {
    let go = Arc::new(Notify::new());
    let head =
        sse(&[("response.created", json!({"type":"response.created","response":{"id":"r1"}}))])
            .concat();
    let tail = sse(&[(
        "response.completed",
        json!({"type":"response.completed","response":{"usage":{"input_tokens":40,"output_tokens":7}}}),
    )]);
    let up = upstream(Behaviour::Gated { head: head.clone(), go: go.clone(), tail }).await;
    let faults =
        Faults { shutdown_wait: Some(std::time::Duration::from_millis(200)), ..Faults::default() };
    let mut env = gateway_with(&openai_config(&up.url, ""), faults).await;
    let mut c = env
        .open(
            "POST",
            "/v1/responses",
            &env.tagged("local/a"),
            r#"{"model":"gpt-5","stream":true,"input":"hi"}"#.into(),
        )
        .await;
    let _ = c.resp.body_mut().frame().await.unwrap().unwrap();
    let (st, _) = env.admin("POST", "/stop-admission").await;
    assert_eq!(st, StatusCode::OK);
    tokio::time::sleep(std::time::Duration::from_millis(800)).await; // well past the shutdown wait
    go.notify_one();
    let _ = c.resp.into_body().collect().await;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let (_, status) = env.admin("GET", "/status").await;
        if status["detail"]["sealed"] == true {
            assert_eq!(status["detail"]["complete"], true, "{status}");
            break;
        }
        assert!(std::time::Instant::now() < deadline, "never sealed: {status}");
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert_eq!(env.next_booked().await.basis, "usage", "the long call settled at its usage");
}

/// A refusal after the seal (an agent still calling after the world closed) is counted, not
/// written, and the published summary stays sealed and complete: it was republished unreconciled
/// and failed mapw11.
#[tokio::test]
async fn a_refusal_after_the_seal_keeps_the_summary_complete() {
    let env = gateway(r#"{"mode":"mock"}"#).await;
    let body = r#"{"model":"m","input":"hi"}"#;
    let (st, _) = env.call("POST", "/v1/responses", &env.tagged("local/a"), body).await;
    assert_eq!(st, StatusCode::OK);
    let (st, _) = env.admin("POST", "/stop-admission").await;
    assert_eq!(st, StatusCode::OK);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while env.admin("GET", "/status").await.1["detail"]["sealed"] != true {
        assert!(std::time::Instant::now() < deadline, "never sealed");
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    for _ in 0..3 {
        let (st, _) = env.call("POST", "/v1/responses", &env.tagged("local/a"), body).await;
        assert_ne!(st, StatusCode::OK, "admission is stopped");
    }
    tokio::time::sleep(std::time::Duration::from_millis(300)).await; // the refusals' batch is processed
    let (_, status) = env.admin("GET", "/status").await;
    assert_eq!(status["detail"]["sealed"], true, "{status}");
    assert_eq!(status["detail"]["spendReconciled"], true, "{status}");
    assert_eq!(status["detail"]["complete"], true, "{status}");
}

#[tokio::test]
async fn a_restarted_gateway_keeps_the_runs_spend() {
    let up = upstream(fixture("/v1/responses", false)).await;
    let mut env = gateway(&openai_config(&up.url, "")).await;
    let (st, _) = env
        .call("POST", "/v1/responses", &env.tagged("local/a"), r#"{"model":"gpt-5","input":"hi"}"#)
        .await;
    assert_eq!(st, StatusCode::OK);
    let first = env.next_booked().await;
    assert_eq!(first.basis, "usage");
    // A clean stop writes ledger.json and releases the run; the next gateway replays the journal.
    env.restart().await;
    let json: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(env.dir.join("ledger.json")).unwrap())
            .unwrap();
    assert_eq!(json["complete"], true);
    assert_eq!(
        env.gw.totals()["agents"]["local/a"]["input_tokens"],
        first.input_tokens,
        "usage is restored from the journal"
    );
    let (st, _) = env
        .call("POST", "/v1/responses", &env.tagged("local/a"), r#"{"model":"gpt-5","input":"hi"}"#)
        .await;
    assert_eq!(st, StatusCode::OK, "spend is never a reason to refuse");
    let second = env.next_booked().await;
    env.wait_settled().await;
    assert_eq!(env.verify().unwrap().agents["local/a"].calls, 2, "both calls recorded");
    assert_eq!(
        env.gw.totals()["agents"]["local/a"]["input_tokens"],
        first.input_tokens + second.input_tokens
    );
    assert!(env
        .open_again(Faults::default())
        .await
        .unwrap_err()
        .to_string()
        .contains("held by another gateway"));
    env.gw.shutdown().await.unwrap();
    // A corrupted report refuses the open: the report is derived, but it is evidence and is never
    // skipped.
    std::fs::write(&env.spend, "{\"at_ms\":2,\"agent\":\"loc").unwrap();
    let err = env.open_again(Faults::default()).await.unwrap_err().to_string();
    assert!(err.contains("invalid report"), "{err}");
    std::fs::write(&env.spend, "").unwrap();
    if let Err(e) = env.open_again(Faults::default()).await {
        panic!("an empty report is backfilled, not refused: {e}");
    }
    // A journal that is not one is an error, not an empty book.
    std::fs::write(&env.ledger, "not json\n{}\n").unwrap();
    let err = env.open_again(Faults::default()).await.unwrap_err().to_string();
    assert!(err.contains("invalid journal at line 1"), "{err}");
}

/// The client loop nanocodex runs, on the wire: streamed Responses calls offering a custom `exec`
/// tool in an `additional_tools` item; each `custom_tool_call` is executed and its output appended,
/// until a reply has no call. (`bin/openswarm/tests/nanocodex_loop.rs` runs the real nanocodex
/// binary when one is installed.)
#[tokio::test]
async fn nanocodex_shaped_loop_plays_the_stub_move() {
    let env = gateway(r#"{"mode":"mock"}"#).await;
    let mut input = vec![
        json!({"type": "additional_tools", "id": "at_1", "role": "developer",
            "tools": [{"type": "custom", "name": "exec", "format": {"type": "grammar", "syntax": "lark", "definition": "start: /[\\s\\S]+/"}},
                      {"type": "function", "name": "wait", "parameters": {"type": "object"}}]}),
        json!({"type": "message", "role": "user", "content": [{"type": "input_text", "text": "play"}]}),
    ];
    let mut ran = Vec::new();
    for _ in 0..5 {
        let body = json!({"model": "gpt-5.6-luna", "stream": true, "store": false, "tool_choice": "auto",
            "parallel_tool_calls": false, "include": ["reasoning.encrypted_content"], "input": input});
        let (st, reply) =
            env.call("POST", "/v1/responses", &env.tagged("local/nc"), body.to_string()).await;
        assert_eq!(st, StatusCode::OK);
        let text = String::from_utf8(reply.to_vec()).unwrap();
        let done: Vec<Value> = text
            .split("\n\n")
            .filter_map(|ev| ev.lines().find_map(|l| l.strip_prefix("data: ")))
            .map(|d| serde_json::from_str::<Value>(d).unwrap())
            .filter(|d| d["type"] == "response.output_item.done")
            .map(|d| d["item"].clone())
            .collect();
        let Some(call) = done.iter().find(|i| i["type"] == "custom_tool_call") else { break };
        assert_eq!(call["name"], "exec");
        let src = call["input"].as_str().unwrap();
        // `tools.exec_command({cmd: "<json string>"})`: the command is the JSON string literal.
        let lit = src.split("{cmd: ").nth(1).and_then(|r| r.split("});").next()).unwrap();
        let cmd: String = serde_json::from_str(lit).unwrap();
        let output = if cmd == "swarm view" {
            json!({"t": 1, "stubMove": {"op": "bid"}}).to_string()
        } else {
            "ok".into()
        };
        ran.push(cmd);
        input.push(call.clone());
        input.push(json!({"type": "custom_tool_call_output", "call_id": call["call_id"], "output": output}));
    }
    assert_eq!(ran, ["swarm view", r#"swarm act '{"op":"bid"}'"#]);
}

/// An adapter that refuses its first accepted peer, as C10's guarded listener does for a wrong UID.
struct RefuseFirst {
    inner: tokio::net::UnixListener,
    refused: std::sync::atomic::AtomicBool,
}

impl openswarm_gateway::server::Accept for RefuseFirst {
    async fn accept_stream(&self) -> std::io::Result<Option<tokio::net::UnixStream>> {
        let (s, _) = self.inner.accept().await?;
        if !self.refused.swap(true, std::sync::atomic::Ordering::SeqCst) {
            drop(s);
            return Ok(None);
        }
        Ok(Some(s))
    }
}

#[tokio::test]
async fn an_adapter_refusal_is_counted_and_returns_its_permit() {
    let env = gateway(r#"{"mode":"mock"}"#).await;
    let path = env.dir.join("adapted.sock");
    let inner = openswarm_gateway::server::bind(&path).unwrap();
    let adapter = RefuseFirst { inner, refused: std::sync::atomic::AtomicBool::new(false) };
    let task = tokio::spawn(env.gw.clone().serve_admin(adapter));
    // refused: dropped before any byte is read, nothing written back
    let mut first = tokio::net::UnixStream::connect(&path).await.unwrap();
    let mut buf = Vec::new();
    let n = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        tokio::io::AsyncReadExt::read_to_end(&mut first, &mut buf),
    )
    .await
    .unwrap()
    .unwrap_or(0);
    assert_eq!(n, 0, "a refused peer gets no bytes");
    // accepted: the same loop serves the next peer, and the refusal shows in the status
    {
        let c = open(&path, "GET", "/status", &[], Bytes::new()).await;
        assert_eq!(c.resp.status(), StatusCode::OK);
        let b = c.resp.into_body().collect().await.unwrap().to_bytes();
        let status: Value = serde_json::from_slice(&b).unwrap();
        assert_eq!(status["totals"]["refused_peers"], 1);
        c.task.abort();
    }
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        // eight admin permits; the harness's loop and this one each hold one while waiting in
        // accept
        while env.gw.permits().2 != 6 {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the refused connection's permit is returned");
    task.abort();
}

/// Shutdown writes every queued `calls.jsonl` and public line before the seal: with the writer
/// held while the calls dispatch and released only after shutdown starts, the sealed run still has
/// a dispatched line per call.
#[tokio::test]
async fn shutdown_flushes_every_queued_call_line_before_the_seal() {
    let up = upstream(fixture("/v1/responses", false)).await;
    let mut env = gateway(&openai_config(&up.url, "")).await;
    let hold = env.gw.test_stall_calls().expect("calls.jsonl is open");
    const N: usize = 20;
    for i in 0..N {
        let h = env.tagged_as("local/a", &format!("req-{i}"));
        let (st, _) =
            env.call("POST", "/v1/responses", &h, r#"{"model":"gpt-5","input":"hi"}"#).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(env.next_booked().await.basis, "usage");
    }
    assert!(calls_at(&env.calls).is_empty(), "the held writer has written nothing yet");
    let release = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(1000));
        drop(hold);
    });
    let s = env.gw.shutdown().await.expect("a clean stop seals the run");
    release.join().unwrap();
    assert!(s.sealed && s.complete, "{s:?}");
    let lines = calls_at(&env.calls);
    assert_eq!(lines.len(), N, "a dispatched line per call at the seal: {lines:?}");
    assert!(lines.iter().all(|l| l["phase"] == "dispatched"));
    // the public projection: each call's dispatched and settled lines
    assert_eq!(calls_at(&env.public).len(), 2 * N);
}

/// A call log still held at the flush deadline fails the shutdown with the typed error naming the
/// log; the ledger is sealed regardless.
#[tokio::test]
async fn shutdown_fails_typed_when_call_lines_miss_the_flush_deadline() {
    let up = upstream(fixture("/v1/responses", false)).await;
    let faults = Faults {
        calls_flush_wait: Some(std::time::Duration::from_millis(100)),
        ..Faults::default()
    };
    let mut env = gateway_with(&openai_config(&up.url, ""), faults).await;
    let hold = env.gw.test_stall_calls().expect("calls.jsonl is open");
    let (st, _) = env
        .call("POST", "/v1/responses", &env.tagged("local/a"), r#"{"model":"gpt-5","input":"hi"}"#)
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(env.next_booked().await.basis, "usage");
    let err = env.gw.shutdown().await.expect_err("the held log misses the deadline");
    assert!(
        matches!(err, openswarm_gateway::LedgerError::CallsFlush { log: "calls.jsonl" }),
        "{err:?}"
    );
    assert_eq!(err.code(), "calls_flush_timeout");
    drop(hold);
    let json: Value =
        serde_json::from_str(&std::fs::read_to_string(env.dir.join("ledger.json")).unwrap())
            .unwrap();
    assert_eq!(json["complete"], true, "the run is sealed regardless: {json}");
}
