//! Real gateway HTTP/body-off capture. No provider/model calls or archive schema involved.
mod common;

use std::{
    sync::mpsc::TryRecvError,
    time::{Duration, Instant},
};

use bytes::Bytes;
use common::*;
use http_body_util::BodyExt;
use hyper::StatusCode;
use openswarm_gateway::{
    bodies::BODIES,
    capture::{
        Capture, CaptureError, CaptureReceiver, Coordinates, Observation, Outcome, RefusalStage,
        RequestObservation,
    },
    Faults,
};
use openswarm_proto::{
    benchmark_decision::{Error, Observed, ProfileVerdict, ServedTier, MAX_RESPONSE_BYTES},
    benchmark_recipe,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};

const MODEL: &str = "capture-model";

fn pin() -> [u8; 32] {
    Sha256::digest(serde_json::to_vec(&benchmark_recipe::descriptor()).unwrap()).into()
}
fn channel(capacity: usize) -> (Capture, CaptureReceiver) {
    Capture::channel(MODEL, "local", 10, pin(), capacity).unwrap()
}
fn config(up: &str) -> String {
    json!({"mode":"openai", "key_file":"KEYFILE", "upstream":up, "models":[MODEL],
        "agent":{"max_output_tokens":128}, "record_bodies":false, "timeout_s":2.0,
        "drain_s":1.0})
    .to_string()
}
fn request() -> Value {
    benchmark_recipe::request(MODEL, 1, 1, 1, 0)
}
fn response() -> String {
    json!({"model":MODEL, "status":"completed", "service_tier":"default",
        "usage":{"input_tokens":10,"output_tokens":3,"output_tokens_details":{"reasoning_tokens":0}},
        "output":[{"type":"message","content":[{"type":"output_text","text":"not a permutation"}]}]}).to_string()
}
fn reply(body: String) -> Behaviour {
    Behaviour::Reply { status: 200, content_type: "application/json", chunks: vec![body] }
}
async fn configured(up: &str, capture: &Capture) -> Env {
    gateway_with_capture(&config(up), Faults::default(), Some(capture.clone())).await
}

/// The receiver owns synchronous bounded decoding on a joined blocking worker, never a request
/// executor. Its wait is finite even if a production terminal guard regresses.
async fn next(receiver: CaptureReceiver) -> (CaptureReceiver, Observation) {
    tokio::task::spawn_blocking(move || {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match receiver.try_next() {
                Ok(observation) => return (receiver, observation),
                Err(TryRecvError::Empty) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(1))
                }
                other => panic!("terminal capture unavailable: {other:?}"),
            }
        }
    })
    .await
    .unwrap()
}
async fn queued(c: &Capture, count: u64) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while c.counters().queued < count {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("terminal queued before deadline");
}

#[tokio::test]
async fn body_off_matches_actual_post_policy_bytes_and_keeps_trusted_identity() {
    let raw = response();
    let up = upstream(reply(raw.clone())).await;
    let (capture, receiver) = channel(2);
    let mut env = configured(&up.url, &capture).await;
    let mut guest = request();
    guest["service_tier"] = json!("auto");
    guest["store"] = json!(true);
    guest["max_output_tokens"] = json!(200);
    let (status, bytes) = env
        .call("POST", "/v1/responses", &env.tagged_as("local/agent-1", "req-a"), guest.to_string())
        .await;
    assert_eq!((status, bytes), (StatusCode::OK, Bytes::from(raw)));
    let booked = env.next_booked().await;
    let (_receiver, observation) = next(receiver).await;
    assert_eq!(up.seen.lock().unwrap()[0].body, request());
    assert_eq!(observation.agent, "local/agent-1");
    assert_eq!(observation.request, "req-a");
    assert_eq!(observation.call, booked.call);
    assert_eq!(
        observation.request_comparison,
        RequestObservation::Match(Coordinates { agent: 1, episode: 1, decision: 1, retry: 0 })
    );
    assert_eq!(
        observation.outcome,
        Outcome::Response { complete: true, sse: false, overflow: false }
    );
    assert_eq!(observation.profile.verdict, ProfileVerdict::Match);
    assert_eq!(observation.profile.served_tier, Observed::Value(ServedTier::Default));
    assert_eq!(observation.settlement_journaled, Some(true));
    assert!(!env.dir.join(BODIES).exists());
    let public = env.public_lines();
    assert_eq!(public.len(), 2);
    assert_eq!(public[0]["phase"], "dispatched");
    assert_eq!(public[1]["phase"], "settled");
    for line in public {
        assert_eq!(line["call"].as_u64(), observation.call);
        assert_eq!(line["agent"], observation.agent);
        assert_eq!(line["request"], observation.request);
        assert_eq!(line["ns"], "local");
    }
    let safe = format!("{observation:?}");
    for sensitive in [KEY, "dummy-guest-key", "not a permutation", "Order the ten Echo"] {
        assert!(!safe.contains(sensitive));
    }
    assert_eq!(capture.counters().occupied_slots, 0);
    env.gw.shutdown().await.unwrap();
}

#[tokio::test]
async fn identity_and_request_mismatches_remain_observations_not_request_refusals() {
    let up = upstream(reply(response())).await;
    let (capture, mut receiver) = channel(2);
    let env = configured(&up.url, &capture).await;
    let mut cases = vec![
        ("other/agent-1", request()),
        ("local/agent-01", request()),
        ("local/agent-2", request()),
    ];
    for (field, value) in [
        ("reasoning", json!({"effort":"low"})),
        ("temperature", json!(0.2)),
        ("input", json!("different prompt")),
    ] {
        let mut r = request();
        r[field] = value;
        cases.push(("local/agent-1", r));
    }
    for (agent, r) in cases {
        let (st, _) = env.call("POST", "/v1/responses", &env.tagged(agent), r.to_string()).await;
        assert_eq!(st, StatusCode::OK);
        let observation;
        (receiver, observation) = next(receiver).await;
        assert_eq!(observation.agent, agent);
        assert_eq!(observation.request_comparison, RequestObservation::Mismatch);
        assert_eq!(observation.profile.verdict, ProfileVerdict::Match);
    }
    env.gw.shutdown().await.unwrap();
}

#[tokio::test]
async fn raw_profile_parse_does_not_normalize_duplicates_or_malformed_numbers() {
    let up = upstream(reply(response())).await;
    let (capture, mut receiver) = channel(2);
    let env = configured(&up.url, &capture).await;
    let valid = response();
    let cases = [
        (
            valid
                .replace("\"reasoning_tokens\":0", "\"reasoning_tokens\":0,\"reasoning_tokens\":0"),
            ProfileVerdict::Unavailable(Error::Duplicate),
        ),
        (
            valid.replace("\"reasoning_tokens\":0", "\"reasoning_tokens\":true"),
            ProfileVerdict::Mismatch,
        ),
        (
            valid.replace("\"reasoning_tokens\":0", "\"reasoning_tokens\":-0"),
            ProfileVerdict::Mismatch,
        ),
        (
            valid.replace("\"reasoning_tokens\":0", "\"reasoning_tokens\":0e0"),
            ProfileVerdict::Mismatch,
        ),
        (valid.replace("\"default\"", "\"priority\""), ProfileVerdict::Mismatch),
    ];
    for (raw, expected) in cases {
        *up.behaviour.lock().unwrap() = reply(raw.clone());
        let (st, got) = env
            .call("POST", "/v1/responses", &env.tagged("local/agent-1"), request().to_string())
            .await;
        assert_eq!((st, got), (StatusCode::OK, Bytes::from(raw)));
        let observation;
        (receiver, observation) = next(receiver).await;
        assert_eq!(observation.profile.verdict, expected);
    }
    assert!(!env.dir.join(BODIES).exists());
    env.gw.shutdown().await.unwrap();
}

#[tokio::test]
async fn response_cap_never_decodes_a_valid_prefix_or_truncates_the_guest() {
    let mut raw = response();
    raw.push_str(&" ".repeat(MAX_RESPONSE_BYTES + 1 - raw.len()));
    let up = upstream(reply(raw.clone())).await;
    let (capture, receiver) = channel(1);
    let env = configured(&up.url, &capture).await;
    let (st, got) = env
        .call("POST", "/v1/responses", &env.tagged("local/agent-1"), request().to_string())
        .await;
    assert_eq!((st, got), (StatusCode::OK, Bytes::from(raw)));
    let (_receiver, observation) = next(receiver).await;
    assert_eq!(
        observation.outcome,
        Outcome::Response { complete: true, sse: false, overflow: true }
    );
    assert_eq!(observation.profile.verdict, ProfileVerdict::Unavailable(Error::Size));
    assert_eq!(capture.counters().occupied_slots, 0);
    env.gw.shutdown().await.unwrap();
}

#[tokio::test]
async fn queued_and_inflight_jobs_hold_slots_and_receiver_drop_counts_loss() {
    let up = upstream(Behaviour::Stall).await;
    let (capture, receiver) = channel(1);
    let env = configured(&up.url, &capture).await;
    let headers = env.tagged("local/agent-1");
    let first = env.open("POST", "/v1/responses", &headers, request().to_string().into());
    // A real request reaches the upstream and is held there while the second request proceeds.
    let second = async {
        tokio::time::timeout(Duration::from_secs(5), async {
            while up.seen.lock().unwrap().is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(capture.counters().occupied_slots, 1);
        *up.behaviour.lock().unwrap() = reply(response());
        let (st, _) = env
            .call(
                "POST",
                "/v1/responses",
                &env.tagged("local/agent-2"),
                benchmark_recipe::request(MODEL, 2, 1, 1, 0).to_string(),
            )
            .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(capture.counters().capacity_lost, 1);
    };
    let (first, ()) = tokio::join!(first, second);
    assert_eq!(first.resp.status(), StatusCode::GATEWAY_TIMEOUT);
    let _ = first.resp.into_body().collect().await.unwrap();
    queued(&capture, 1).await;
    assert_eq!(capture.counters().occupied_slots, 1, "queue still owns raw-buffer permit");
    drop(receiver);
    assert_eq!(capture.counters().occupied_slots, 0);
    assert_eq!(capture.counters().abandoned_jobs, 1);
    assert!(capture.counters().receiver_closed);
    // Unknown usage from the timeout is charged and counted, and the next call is admitted;
    // capture has recorded its own disconnected loss.
    let (st, _) = env
        .call("POST", "/v1/responses", &env.tagged("local/agent-1"), request().to_string())
        .await;
    assert_ne!(st, StatusCode::CONFLICT);
    assert_eq!(capture.counters().disconnected_lost, 1);
    assert!(!env.gw.shutdown().await.unwrap().reconciled);
}

#[tokio::test]
async fn refusals_are_before_dispatch_and_never_claim_a_call_id() {
    let up = upstream(reply(response())).await;
    let (capture, mut receiver) = channel(2);
    let mut cfg: Value = serde_json::from_str(&config(&up.url)).unwrap();
    cfg["ledger"] = json!({"max_calls":1});
    let env = gateway_with_capture(&cfg.to_string(), Faults::default(), Some(capture)).await;
    let mut wrong_model = request();
    wrong_model["model"] = json!("not-allowed");
    let mut tools = request();
    tools["tools"] = json!([{"type":"web_search"}]);
    for (body, stage, status) in [
        ("{broken".to_string(), RefusalStage::Prepare, StatusCode::BAD_REQUEST),
        (wrong_model.to_string(), RefusalStage::Model, StatusCode::FORBIDDEN),
        (tools.to_string(), RefusalStage::Policy, StatusCode::BAD_REQUEST),
    ] {
        let (st, _) = env.call("POST", "/v1/responses", &env.tagged("local/agent-1"), body).await;
        assert_eq!(st, status);
        let observation;
        (receiver, observation) = next(receiver).await;
        assert_eq!(observation.outcome, Outcome::Refused(stage));
        assert_eq!(observation.call, None);
        assert_eq!(observation.profile.verdict, ProfileVerdict::Unavailable(Error::NoBody));
    }
    assert!(up.seen.lock().unwrap().is_empty());
    let (st, _) = env
        .call("POST", "/v1/responses", &env.tagged("local/agent-1"), request().to_string())
        .await;
    assert_eq!(st, StatusCode::OK);
    let (receiver, _) = next(receiver).await;
    let (st, _) = env
        .call("POST", "/v1/responses", &env.tagged("local/agent-1"), request().to_string())
        .await;
    assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE);
    let (_, observation) = next(receiver).await;
    assert_eq!(observation.outcome, Outcome::Refused(RefusalStage::Admission));
    assert_eq!(observation.call, None);
    assert_eq!(up.seen.lock().unwrap().len(), 1);
    env.gw.shutdown().await.unwrap();
}

#[tokio::test]
async fn gateway_task_cancellation_retains_unknown_terminal_and_ledger_backstop() {
    let up = upstream(Behaviour::Stall).await;
    let (capture, receiver) = channel(1);
    let env = configured(&up.url, &capture).await;
    let headers = env.tagged("local/agent-1");
    let call = env.open("POST", "/v1/responses", &headers, request().to_string().into());
    let cancel = async {
        tokio::time::timeout(Duration::from_secs(5), async {
            while up.seen.lock().unwrap().is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        env.gw.test_abort_calls();
    };
    let (conn, ()) = tokio::join!(call, cancel);
    assert_eq!(conn.resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let _ = conn.resp.into_body().collect().await.unwrap();
    let (_, observation) = next(receiver).await;
    assert_eq!(observation.outcome, Outcome::Cancelled);
    assert!(observation.call.is_some());
    assert_eq!(observation.settlement_journaled, None);
    assert_eq!(observation.profile.verdict, ProfileVerdict::Unavailable(Error::Transport));
    env.wait_settled().await;
    assert!(env.summary().unknown_settlements > 0);
    assert!(!env.gw.shutdown().await.unwrap().reconciled);
}

#[tokio::test]
async fn head_failures_and_mock_are_not_live_response_proof() {
    for (behaviour, expected, status) in [
        (Behaviour::CloseAfterRead, Outcome::HeadFailure, StatusCode::BAD_GATEWAY),
        (Behaviour::Stall, Outcome::HeadTimeout, StatusCode::GATEWAY_TIMEOUT),
    ] {
        let up = upstream(behaviour).await;
        let (capture, receiver) = channel(1);
        let env = configured(&up.url, &capture).await;
        let (st, _) = env
            .call("POST", "/v1/responses", &env.tagged("local/agent-1"), request().to_string())
            .await;
        assert_eq!(st, status);
        let (_, observation) = next(receiver).await;
        assert_eq!(observation.outcome, expected);
        assert_eq!(observation.profile.verdict, ProfileVerdict::Unavailable(Error::Transport));
        assert_eq!(observation.settlement_journaled, Some(true));
        assert!(!env.gw.shutdown().await.unwrap().reconciled);
    }
    let (capture, receiver) = channel(1);
    let env = gateway_with_capture(
        r#"{"mode":"mock","agent":{"max_output_tokens":128}}"#,
        Faults::default(),
        Some(capture),
    )
    .await;
    let (st, _) = env
        .call("POST", "/v1/responses", &env.tagged("local/agent-1"), request().to_string())
        .await;
    assert_eq!(st, StatusCode::OK);
    let (_, observation) = next(receiver).await;
    assert_eq!(observation.outcome, Outcome::Mock);
    assert_eq!(observation.profile.verdict, ProfileVerdict::Unavailable(Error::Configuration));
    env.gw.shutdown().await.unwrap();
}

/// A deliberately truncated real HTTP response, with an owned task and bounded I/O. Dropping the
/// fixture aborts its listener even if a test assertion fails.
struct Truncated {
    url: String,
    task: tokio::task::JoinHandle<()>,
}
impl Drop for Truncated {
    fn drop(&mut self) {
        self.task.abort();
    }
}
impl Truncated {
    async fn new(status: u16) -> Self {
        Self::with_body(status, response()).await
    }
    async fn with_body(status: u16, raw: String) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            tokio::time::timeout(Duration::from_secs(5),async move {
                let (mut socket,_) = listener.accept().await.unwrap();
                let mut request=Vec::new();
                loop {
                    let mut block=[0;2048];
                    let n=socket.read(&mut block).await.unwrap();
                    assert!(n>0 && request.len()+n<=8192);
                    request.extend_from_slice(&block[..n]);
                    if let Some(end)=request.windows(4).position(|w|w==b"\r\n\r\n") {
                        let header=std::str::from_utf8(&request[..end]).unwrap();
                        let len=header.lines().find_map(|line| {
                            let (name,value)=line.split_once(':')?;
                            name.eq_ignore_ascii_case("content-length").then(||value.trim().parse::<usize>().unwrap())
                        }).unwrap();
                        if request.len()>=end+4+len {break;}
                    }
                }
                let bytes=format!("HTTP/1.1 {status} fixture\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{raw}",raw.len()+100);
                socket.write_all(bytes.as_bytes()).await.unwrap();
                socket.shutdown().await.unwrap();
            }).await.unwrap();
        });
        Self { url, task }
    }
    async fn join(&mut self) {
        (&mut self.task).await.unwrap();
    }
}

#[tokio::test]
async fn truncated_transport_never_promotes_valid_prefix_or_synthetic_error_body() {
    for status in [200, 400] {
        let mut upstream = Truncated::new(status).await;
        let (capture, receiver) = channel(1);
        let env = configured(&upstream.url, &capture).await;
        let c = env
            .open(
                "POST",
                "/v1/responses",
                &env.tagged("local/agent-1"),
                request().to_string().into(),
            )
            .await;
        assert_eq!(c.resp.status().as_u16(), status);
        let body = c.resp.into_body().collect().await;
        if status == 200 {
            assert!(body.is_err());
        } else {
            assert_eq!(
                body.unwrap().to_bytes(),
                Bytes::from_static(b"{\"error\":{\"message\":\"upstream error body unreadable\"}}")
            );
        }
        let (_, observation) = next(receiver).await;
        assert_eq!(
            observation.outcome,
            Outcome::Response { complete: false, sse: false, overflow: false }
        );
        assert_eq!(observation.profile.verdict, ProfileVerdict::Unavailable(Error::Transport));
        assert!(!env.dir.join(BODIES).exists());
        upstream.join().await;
        let _ = env.gw.shutdown().await;
    }
}

#[test]
fn capture_requires_exact_descriptor_and_finite_capacity() {
    assert!(matches!(Capture::channel(MODEL, "local", 10, pin(), 0), Err(CaptureError::Capacity)));
    assert!(matches!(Capture::channel(MODEL, "local", 10, pin(), 65), Err(CaptureError::Capacity)));
    for (model, namespace, agents, hash) in [
        (MODEL, "local", 10, [0; 32]),
        (MODEL, "other/local", 10, pin()),
        ("", "local", 10, pin()),
        (MODEL, "local", 101, pin()),
    ] {
        assert!(matches!(
            Capture::channel(model, namespace, agents, hash, 1),
            Err(CaptureError::Pin)
        ));
    }
}

#[tokio::test]
async fn actual_allowed_requested_model_cannot_be_replaced_by_the_pin() {
    let up = upstream(reply(response())).await;
    let (capture, receiver) = channel(1);
    let mut cfg: Value = serde_json::from_str(&config(&up.url)).unwrap();
    cfg["models"] = json!([MODEL, "another-allowed-model"]);
    let env = gateway_with_capture(&cfg.to_string(), Faults::default(), Some(capture)).await;
    let mut wrong = request();
    wrong["model"] = json!("another-allowed-model");
    let (st, _) =
        env.call("POST", "/v1/responses", &env.tagged("local/agent-1"), wrong.to_string()).await;
    assert_eq!(st, StatusCode::OK);
    let (_, observation) = next(receiver).await;
    assert_eq!(observation.request_comparison, RequestObservation::Mismatch);
    assert_eq!(observation.requested_model_matches, Observed::Value(false));
    assert_eq!(observation.profile.verdict, ProfileVerdict::Unavailable(Error::Model));
    assert_eq!(up.seen.lock().unwrap()[0].body["model"], "another-allowed-model");
    env.gw.shutdown().await.unwrap();
}

#[tokio::test]
async fn truncation_and_existing_error_body_limit_preserve_transport_failure() {
    let mut large = response();
    large.push_str(&" ".repeat(MAX_RESPONSE_BYTES + 1 - large.len()));
    let mut truncated = Truncated::with_body(200, large.clone()).await;
    let (capture, receiver) = channel(1);
    let env = configured(&truncated.url, &capture).await;
    let conn = env
        .open("POST", "/v1/responses", &env.tagged("local/agent-1"), request().to_string().into())
        .await;
    assert!(conn.resp.into_body().collect().await.is_err());
    let (_, observation) = next(receiver).await;
    assert_eq!(
        observation.outcome,
        Outcome::Response { complete: false, sse: false, overflow: true }
    );
    assert_eq!(observation.profile.verdict, ProfileVerdict::Unavailable(Error::Transport));
    truncated.join().await;
    let _ = env.gw.shutdown().await;

    let up = upstream(Behaviour::Reply {
        status: 400,
        content_type: "application/json",
        chunks: vec![large.clone()],
    })
    .await;
    let (capture, receiver) = channel(1);
    let env = configured(&up.url, &capture).await;
    let (st, got) = env
        .call("POST", "/v1/responses", &env.tagged("local/agent-1"), request().to_string())
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(
        got,
        Bytes::from_static(b"{\"error\":{\"message\":\"upstream error body unreadable\"}}")
    );
    let (_, observation) = next(receiver).await;
    // The existing error-body limit is smaller than the capture cap. Its failed collect cannot
    // manufacture complete raw response evidence from the fallback body.
    assert_eq!(
        observation.outcome,
        Outcome::Response { complete: false, sse: false, overflow: false }
    );
    assert_eq!(observation.profile.verdict, ProfileVerdict::Unavailable(Error::Transport));
    let _ = env.gw.shutdown().await;
}

#[tokio::test]
async fn connect_and_sse_are_explicit_without_raw_content_in_observations() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    drop(listener);
    let (capture, receiver) = channel(1);
    let env = configured(&url, &capture).await;
    let (st, _) = env
        .call("POST", "/v1/responses", &env.tagged("local/agent-1"), request().to_string())
        .await;
    assert_eq!(st, StatusCode::BAD_GATEWAY);
    let (_, observation) = next(receiver).await;
    assert_eq!(observation.outcome, Outcome::ConnectFailure);
    assert_eq!(observation.profile.verdict, ProfileVerdict::Unavailable(Error::Transport));
    assert!(!env.gw.shutdown().await.unwrap().reconciled);

    let chunks = sse(&[(
        "response.completed",
        json!({"type":"response.completed", "response":{"usage":{"input_tokens":10,"output_tokens":3}}}),
    )]);
    let up =
        upstream(Behaviour::Reply { status: 200, content_type: "text/event-stream", chunks }).await;
    let (capture, receiver) = channel(1);
    let env = configured(&up.url, &capture).await;
    let mut streaming = request();
    streaming["stream"] = json!(true);
    let (st, _) = env
        .call("POST", "/v1/responses", &env.tagged("local/agent-1"), streaming.to_string())
        .await;
    assert_eq!(st, StatusCode::OK);
    let (_, observation) = next(receiver).await;
    assert_eq!(
        observation.outcome,
        Outcome::Response { complete: true, sse: true, overflow: false }
    );
    assert_eq!(observation.profile.verdict, ProfileVerdict::Unavailable(Error::Configuration));
    env.gw.shutdown().await.unwrap();
}

#[tokio::test]
async fn cancellation_after_response_head_never_decodes_a_partial_body() {
    let up = upstream(Behaviour::Gated {
        head: "data: partial\n\n".into(),
        go: std::sync::Arc::new(tokio::sync::Notify::new()),
        tail: vec![response()],
    })
    .await;
    let (capture, receiver) = channel(1);
    let env = configured(&up.url, &capture).await;
    let conn = env
        .open("POST", "/v1/responses", &env.tagged("local/agent-1"), request().to_string().into())
        .await;
    assert_eq!(conn.resp.status(), StatusCode::OK);
    let mut body = conn.resp.into_body();
    let first =
        tokio::time::timeout(Duration::from_secs(5), body.frame()).await.unwrap().unwrap().unwrap();
    assert_eq!(first.into_data().unwrap(), Bytes::from_static(b"data: partial\n\n"));
    env.gw.test_abort_calls();
    let (_, observation) = next(receiver).await;
    assert_eq!(observation.status, Some(200));
    assert_eq!(observation.outcome, Outcome::Cancelled);
    assert_eq!(observation.profile.verdict, ProfileVerdict::Unavailable(Error::Transport));
    assert_eq!(observation.settlement_journaled, None);
    env.wait_settled().await;
    assert!(!env.gw.shutdown().await.unwrap().reconciled);
}
