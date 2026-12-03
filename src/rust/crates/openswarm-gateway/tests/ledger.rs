//! The ledger's test plan (docs/RUST_ACCOUNTING.md "Test plan"), T1–T24 as far as one Mac runs
//! them: in-process crashes at each transition through the post-sync hooks, a fake upstream, fault
//! injection for write/sync/enqueue, concurrent exhaustion under a delayed sync, ownership, limits,
//! the admin socket. Native-only rows are `#[ignore]` with a printed reason.

mod common;

use std::{
    os::unix::fs::PermissionsExt,
    sync::{atomic::AtomicBool, Arc},
    time::Duration,
};

use bytes::Bytes;
use common::*;
use http_body_util::BodyExt;
use hyper::StatusCode;
use openswarm_gateway::{
    journal::{BlockWhy, Outcome, Record},
    ledger::CrashPoint,
    safeopen::Owner,
    Config, Faults, Gateway, LedgerError,
};
use serde_json::{json, Value};
use tokio::sync::Notify;

fn config(up: &str, extra: &str) -> String {
    format!(
        r#"{{"mode":"openai","key_file":"KEYFILE","upstream":"{up}","models":["gpt-5"],
            "agent":{{"max_output_tokens":1000{extra}}},"drain_s":2,"timeout_s":2}}"#
    )
}

fn with_top(cfg: &str, top: &str) -> String {
    cfg.replacen('{', &format!("{{{top}"), 1)
}

/// A reply with usage: 1000 input (200 cached), 300 output.
fn usage_reply() -> Behaviour {
    Behaviour::Reply {
        status: 200,
        content_type: "application/json",
        chunks: vec![
            r#"{"id":"r1","object":"response","output":[],"usage":{"input_tokens":1000,"input_tokens_details":{"cached_tokens":200},"output_tokens":300}}"#.into(),
        ],
    }
}

fn usage_with(input: Value, output: Value) -> Behaviour {
    Behaviour::Reply {
        status: 200,
        content_type: "application/json",
        chunks: vec![
            json!({"id":"r1","object":"response","output":[],"usage":{"input_tokens":input,"output_tokens":output}})
                .to_string(),
        ],
    }
}

const BODY: &str = r#"{"model":"gpt-5","input":"hi"}"#;

async fn call(env: &Env, agent: &str) -> (StatusCode, Bytes) {
    env.call("POST", "/v1/responses", &env.tagged(agent), BODY).await
}

/// The rewritten body the upstream last saw: what the reservation was over.
fn sent_len(up: &Upstream) -> usize {
    serde_json::to_vec(&up.seen.lock().unwrap().last().unwrap().body).unwrap().len()
}

// T1–T3, T4, T13 (block line deleted), T23 (crash after fsync before reply)
#[tokio::test]
async fn kill_at_each_transition_never_frees_a_forwarded_call() {
    for (point, forwarded) in [
        (CrashPoint::AdmitSynced, false),
        (CrashPoint::Forwarded, true),
        (CrashPoint::Response, true),
        (CrashPoint::Settle, true),
    ] {
        // A gated reply: the response head arrives (and its record syncs) before the usage does.
        let go = Arc::new(Notify::new());
        let head = "event: response.created\ndata: {\"type\":\"response.created\"}\n\n".to_string();
        let tail = vec!["event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":10,\"output_tokens\":5}}}\n\n".to_string()];
        let up = upstream(Behaviour::Gated { head, go: go.clone(), tail }).await;
        let cfg = config(&up.url, "");
        let mut env =
            gateway_with(&cfg, Faults { crash_after: Some(point), ..Faults::default() }).await;
        let body = r#"{"model":"gpt-5","stream":true,"input":"hi"}"#;
        let c = env.open("POST", "/v1/responses", &env.tagged("local/a"), body.into()).await;
        if point == CrashPoint::AdmitSynced {
            assert_eq!(
                c.resp.status(),
                StatusCode::SERVICE_UNAVAILABLE,
                "{point:?}: the guest is not answered"
            );
        } else {
            assert_eq!(c.resp.status(), StatusCode::OK, "{point:?}");
        }
        if forwarded && point != CrashPoint::Forwarded {
            // The response record must be on disk before the usage arrives, or both land in one
            // batch.
            tokio::time::timeout(Duration::from_secs(10), async {
                while !env.kinds().contains(&"response".to_string()) &&
                    env.gw.ledger().failure().is_none()
                {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .unwrap();
        }
        go.notify_one();
        let _ = c.resp.into_body().collect().await;
        assert_eq!(up.seen.lock().unwrap().len(), usize::from(forwarded), "{point:?}: forwarded?");
        // The simulated kill: the actor closes its files once the hooked batch is synced.
        tokio::time::timeout(Duration::from_secs(10), async {
            while env.gw.ledger().failure().is_none() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{point:?}: the crash hook fired"));
        let before = env.kinds();
        let est_in = input_bound(&env.cfg(), sent_len_or(&up, body));
        // The dead owner wrote nothing more; a new owner replays and recovers.
        env.reopen(Faults::default(), &cfg).await;
        let s = env.summary();
        let kinds = env.kinds();
        if point == CrashPoint::Settle {
            assert!(s.reconciled && !s.blocked && !s.sealed && !s.complete, "{point:?}: {s:?}");
            assert_eq!(&kinds[before.len()..], ["open"], "{point:?}: nothing to recover");
            // T4: the settle was durable but the spend line was not; the reopen backfilled it
            // exactly once.
            let lines = env.spend_lines();
            assert_eq!(lines.len(), 1, "{point:?}");
            assert_eq!(lines[0].basis, "usage");
            env.restart().await;
            assert_eq!(env.spend_lines().len(), 1, "no duplicate on a second restart");
        } else {
            assert_eq!(&kinds[before.len()..], ["open", "settle", "block"], "{point:?}");
            assert_eq!((s.uncertain_settlements, s.held_reservations), (1, 0), "{point:?}");
            assert!(s.blocked && !s.complete && !s.reconciled, "{point:?}");
            if point == CrashPoint::Response {
                assert!(
                    before.contains(&"response".to_string()),
                    "{point:?}: the response record was synced before the kill"
                );
            }
            let (st, b) = call(&env, "local/a").await;
            assert_eq!(
                (st, Env::code(&b).as_str()),
                (StatusCode::CONFLICT, "run_blocked"),
                "{point:?}"
            );
            let last = env.next_booked().await;
            assert_eq!(last.basis, "refused");
            let uncertain = env
                .spend_lines()
                .into_iter()
                .find(|l| l.basis == "uncertain")
                .expect("a spend line for the recovered call");
            assert_eq!(uncertain.input_tokens, est_in);
        }
        // T13: a journal edited to drop a block is refused by the reopen and by verify alike.
        if point == CrashPoint::Forwarded {
            assert!(env.gw.shutdown().await.is_ok(), "a reopened run seals cleanly");
            let text = env.journal_text();
            // Without its seal (as a crashed owner leaves it) and without the block line.
            let edited: String = text
                .lines()
                .filter(|l| !l.contains("\"kind\":\"block\"") && !l.contains("\"kind\":\"seal\""))
                .map(|l| format!("{l}\n"))
                .collect();
            std::fs::write(&env.ledger, edited).unwrap();
            let err = env.open_again(Faults::default()).await.unwrap_err().to_string();
            assert!(err.contains("invalid journal") && err.contains("lacks its block"), "{err}");
            assert!(matches!(env.verify(), Err(LedgerError::InvalidJournal { .. })));
        }
    }
}

/// The reservation is over the rewritten body (model, stream, input, the clamped output bound,
/// store:false): what the upstream saw when the call was forwarded, else rebuilt the way the
/// gateway rewrites it.
fn sent_len_or(up: &Upstream, body: &str) -> usize {
    if up.seen.lock().unwrap().is_empty() {
        let mut v: Value = serde_json::from_str(body).unwrap();
        v["max_output_tokens"] = json!(1000);
        v["store"] = json!(false);
        serde_json::to_vec(&v).unwrap().len()
    } else {
        sent_len(up)
    }
}

// T5: lost replies and a connect-classified error after a durable dispatch; no dispatch is ever
// sent twice.
#[tokio::test]
async fn lost_replies_retain_token_estimates_and_the_run_goes_on() {
    for behaviour in [
        Behaviour::CloseAfterRead,
        Behaviour::Reply {
            status: 200,
            content_type: "text/event-stream",
            chunks: vec!["data: {\"type\":\"response.output_text.delta\"}\n\n".into()],
        },
    ] {
        let up = upstream(behaviour).await;
        let mut env = gateway(&config(&up.url, "")).await;
        let (st, _) = call(&env, "local/a").await;
        assert!(st == StatusCode::BAD_GATEWAY || st == StatusCode::OK, "{st}");
        let s = env.next_booked().await;
        let est_in = input_bound(&env.cfg(), sent_len(&up));
        assert_eq!((s.basis.as_str(), s.input_tokens), ("reservation", est_in));
        assert_eq!(up.seen.lock().unwrap().len(), 1, "exactly one request per call");
        let sum = env.summary();
        assert!(
            !sum.blocked && sum.unknown_settlements == 1 && sum.held_reservations == 0,
            "{sum:?}"
        );
        // Unknown usage is charged and counted; the next call is admitted, not refused.
        let (st, _) = call(&env, "local/a").await;
        assert_ne!(st, StatusCode::CONFLICT, "the run goes on after unknown usage");
        env.next_booked().await;
        let sum = env.summary();
        assert!(!sum.blocked && sum.unknown_settlements == 2 && !sum.reconciled, "{sum:?}");
    }
    // Nothing listens: the connect error is after a durable dispatch, so it is charged, not free.
    let mut env = gateway(&config("http://127.0.0.1:1", "")).await;
    let (st, b) = call(&env, "local/a").await;
    assert_eq!((st, Env::code(&b).as_str()), (StatusCode::BAD_GATEWAY, "upstream_unreachable"));
    let s = env.next_booked().await;
    assert_eq!(s.basis, "reservation");
    assert!(s.input_tokens > 0);
    assert_eq!(env.kinds(), ["header", "open", "reserve", "dispatch", "settle"]);
}

// A provider's failure before any usage (E2E-2 run B', 2026-10-17: a 429 `insufficient_quota`
// to every call): an upstream error, settled at zero with its type, the reservation released, the
// run neither blocked nor unreconciled, the call counted as failed and in the agent's rpm window.
async fn assert_upstream_error(failing: Behaviour, status: StatusCode, error: &str) {
    let up = upstream(failing).await;
    let mut env = gateway(&config(&up.url, r#","rpm":2"#)).await;
    let (st, _) = call(&env, "local/a").await;
    assert_eq!(st, status);
    let s = env.next_booked().await;
    assert_eq!(
        (s.basis.as_str(), s.input_tokens, s.output_tokens, s.cached_tokens, s.status),
        ("upstream_error", 0, 0, 0, status.as_u16())
    );
    assert_eq!(s.error.as_deref(), Some(error));
    assert_eq!(up.seen.lock().unwrap().len(), 1, "exactly one request per call");
    let sum = env.summary();
    assert!(
        sum.reconciled &&
            !sum.blocked &&
            sum.held_reservations == 0 &&
            sum.unknown_settlements == 0 &&
            sum.calls == 1,
        "{sum:?}"
    );
    assert_eq!(env.kinds(), ["header", "open", "reserve", "dispatch", "response", "settle"]);
    let totals = env.gw.totals();
    let book = &totals["agents"]["local/a"];
    assert_eq!((book["calls"].as_u64(), book["failed"].as_u64()), (Some(1), Some(1)), "{totals}");
    assert_eq!((book["input_tokens"].as_u64(), book["open"].as_u64()), (Some(0), Some(0)));
    // Not blocked: the next call is admitted and settles at its usage; the failed call held its
    // place in the rpm window, so a third is refused.
    *up.behaviour.lock().unwrap() = usage_reply();
    let (st, _) = call(&env, "local/a").await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(env.next_booked().await.basis, "usage");
    let (st, b) = call(&env, "local/a").await;
    assert_eq!((st, Env::code(&b).as_str()), (StatusCode::TOO_MANY_REQUESTS, "rpm_exceeded"));
    assert_eq!(env.next_booked().await.basis, "refused");
    // The journal replays to the same books and report after a restart, and the run seals whole.
    let lines = env.spend_lines();
    env.restart().await;
    assert_eq!(env.spend_lines(), lines);
    assert_eq!(env.gw.totals()["agents"]["local/a"]["failed"], 1);
    let sealed = env.gw.shutdown().await.unwrap();
    assert!(sealed.complete && sealed.reconciled && sealed.spend_reconciled, "{sealed:?}");
    let text = env.journal_text();
    assert!(text.contains(&format!(
        r#""outcome":"upstream_error","input":0,"output":0,"cached":0,"status":{},"ms":"#,
        status.as_u16()
    )));
    assert!(!text.contains("credits remaining"), "never the error's message");
}

#[tokio::test]
async fn an_upstream_429_without_usage_releases_the_reservation() {
    let quota = json!({"error": {"message": "You exceeded your current quota. You have no credits remaining.",
        "type": "insufficient_quota", "param": null, "code": "insufficient_quota"}});
    let failing = Behaviour::Reply {
        status: 429,
        content_type: "application/json",
        chunks: vec![quota.to_string()],
    };
    assert_upstream_error(failing, StatusCode::TOO_MANY_REQUESTS, "insufficient_quota").await;
    // An error body that names no type: the status stands for it.
    let bare = Behaviour::Reply {
        status: 503,
        content_type: "text/plain",
        chunks: vec!["upstream overloaded".into()],
    };
    assert_upstream_error(bare, StatusCode::SERVICE_UNAVAILABLE, "http_503").await;
}

#[tokio::test]
async fn a_response_failed_stream_without_usage_releases_the_reservation() {
    let chunks = sse(&[
        (
            "response.created",
            json!({"type": "response.created", "response": {"status": "in_progress"}}),
        ),
        (
            "response.failed",
            json!({"type": "response.failed", "response": {"status": "failed",
            "error": {"code": "insufficient_quota", "message": "You have no credits remaining."},
            "usage": null}}),
        ),
    ]);
    let failing = Behaviour::Reply { status: 200, content_type: "text/event-stream", chunks };
    assert_upstream_error(failing, StatusCode::OK, "insufficient_quota").await;
    // A stream `error` event names its code beside its type.
    let chunks = sse(&[(
        "error",
        json!({"type": "error", "code": "server_error", "message": "The server had an error."}),
    )]);
    let failing = Behaviour::Reply { status: 200, content_type: "text/event-stream", chunks };
    assert_upstream_error(failing, StatusCode::OK, "server_error").await;
}

// A stream that forwarded output before failing may have been billed for it: no proof of zero
// usage, so the call keeps its reservation and blocks, as any unknown usage does.
#[tokio::test]
async fn a_failed_stream_after_output_keeps_the_reservation() {
    let chunks = sse(&[
        (
            "response.output_text.delta",
            json!({"type": "response.output_text.delta", "delta": "par"}),
        ),
        (
            "response.failed",
            json!({"type": "response.failed",
                "response": {"status": "failed", "error": {"code": "server_error"}, "usage": null}}),
        ),
    ]);
    let up =
        upstream(Behaviour::Reply { status: 200, content_type: "text/event-stream", chunks }).await;
    let mut env = gateway(&config(&up.url, "")).await;
    let (st, _) = call(&env, "local/a").await;
    assert_eq!(st, StatusCode::OK);
    let s = env.next_booked().await;
    let est_in = input_bound(&env.cfg(), sent_len(&up));
    assert_eq!((s.basis.as_str(), s.input_tokens, s.output_tokens), ("reservation", est_in, 1000));
    assert_eq!(s.error, None);
    let sum = env.summary();
    assert!(!sum.blocked && sum.unknown_settlements == 1 && !sum.reconciled, "{sum:?}");
}

// An error status that reports usage is charged at its usage, never released.
#[tokio::test]
async fn an_error_status_with_usage_is_charged_at_its_usage() {
    let body = json!({"error": {"type": "server_error", "code": "server_error"},
        "usage": {"input_tokens": 12, "output_tokens": 3}});
    let up = upstream(Behaviour::Reply {
        status: 500,
        content_type: "application/json",
        chunks: vec![body.to_string()],
    })
    .await;
    let mut env = gateway(&config(&up.url, "")).await;
    let (st, _) = call(&env, "local/a").await;
    assert_eq!(st, StatusCode::INTERNAL_SERVER_ERROR);
    let s = env.next_booked().await;
    assert_eq!(
        (s.basis.as_str(), s.input_tokens, s.output_tokens, s.status, s.error),
        ("usage", 12, 3, 500, None)
    );
    let sum = env.summary();
    assert!(sum.reconciled && !sum.blocked, "{sum:?}");
    assert_eq!(env.gw.totals()["agents"]["local/a"]["failed"], 0);
}

// T6: a provider stall past timeout_s; a hang-up before the admit sync returns is still forwarded.
#[tokio::test]
async fn provider_stall_settles_once_at_the_reservation() {
    let up = upstream(Behaviour::Stall).await;
    let mut env = gateway(&config(&up.url, "")).await;
    let t0 = std::time::Instant::now();
    let (st, b) = call(&env, "local/a").await;
    assert_eq!((st, Env::code(&b).as_str()), (StatusCode::GATEWAY_TIMEOUT, "upstream_timeout"));
    let s = env.next_booked().await;
    assert!(t0.elapsed() < Duration::from_secs(10), "within timeout_s + drain_s");
    assert_eq!(s.basis, "reservation");
    assert_eq!(env.kinds().iter().filter(|k| *k == "settle").count(), 1);

    let up = upstream(usage_reply()).await;
    let mut env = gateway_with(
        &config(&up.url, ""),
        Faults { sync_delay: Duration::from_millis(300), ..Faults::default() },
    )
    .await;
    let c = env.open("POST", "/v1/responses", &env.tagged("local/a"), BODY.into()).await;
    drop(c.resp);
    c.task.abort();
    let s = env.next_booked().await;
    assert_eq!(s.basis, "usage", "the hang-up before the sync returned did not cancel the call");
    assert_eq!(up.seen.lock().unwrap().len(), 1);
}

// T7: concurrent calls under a delayed sync: there are no money caps, so every call is admitted and
// booked, and every journal prefix replays with a contiguous seq.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_calls_under_delayed_sync_are_all_admitted() {
    let up = upstream(usage_reply()).await;
    let cfg = config(&up.url, "");
    let env = Arc::new(
        gateway_with(&cfg, Faults { sync_delay: Duration::from_millis(50), ..Faults::default() })
            .await,
    );
    let mut tasks = Vec::new();
    for _ in 0..50 {
        let env = env.clone();
        tasks.push(tokio::spawn(async move { call(&env, "local/a").await }));
    }
    for t in tasks {
        let (st, b) = t.await.unwrap();
        assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&b));
    }
    env.wait_settled().await;
    let kinds = env.kinds();
    assert_eq!(kinds.iter().filter(|k| *k == "reserve").count(), 50);
    let text = env.journal_text();
    let lines: Vec<&str> = text.lines().collect();
    for n in 1..=lines.len() {
        let prefix: String = lines[..n].iter().map(|l| format!("{l}\n")).collect();
        let r = openswarm_gateway::journal::replay(prefix.as_bytes(), 4096).unwrap();
        assert_eq!(r.last_seq, n as u64 - 1);
    }
    let s = env.summary();
    assert!(s.reconciled && s.held_reservations == 0 && !s.blocked && s.calls == 50, "{s:?}");
}

// T8: retries of one request id are separate calls, each recorded.
#[tokio::test]
async fn retries_are_separate_calls() {
    let up = upstream(usage_reply()).await;
    let mut env = gateway(&config(&up.url, "")).await;
    let h = env.tagged_as("local/a", "req-same");
    let mut input_tokens = 0;
    for _ in 0..3 {
        let (st, _) = env.call("POST", "/v1/responses", &h, BODY).await;
        assert_eq!(st, StatusCode::OK);
        let s = env.next_booked().await;
        assert_eq!(s.request, "req-same");
        input_tokens += s.input_tokens;
    }
    let s = env.summary();
    assert_eq!(s.calls, 3);
    assert_eq!(env.gw.totals()["agents"]["local/a"]["input_tokens"], input_tokens);
    assert_eq!(env.kinds().iter().filter(|k| *k == "settle").count(), 3);
}

// T9: invalid usage stays unknown; valid usage above the estimate is recorded without clipping.
#[tokio::test]
async fn invalid_and_over_reservation_usage() {
    for (input, output) in [
        (json!(-5), json!(1)),
        (json!(1.5), json!(1)),
        (json!(0), json!(0)),
        (json!(u64::MAX), json!(u64::MAX)),
    ] {
        let up = upstream(usage_with(input.clone(), output.clone())).await;
        let mut env = gateway(&config(&up.url, "")).await;
        let (st, body) = call(&env, "local/a").await;
        assert_eq!(st, StatusCode::OK);
        assert!(String::from_utf8_lossy(&body).contains("usage"), "the body passes unchanged");
        let s = env.next_booked().await;
        assert_eq!(s.basis, "reservation", "{input} {output}");
        let sum = env.summary();
        assert!(!sum.blocked && sum.unknown_settlements == 1, "{input} {output}: {sum:?}");
    }
    let up = upstream(usage_with(json!(10_000_000), json!(1000))).await;
    let mut env = gateway(&config(&up.url, "")).await;
    let (st, _) = call(&env, "local/a").await;
    assert_eq!(st, StatusCode::OK);
    let s = env.next_booked().await;
    assert_eq!((s.basis.as_str(), s.input_tokens), ("usage", 10_000_000), "never clipped");
    // Usage above the input estimate is retained as reported; it is not a monetary limit.
    let kinds = env.kinds();
    assert_eq!(kinds.last().map(String::as_str), Some("settle"));
    let sum = env.summary();
    assert!(!sum.blocked && sum.reconciled && sum.budget_violations == 0, "{sum:?}");
    let (st, _) = call(&env, "local/a").await;
    assert_eq!(st, StatusCode::OK, "the run goes on");
    let (_, status) = env.admin("GET", "/status").await;
    assert_eq!(status["summary"]["budgetViolations"], 0);
}

// T10, T23: journal faults: a failed append, a partial append, a failed sync; nothing is forwarded
// unaccounted.
#[tokio::test]
async fn journal_faults_stop_admission() {
    for (name, faults, torn) in [
        ("append", Faults { fail_append_at: Some(2), ..Faults::default() }, false),
        ("partial", Faults { partial_append_at: Some(2), ..Faults::default() }, true),
        ("sync", Faults { fail_sync_at: Some(2), ..Faults::default() }, false),
    ] {
        let up = upstream(usage_reply()).await;
        let cfg = config(&up.url, "");
        let env = gateway_with(&cfg, faults).await;
        let (st, b) = call(&env, "local/a").await;
        assert_eq!(
            (st, Env::code(&b).as_str()),
            (StatusCode::SERVICE_UNAVAILABLE, "ledger_unavailable"),
            "{name}"
        );
        assert!(up.seen.lock().unwrap().is_empty(), "{name}: nothing forwarded");
        assert!(env.calls_lines().is_empty(), "{name}: a ledger refusal logs no dispatched line");
        let (st, _) = call(&env, "local/a").await;
        assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE, "{name}: every later admission refused");
        let (_, status) = env.admin("GET", "/status").await;
        assert_eq!(status["totals"]["ledger"]["state"], "failed", "{name}");
        assert_eq!(status["summary"]["storageFailures"], 1, "{name}");
        assert_eq!(status["detail"]["heldReservations"], 0, "{name}: the hold was reverted");
        let bytes_before = std::fs::read(&env.ledger).unwrap();
        assert!(env.gw.shutdown().await.is_err(), "{name}: a failed ledger cannot seal");
        let reopened = env.open_again(Faults::default()).await;
        if torn {
            let err = reopened.unwrap_err().to_string();
            assert!(err.contains("invalid journal") && err.contains("torn"), "{name}: {err}");
            assert_eq!(
                std::fs::read(&env.ledger).unwrap(),
                bytes_before,
                "{name}: bytes untouched"
            );
            assert!(matches!(env.verify(), Err(LedgerError::InvalidJournal { .. })));
        } else {
            reopened.unwrap();
            let s = env.summary();
            // A failed sync may still have landed the batch: then the call is open and charged
            // uncertain.
            assert!(
                s.held_reservations == 0 && (s.reconciled || s.uncertain_settlements == 1),
                "{name}: {s:?}"
            );
        }
    }
}

// T11, T12: exclusive ownership; policy binding; limits and the key are outside the policy.
#[tokio::test]
async fn ownership_and_policy_binding() {
    let up = upstream(usage_reply()).await;
    let cfg = config(&up.url, r#","tpm":100000000"#);
    let mut env = gateway(&cfg).await;
    let (st, _) = call(&env, "local/a").await;
    assert_eq!(st, StatusCode::OK);
    env.next_booked().await;
    let before = env.journal_text();
    let err = env.open_again(Faults::default()).await.unwrap_err().to_string();
    assert!(err.contains("held by another gateway"), "{err}");
    assert_eq!(env.journal_text(), before, "byte-identical");
    let (st, _) = call(&env, "local/a").await;
    assert_eq!(st, StatusCode::OK, "the first still admits");
    env.next_booked().await;
    env.gw.shutdown().await.unwrap();
    for (what, changed) in [
        ("rate limit", config(&up.url, r#","tpm":200000000"#)),
        ("models", with_top(&cfg, "").replace(r#"["gpt-5"]"#, r#"["gpt-5","gpt-5-mini"]"#)),
    ] {
        let c =
            Config::from_json(&changed.replace("KEYFILE", env.dir.join("key").to_str().unwrap()))
                .unwrap();
        let err = Gateway::open(c, SECRET.to_vec(), &env.dir, RUN, Faults::default())
            .map(drop)
            .unwrap_err()
            .to_string();
        assert!(err.contains("different policy"), "{what}: {err}");
    }
    // A key rotation and a raised journal limit are not policy.
    std::fs::write(env.dir.join("key"), "sk-rotated-0123456789\n").unwrap();
    std::fs::set_permissions(env.dir.join("key"), std::fs::Permissions::from_mode(0o600)).unwrap();
    let raised = with_top(&cfg, r#""ledger":{"max_bytes":1073741824},"#);
    env.reopen(Faults::default(), &raised).await;
    assert!(env.summary().reconciled && !env.summary().sealed, "reopened after a seal: open again");
}

// T14: rpm/tpm windows are rebuilt from journaled timestamps.
#[tokio::test]
async fn rate_windows_survive_a_restart() {
    let mut env = gateway(r#"{"mode":"mock","agent":{"rpm":2}}"#).await;
    for _ in 0..2 {
        let (st, _) = env
            .call("POST", "/v1/responses", &env.tagged("local/a"), r#"{"model":"m","input":"go"}"#)
            .await;
        assert_eq!(st, StatusCode::OK);
        env.next_booked().await;
    }
    env.restart().await;
    let (st, b) = env
        .call("POST", "/v1/responses", &env.tagged("local/a"), r#"{"model":"m","input":"go"}"#)
        .await;
    assert_eq!((st, Env::code(&b).as_str()), (StatusCode::TOO_MANY_REQUESTS, "rpm_exceeded"));
    let (st, _) = env
        .call("POST", "/v1/responses", &env.tagged("local/b"), r#"{"model":"m","input":"go"}"#)
        .await;
    assert_eq!(st, StatusCode::OK, "another agent's window is its own");
    // T18: mock calls are reserve + settle mock, no dispatch, and the run is complete.
    let kinds = env.kinds();
    assert!(!kinds.contains(&"dispatch".to_string()));
    assert_eq!(kinds.iter().filter(|k| *k == "settle").count(), 3);
    let s = env.summary();
    assert!(s.reconciled && s.calls == 3, "{s:?}");
}

// T15: unsafe secret files, run directories and filesystems refuse; a 0644 spend.jsonl starts.
#[tokio::test]
async fn unsafe_files_refuse() {
    let dir = openswarm_gateway::testdir::new("t15");
    let key = dir.join("key");
    std::fs::write(&key, format!("{KEY}\n")).unwrap();
    std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o600)).unwrap();
    let cfg = |k: &std::path::Path| {
        format!(r#"{{"mode":"openai","key_file":"{}","models":["gpt-5"]}}"#, k.display())
    };
    assert!(Config::from_json(&cfg(&key)).is_ok());
    std::os::unix::fs::symlink(&key, dir.join("link")).unwrap();
    assert!(Config::from_json(&cfg(&dir.join("link")))
        .unwrap_err()
        .to_string()
        .contains("cannot open"));
    std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o640)).unwrap();
    assert!(Config::from_json(&cfg(&key)).unwrap_err().to_string().contains("group or others"));
    std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert!(std::process::Command::new("mkfifo").arg(dir.join("fifo")).status().unwrap().success());
    assert!(Config::from_json(&cfg(&dir.join("fifo")))
        .unwrap_err()
        .to_string()
        .contains("not a regular file"));
    assert!(Config::from_json(&cfg(&dir)).is_err());
    std::fs::hard_link(&key, dir.join("hard")).unwrap();
    assert!(Config::from_json(&cfg(&key)).unwrap_err().to_string().contains("link count 2"));
    std::fs::remove_file(dir.join("hard")).unwrap();
    std::fs::write(dir.join("big"), vec![b'a'; 4097]).unwrap();
    std::fs::set_permissions(dir.join("big"), std::fs::Permissions::from_mode(0o600)).unwrap();
    assert!(Config::from_json(&cfg(&dir.join("big"))).unwrap_err().to_string().contains("4096"));
    std::fs::write(dir.join("empty"), "\n").unwrap();
    std::fs::set_permissions(dir.join("empty"), std::fs::Permissions::from_mode(0o600)).unwrap();
    assert!(Config::from_json(&cfg(&dir.join("empty")))
        .unwrap_err()
        .to_string()
        .contains("shorter"));
    let text = Config::from_json(&cfg(&dir.join("link"))).unwrap_err().to_string();
    assert!(!text.contains(KEY), "never the content");
    // The native policy on a development machine: own-uid files are refused as not root-owned.
    let native = format!(
        r#"{{"mode":"openai","key_file":"{}","models":["gpt-5"],"secrets":{{"policy":"native","gid":0}}}}"#,
        key.display()
    );
    let err = Config::from_json(&native).unwrap_err().to_string();
    assert!(err.contains("owner"), "{err}");
    // The run directory: world-writable refuses; a filesystem outside the allowlist refuses.
    let run = dir.join("run");
    std::fs::create_dir(&run).unwrap();
    std::fs::set_permissions(&run, std::fs::Permissions::from_mode(0o777)).unwrap();
    let c = Config::from_json(r#"{"mode":"mock"}"#).unwrap();
    let err = Gateway::open(c, SECRET.to_vec(), &run, RUN, Faults::default())
        .map(drop)
        .unwrap_err()
        .to_string();
    assert!(err.contains("writable by group or others"), "{err}");
    std::fs::set_permissions(&run, std::fs::Permissions::from_mode(0o700)).unwrap();
    // The refusal must not depend on which real filesystem contains this fixture.
    let c = Config::from_json(
        r#"{"mode":"mock","ledger":{"filesystems":["openswarm-test-denied-filesystem"]}}"#,
    )
    .unwrap();
    let err =
        Gateway::open(c, SECRET.to_vec(), &run, RUN, Faults::default()).map(drop).unwrap_err();
    assert!(
        matches!(err.downcast_ref::<LedgerError>(), Some(LedgerError::UnsupportedFs { .. })),
        "{err}"
    );
    // A pre-created 0644 spend.jsonl starts; the journal is created 0600.
    std::fs::write(run.join("spend.jsonl"), "").unwrap();
    std::fs::set_permissions(run.join("spend.jsonl"), std::fs::Permissions::from_mode(0o644))
        .unwrap();
    let c = Config::from_json(r#"{"mode":"mock"}"#).unwrap();
    let gw = Gateway::open(c, SECRET.to_vec(), &run, RUN, Faults::default()).unwrap();
    assert_eq!(
        std::fs::metadata(run.join("ledger.jsonl")).unwrap().permissions().mode() & 0o777,
        0o600
    );
    drop(gw);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
#[ignore = "needs a root-owned 0440 key with the gateway's service group under root-owned ancestors (Linux native profile)"]
fn native_secrets_policy_accepts_a_sealed_root_file() {
    eprintln!("ignored: the native secrets policy needs root-minted files; run in the Linux native campaign");
}

// T16, T17: a clean stop settles everything; a call dropped unsettled is settled by the backstop
// and blocks.
#[tokio::test]
async fn clean_stop_settles_and_the_backstop_fires() {
    let go = Arc::new(Notify::new());
    let head = "event: response.created\ndata: {\"type\":\"response.created\"}\n\n".to_string();
    let tail = vec![
        "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":10,\"output_tokens\":5}}}\n\n".to_string(),
    ];
    let up = upstream(Behaviour::Gated { head, go: go.clone(), tail }).await;
    let env = gateway(&config(&up.url, "")).await;
    let c = env
        .open(
            "POST",
            "/v1/responses",
            &env.tagged("local/a"),
            r#"{"model":"gpt-5","stream":true,"input":"hi"}"#.into(),
        )
        .await;
    assert_eq!(c.resp.status(), StatusCode::OK);
    let gw = env.gw.clone();
    let stop = tokio::spawn(async move { gw.shutdown().await });
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!stop.is_finished(), "shutdown waits for the in-flight call");
    go.notify_one();
    let _ = c.resp.into_body().collect().await;
    let sealed = stop.await.unwrap().expect("the clean stop sealed");
    let s = env.summary();
    assert!(sealed.complete && sealed.sealed && s.complete && s.calls == 1, "{s:?}");
    let json: Value =
        serde_json::from_str(&std::fs::read_to_string(env.dir.join("ledger.json")).unwrap())
            .unwrap();
    assert_eq!(json["complete"], true);
    assert_eq!(json["heldReservations"], 0);

    let up = upstream(usage_reply()).await;
    let env = gateway(&config(&up.url, "")).await;
    env.gw.test_abort_after_admit();
    let (st, _) = call(&env, "local/a").await;
    assert_eq!(st, StatusCode::INTERNAL_SERVER_ERROR);
    tokio::time::timeout(Duration::from_secs(5), async {
        while !env.kinds().contains(&"settle".to_string()) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the backstop settles the dropped call");
    assert_eq!(env.kinds(), ["header", "open", "reserve", "dispatch", "settle"]);
    let s = env.summary();
    assert_eq!((s.unknown_settlements, s.held_reservations), (1, 0));
    assert!(up.seen.lock().unwrap().is_empty());
}

// T20: size limits gate reserve only; in-flight settles still land; a raised limit reopens.
#[tokio::test]
async fn full_journal_refuses_new_reservations_only() {
    let go = Arc::new(Notify::new());
    let head = "event: response.created\ndata: {\"type\":\"response.created\"}\n\n".to_string();
    let tail = vec!["event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":10,\"output_tokens\":5}}}\n\n".to_string()];
    let up = upstream(Behaviour::Gated { head, go: go.clone(), tail }).await;
    // The smallest journal allowed: with one call open, its margin alone fills it.
    let cfg = with_top(&config(&up.url, ""), r#""ledger":{"max_bytes":32768},"#);
    let mut env = gateway(&cfg).await;
    let c = env
        .open(
            "POST",
            "/v1/responses",
            &env.tagged("local/a"),
            r#"{"model":"gpt-5","stream":true,"input":"hi"}"#.into(),
        )
        .await;
    assert_eq!(c.resp.status(), StatusCode::OK);
    let (st, b) = call(&env, "local/b").await;
    assert_eq!((st, Env::code(&b).as_str()), (StatusCode::SERVICE_UNAVAILABLE, "ledger_full"));
    go.notify_one();
    let _ = c.resp.into_body().collect().await;
    // The refusal line and the settle line reach the report through the actor, in batch order, not
    // call order.
    let mut bases = vec![env.next_booked().await.basis, env.next_booked().await.basis];
    bases.sort();
    assert_eq!(bases, ["refused", "usage"], "the open call still settled");
    assert!(env.gw.ledger().failure().is_none(), "full is not a failure");
    let raised = with_top(&config(&up.url, ""), r#""ledger":{"max_bytes":1048576},"#);
    env.gw.shutdown().await.unwrap();
    env.reopen(Faults::default(), &raised).await;
    *up.behaviour.lock().unwrap() = usage_reply();
    let (st, _) = call(&env, "local/b").await;
    assert_eq!(st, StatusCode::OK);
}

// T21: ownership is checked before every write and sync.
#[tokio::test]
async fn a_removed_lock_stops_the_old_owner_before_it_writes() {
    let up = upstream(usage_reply()).await;
    let cfg = config(&up.url, "");
    let mut env = gateway(&cfg).await;
    let (st, _) = call(&env, "local/a").await;
    assert_eq!(st, StatusCode::OK);
    env.next_booked().await;
    let before = std::fs::read(&env.ledger).unwrap();
    std::fs::remove_file(env.dir.join("ledger.lock")).unwrap();
    let (st, b) = call(&env, "local/a").await;
    assert_eq!(
        (st, Env::code(&b).as_str()),
        (StatusCode::SERVICE_UNAVAILABLE, "ledger_unavailable")
    );
    assert_eq!(std::fs::read(&env.ledger).unwrap(), before, "not a byte after the lock went");
    assert!(env.gw.ledger().failure().unwrap().contains("ownership lost"));
    assert!(up.seen.lock().unwrap().len() == 1, "nothing forwarded after");
    // A new owner opens it (the old one holds a lock on an unlinked inode).
    env.reopen(Faults::default(), &cfg).await;
    let (st, _) = call(&env, "local/a").await;
    assert_eq!(st, StatusCode::OK);
}

// T22: writer death and a full queue refuse at once; nothing blocks silently, nothing is dropped.
#[tokio::test]
async fn writer_death_and_a_full_queue_refuse() {
    let up = upstream(usage_reply()).await;
    let env =
        gateway_with(&config(&up.url, ""), Faults { die_at: Some(1), ..Faults::default() }).await;
    let (st, b) = call(&env, "local/a").await;
    assert_eq!(
        (st, Env::code(&b).as_str()),
        (StatusCode::SERVICE_UNAVAILABLE, "ledger_unavailable")
    );
    assert!(env.gw.ledger().failure().unwrap().contains("writer_died"));
    assert!(up.seen.lock().unwrap().is_empty());

    let stall = Arc::new(AtomicBool::new(true));
    let stalled = Arc::new(AtomicBool::new(false));
    let faults =
        Faults { stall: Some(stall.clone()), stalled: Some(stalled.clone()), ..Faults::default() };
    let mut env = gateway_with(&config(&up.url, ""), faults).await;
    // One record for the actor to take as its batch; once it holds it in the stall, the queue is
    // empty.
    assert!(env.gw.ledger().response(999, 200));
    wait_stalled(&stalled).await;
    // Fill the queue with fire-and-forget records while the actor is stalled: exactly the queue's
    // 4096 fit, the rest are dropped with a warning.
    let queued = (0..5000).filter(|_| env.gw.ledger().response(999, 200)).count();
    assert_eq!(queued, 4096, "queued {queued} of 5000 response records while stalled");
    let t0 = std::time::Instant::now();
    // Bounded: a lost race (the admission queued instead of refused) fails here instead of hanging
    // the suite.
    let (st, b) = tokio::time::timeout(Duration::from_secs(5), call(&env, "local/a"))
        .await
        .expect("refused at once, not queued");
    assert_eq!(
        (st, Env::code(&b).as_str()),
        (StatusCode::SERVICE_UNAVAILABLE, "ledger_unavailable")
    );
    assert!(t0.elapsed() < Duration::from_secs(2), "refused at once, not queued");
    assert!(env.gw.ledger().failure().is_none(), "a full queue is not a failure");
    stall.store(false, std::sync::atomic::Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(200)).await;
    let (st, _) = call(&env, "local/a").await;
    assert_eq!(st, StatusCode::OK, "drained, it serves again");
    env.next_booked().await;
}

/// Wait (bounded) until the ledger actor sits in its stall loop.
async fn wait_stalled(stalled: &AtomicBool) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while !stalled.load(std::sync::atomic::Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the ledger actor stalled within 10 s");
}

// T23 (a): a complete reserve without its dispatch is an open call, charged uncertain, never zero.
#[tokio::test]
async fn a_bare_reserve_is_marked_uncertain() {
    let up = upstream(usage_reply()).await;
    let cfg = config(&up.url, "");
    let mut env = gateway(&cfg).await;
    env.gw.shutdown().await.unwrap();
    // As if the owner died before sealing: drop the seal line, then append the bare reserve.
    let sealed_text = env.journal_text();
    let mut text: String = sealed_text
        .lines()
        .filter(|l| !l.contains("\"kind\":\"seal\""))
        .map(|l| format!("{l}\n"))
        .collect();
    let seq = text.lines().count() as u64;
    let bare = Record::Reserve {
        seq,
        call: seq,
        agent: "local/a".into(),
        request: "r-bare".into(),
        route: "/v1/responses".into(),
        model: "gpt-5".into(),
        tokens: 10,
        est_in: 5,
        max_out: 5,
        at_ms: 1,
    };
    text.push_str(std::str::from_utf8(&bare.encode()).unwrap());
    std::fs::write(&env.ledger, text).unwrap();
    env.reopen(Faults::default(), &cfg).await;
    let s = env.summary();
    assert_eq!((s.uncertain_settlements, s.blocked), (1, true));
    let kinds = env.kinds();
    assert_eq!(&kinds[kinds.len() - 3..], ["open", "settle", "block"]);
    let last: Vec<Value> =
        env.journal_text().lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    assert_eq!(last[last.len() - 2]["outcome"], serde_json::to_value(Outcome::Uncertain).unwrap());
    assert_eq!(last[last.len() - 1]["why"], serde_json::to_value(BlockWhy::Uncertain).unwrap());
}

// T24: the reserved input is a ceiling; media needs a configured ceiling; the admin socket.
#[tokio::test]
async fn input_ceiling_media_and_admin() {
    let up = upstream(Behaviour::CloseAfterRead).await;
    let mut env = gateway(&config(&up.url, "")).await;
    let big = format!(r#"{{"model":"gpt-5","input":"{}"}}"#, "x".repeat(1 << 20));
    let (st, _) = env.call("POST", "/v1/responses", &env.tagged("local/a"), big).await;
    assert_eq!(st, StatusCode::BAD_GATEWAY);
    let s = env.next_booked().await;
    let est_in = input_bound(&env.cfg(), sent_len(&up));
    assert_eq!((s.basis.as_str(), s.input_tokens), ("reservation", est_in));
    assert!(est_in > 1 << 20, "every byte counts, plus the overhead");

    let image = json!({"model":"gpt-5","input":[{"role":"user","content":[{"type":"input_image","image_url":"data:image/png;base64,AAAA"}]}]}).to_string();
    let mut env = gateway(&config(&up.url, "")).await;
    let (st, b) = env.call("POST", "/v1/responses", &env.tagged("local/a"), image.clone()).await;
    assert_eq!((st, Env::code(&b).as_str()), (StatusCode::BAD_REQUEST, "unbounded_input"));
    assert_eq!(env.next_booked().await.basis, "refused");
    let mut env = gateway(&config(&up.url, r#","media_ceiling_tokens":5000"#)).await;
    let (st, _) = env.call("POST", "/v1/responses", &env.tagged("local/a"), image).await;
    assert_eq!(st, StatusCode::BAD_GATEWAY);
    let s = env.next_booked().await;
    let sent = sent_len(&up);
    assert_eq!(s.input_tokens, sent as u64 + 512 + 5000, "reserved at the ceiling per media part");

    // The admin socket: status carries the summary struct; stop-admission is final and writes
    // ledger.json.
    let (st, status) = env.admin("GET", "/status").await;
    assert_eq!(st, StatusCode::OK);
    let summary: openswarm_gateway::LedgerSummary =
        serde_json::from_value(status["summary"].clone()).unwrap();
    let detail: openswarm_gateway::Summary =
        serde_json::from_value(status["detail"].clone()).unwrap();
    assert_eq!((summary.calls, detail.calls, detail.sealed), (1, 1, false));
    assert_eq!(status["totals"]["refused_peers"], 0);
    let (st, r) = env.admin("POST", "/stop-admission").await;
    assert_eq!((st, r["admission"].as_str()), (StatusCode::OK, Some("stopped")));
    assert_eq!(r["summary"].as_object().unwrap().len(), 8, "the wire view");
    tokio::time::timeout(Duration::from_secs(10), async {
        while !env.dir.join("ledger.json").exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the finalizer sealed after stop-admission");
    let (st, b) = call(&env, "local/a").await;
    assert_eq!(
        (st, Env::code(&b).as_str()),
        (StatusCode::SERVICE_UNAVAILABLE, "admission_stopped")
    );
    let (st, _) = env.admin("GET", "/nope").await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    let (st, _) = env.call("GET", "/spend", &env.tagged("local/a"), "").await;
    assert_eq!(st, StatusCode::OK, "development profile keeps /spend on the model socket");
}

// Finalization: only a durable seal completes a run; crashes before it, a failed seal sync and a
// corrupted report refuse with typed errors; the status seam agrees with the files.
#[tokio::test]
async fn finalization_is_a_durable_seal() {
    let me = Owner::RootOrUid(openswarm_gateway::safeopen::current_uid());
    let up = upstream(usage_reply()).await;
    let mut env = gateway(&config(&up.url, "")).await;
    let (st, _) = call(&env, "local/a").await;
    assert_eq!(st, StatusCode::OK);
    env.next_booked().await;
    let live = env.summary();
    assert!(
        live.reconciled && !live.sealed && !live.complete,
        "unsealed is never complete: {live:?}"
    );
    assert!(matches!(
        openswarm_gateway::finalized(&env.dir, me),
        Err(LedgerError::NotSealed { .. })
    ));
    let (_, status) = env.admin("GET", "/status").await;
    assert!(matches!(openswarm_gateway::from_status(&status), Err(LedgerError::NotSealed { .. })));
    let s = env.gw.shutdown().await.unwrap();
    assert!(s.complete && s.sealed && s.spend_reconciled && s.reconciled, "{s:?}");
    assert_eq!(env.kinds().last().map(String::as_str), Some("seal"));
    let f = openswarm_gateway::finalized(&env.dir, me).unwrap();
    assert_eq!(f, s, "the file-only verifier agrees with the live seal");
    let wire: Value =
        serde_json::from_str(&std::fs::read_to_string(env.dir.join("ledger.json")).unwrap())
            .unwrap();
    assert_eq!(wire.as_object().unwrap().len(), 8);
    let parsed: openswarm_gateway::LedgerSummary = serde_json::from_value(wire).unwrap();
    assert_eq!(parsed, s.wire());
    let detail: openswarm_gateway::Summary =
        serde_json::from_str(&std::fs::read_to_string(env.dir.join("ledger-detail.json")).unwrap())
            .unwrap();
    assert_eq!(detail, s);
    // A corrupted report after the seal: refused, never skipped.
    let mut spend = std::fs::OpenOptions::new().append(true).open(&env.spend).unwrap();
    use std::io::Write as _;
    spend.write_all(b"{\"at_ms\":1,\"agent\":\"x\"").unwrap();
    assert!(matches!(
        openswarm_gateway::finalized(&env.dir, me),
        Err(LedgerError::InvalidReport { .. })
    ));

    // Crash after settle, before finalization: no seal, not complete, and the seam refuses.
    let env = gateway_with(
        &config(&up.url, ""),
        Faults { crash_after: Some(CrashPoint::Settle), ..Faults::default() },
    )
    .await;
    let (st, _) = call(&env, "local/a").await;
    assert_eq!(st, StatusCode::OK);
    tokio::time::timeout(Duration::from_secs(10), async {
        while env.gw.ledger().failure().is_none() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let s = env.summary();
    assert!(s.reconciled && !s.sealed && !s.complete, "{s:?}");
    assert!(matches!(
        openswarm_gateway::finalized(&env.dir, me),
        Err(LedgerError::NotSealed { .. })
    ));
    assert!(env.gw.shutdown().await.is_err(), "a dead ledger cannot seal");

    // A failed seal sync: a typed shutdown error, no seal on disk, not complete, no ledger.json.
    let mut env =
        gateway_with(&config(&up.url, ""), Faults { fail_seal_sync: true, ..Faults::default() })
            .await;
    let (st, _) = call(&env, "local/a").await;
    assert_eq!(st, StatusCode::OK);
    env.next_booked().await;
    let err = env.gw.shutdown().await.unwrap_err();
    assert!(matches!(err, LedgerError::Io { op: "sync", .. }), "{err}");
    let s = env.verify().unwrap();
    assert!(!s.sealed && !s.complete && s.reconciled, "{s:?}");
    // The seal's bytes may be visible, but its sync failed: no publication, so no closure.
    assert!(!env.dir.join("ledger.json").exists() && !env.dir.join("ledger-detail.json").exists());
    assert!(matches!(
        openswarm_gateway::finalized(&env.dir, me),
        Err(LedgerError::NotSealed { .. })
    ));

    // The status seam after stop-admission: the finalizer seals; from_status then returns the wire
    // view.
    let mut env = gateway(&config(&up.url, "")).await;
    let (st, _) = call(&env, "local/a").await;
    assert_eq!(st, StatusCode::OK);
    env.next_booked().await;
    let (st, _) = env.admin("POST", "/stop-admission").await;
    assert_eq!(st, StatusCode::OK);
    let wire = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let (_, status) = env.admin("GET", "/status").await;
            if let Ok(w) = openswarm_gateway::from_status(&status) {
                break w;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("sealed after stop-admission");
    assert!(wire.complete && wire.reconciled && wire.held_reservations == 0);
    assert_eq!(openswarm_gateway::finalized(&env.dir, me).unwrap().wire(), wire);
}

/// A gated SSE reply: the head at once, the usage after `go`.
fn gated(go: &Arc<Notify>) -> Behaviour {
    Behaviour::Gated {
        head: "event: response.created\ndata: {\"type\":\"response.created\"}\n\n".to_string(),
        go: go.clone(),
        tail: vec!["event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":10,\"output_tokens\":5}}}\n\n".to_string()],
    }
}

// Saturation: connection and call permits bound memory and tasks; a saturated model socket refuses
// calls at once and leaves later connections in the kernel backlog; the admin socket still answers;
// cancellation settles.
#[tokio::test]
async fn saturation_is_bounded_and_admin_stays_available() {
    let go = Arc::new(Notify::new());
    let up = upstream(gated(&go)).await;
    let body = r#"{"model":"gpt-5","stream":true,"input":"hi"}"#;
    // Calls: one permit; the second call on another connection is refused at once, nothing buffered
    // or queued.
    let cfg = with_top(&config(&up.url, ""), r#""limits":{"connections":8,"calls":1},"#);
    let mut env = gateway(&cfg).await;
    let c1 = env.open("POST", "/v1/responses", &env.tagged("local/a"), body.into()).await;
    assert_eq!(c1.resp.status(), StatusCode::OK);
    let (st, b) = env.call("POST", "/v1/responses", &env.tagged("local/b"), body).await;
    assert_eq!((st, Env::code(&b).as_str()), (StatusCode::SERVICE_UNAVAILABLE, "busy"));
    assert_eq!(env.next_booked().await.basis, "refused");
    assert!(env.gw.call_tasks() <= 1);
    drop(c1);
    go.notify_waiters();
    env.wait_settled().await;
    // Connections: two permits, both held by gated calls (each listener keeps one permit while it
    // waits in accept, so none is free); a third connection is not accepted while they last,
    // and admin capacity is its own.
    let cfg = with_top(&config(&up.url, ""), r#""limits":{"connections":2,"calls":2},"#);
    let env = gateway(&cfg).await;
    let c1 = env.open("POST", "/v1/responses", &env.tagged("local/a"), body.into()).await;
    let c2 = env.open("POST", "/v1/responses", &env.tagged("local/b"), body.into()).await;
    assert_eq!((c1.resp.status(), c2.resp.status()), (StatusCode::OK, StatusCode::OK));
    assert_eq!(env.gw.permits(), (0, 0, 7), "both connection and call permits in use");
    assert!(env.gw.call_tasks() <= 2);
    let third = tokio::time::timeout(
        Duration::from_millis(300),
        open(&env.sock, "GET", "/v1/models", &env.tagged("local/d"), Bytes::new()),
    )
    .await;
    assert!(third.is_err(), "no third connection is accepted at the limit");
    let (st, status) = env.admin("GET", "/status").await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(status["totals"]["permits"]["connections"], 0);
    assert_eq!(status["totals"]["permits"]["calls"], 0);
    assert_eq!(status["totals"]["in_flight"], 2);
    let (st, _) = env.admin("POST", "/stop-admission").await;
    assert_eq!(st, StatusCode::OK, "stop-admission answers under saturation");
    // Cancellation (what the drain deadline does): the stuck calls settle through the backstop.
    env.gw.test_abort_calls();
    tokio::time::timeout(Duration::from_secs(10), async {
        while env.verify().map(|s| s.held_reservations > 0).unwrap_or(true) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("cancelled calls settle through the backstop");
    let s = env.summary();
    assert_eq!((s.unknown_settlements, s.held_reservations, s.blocked), (2, 0, false));
    drop((c1, c2));
    go.notify_waiters();
}

// T16/T17: a call dropped unsettled while the queue is full fails the ledger (backstop_full); after
// a restart the call is charged uncertain.
#[tokio::test]
async fn backstop_full_fails_the_ledger_and_the_call_is_uncertain_after_restart() {
    let go = Arc::new(Notify::new());
    let up = upstream(gated(&go)).await;
    let cfg = config(&up.url, "");
    let stall = Arc::new(AtomicBool::new(false));
    let stalled = Arc::new(AtomicBool::new(false));
    let faults =
        Faults { stall: Some(stall.clone()), stalled: Some(stalled.clone()), ..Faults::default() };
    let mut env = gateway_with(&cfg, faults).await;
    let c = env
        .open(
            "POST",
            "/v1/responses",
            &env.tagged("local/a"),
            r#"{"model":"gpt-5","stream":true,"input":"hi"}"#.into(),
        )
        .await;
    assert_eq!(c.resp.status(), StatusCode::OK);
    // The call's own response record is journaled, so nothing of it is left in the queue.
    tokio::time::timeout(Duration::from_secs(5), async {
        while !env.kinds().iter().any(|k| k == "response") {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the call's response record journaled within 5 s");
    stall.store(true, std::sync::atomic::Ordering::SeqCst);
    // One record for the actor to take as its batch; once it holds it in the stall, the queue is
    // empty.
    assert!(env.gw.ledger().response(999, 200));
    wait_stalled(&stalled).await;
    let queued = (0..5000).filter(|_| env.gw.ledger().response(999, 200)).count();
    assert_eq!(queued, 4096, "the queue is full: {queued}");
    env.gw.test_abort_calls();
    tokio::time::timeout(Duration::from_secs(5), async {
        while env.gw.ledger().failure().is_none() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the backstop could not enqueue and failed the ledger");
    assert!(env.gw.ledger().failure().unwrap().contains("backstop_full"));
    stall.store(false, std::sync::atomic::Ordering::SeqCst);
    drop(c);
    go.notify_waiters();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(env.gw.shutdown().await.is_err(), "a failed ledger cannot seal");
    env.reopen(Faults::default(), &cfg).await;
    let s = env.summary();
    assert_eq!((s.uncertain_settlements, s.held_reservations, s.blocked), (1, 0, true), "{s:?}");
}

// T14: the tpm window is rebuilt from journaled timestamps and expires after the minute.
#[tokio::test]
async fn tpm_survives_a_restart_and_expires() {
    let dir = openswarm_gateway::testdir::new("tpm");
    let script = dir.join("script.json");
    std::fs::write(
        &script,
        r#"{"steps":[{"text":"hi","command":"swarm view"}],"final_text":"bye","usage":{"input_tokens":900,"output_tokens":50}}"#,
    )
    .unwrap();
    let cfg = format!(
        r#"{{"mode":"mock","mock_script":"{}","agent":{{"tpm":1000,"max_output_tokens":100}}}}"#,
        script.display()
    );
    let body = r#"{"model":"m","input":"go"}"#;
    // Across a clean restart the settled usage still fills the window.
    let mut env = gateway(&cfg).await;
    let (st, _) = env.call("POST", "/v1/responses", &env.tagged("local/a"), body).await;
    assert_eq!(st, StatusCode::OK);
    let s = env.next_booked().await;
    assert_eq!((s.input_tokens, s.output_tokens), (900, 50), "the window holds the settled usage");
    env.restart().await;
    let (st, b) = env.call("POST", "/v1/responses", &env.tagged("local/a"), body).await;
    assert_eq!((st, Env::code(&b).as_str()), (StatusCode::TOO_MANY_REQUESTS, "tpm_exceeded"));
    // Sixty seconds later: the journal's timestamps moved back, the trailing seal dropped as a
    // crashed owner leaves it (bytes before a seal cannot change: the digest would refuse
    // them).
    let mut env = gateway(&cfg).await;
    let (st, _) = env.call("POST", "/v1/responses", &env.tagged("local/a"), body).await;
    assert_eq!(st, StatusCode::OK);
    env.next_booked().await;
    env.gw.shutdown().await.unwrap();
    let text = env.journal_text();
    let lines: Vec<&str> = text.lines().collect();
    assert!(lines.last().unwrap().contains("\"kind\":\"seal\""));
    let edited: String = lines[..lines.len() - 1]
        .iter()
        .map(|l| {
            let mut v: Value = serde_json::from_str(l).unwrap();
            if v["kind"] == "reserve" {
                v["at_ms"] = json!(v["at_ms"].as_i64().unwrap() - 61_000);
            }
            format!("{}\n", serde_json::to_string(&v).unwrap())
        })
        .collect();
    std::fs::write(&env.ledger, edited).unwrap();
    // The report is a full projection of each settled call, including admission time.
    let shifted_report: String = env
        .spend_lines()
        .into_iter()
        .map(|mut line| {
            if line.call.is_some() {
                line.at_ms -= 61_000;
            }
            format!("{}\n", serde_json::to_string(&line).unwrap())
        })
        .collect();
    std::fs::write(&env.spend, shifted_report).unwrap();
    env.reopen(Faults::default(), &cfg).await;
    let (st, _) = env.call("POST", "/v1/responses", &env.tagged("local/a"), body).await;
    assert_eq!(st, StatusCode::OK, "the window expired");
    std::fs::remove_dir_all(dir).unwrap();
}

// The report's own bound: a flood of refusals (no admission, no journal record) fills it; reaching
// it is a terminal storage failure, so admission stops and the run cannot complete.
#[tokio::test]
async fn refusal_flood_fills_the_report_cap_and_fails_the_ledger() {
    let up = upstream(usage_reply()).await;
    let cfg = with_top(&config(&up.url, ""), r#""ledger":{"max_spend_bytes":65536},"#);
    let env = gateway(&cfg).await;
    let mut refused = 0u64;
    let failed = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let (st, _) = env.call("POST", "/v1/responses", &[], BODY).await;
            assert_eq!(st, StatusCode::UNAUTHORIZED);
            refused += 1;
            if env.gw.ledger().failure().is_some() {
                break;
            }
        }
    })
    .await;
    assert!(failed.is_ok(), "the cap was reached by refusals alone");
    let on_disk = std::fs::metadata(&env.spend).unwrap().len();
    assert!(on_disk <= 65536, "the report never exceeds its cap: {on_disk}");
    assert!(
        env.gw.ledger().failure().unwrap().contains("spend bytes"),
        "{:?}",
        env.gw.ledger().failure()
    );
    let (st, b) = call(&env, "local/a").await;
    assert_eq!(
        (st, Env::code(&b).as_str()),
        (StatusCode::SERVICE_UNAVAILABLE, "ledger_unavailable")
    );
    assert!(up.seen.lock().unwrap().is_empty(), "nothing forwarded after the failure");
    let (_, status) = env.admin("GET", "/status").await;
    assert_eq!(status["totals"]["ledger"]["state"], "failed");
    assert_eq!(status["summary"]["storageFailures"], 1);
    assert!(env.gw.shutdown().await.is_err(), "a failed ledger cannot seal");
    let s = env.summary();
    assert!(!s.sealed && !s.complete, "{s:?}");
    assert_eq!(
        env.kinds(),
        ["header", "open"],
        "the journal's bounds are untouched by the report's"
    );
    eprintln!("refusals until the 64 KiB report cap: {refused}");
}

// The journal's absolute bound covers every record, not only reservations: a reopen whose `open`
// record would pass `max_bytes` refuses before writing, and a journal already over a lowered bound
// refuses before it is read.
#[tokio::test]
async fn journal_absolute_cap_covers_open_and_oversized_startup() {
    let mock = r#"{"mode":"mock"}"#;
    let mut env = gateway(mock).await;
    while std::fs::metadata(&env.ledger).unwrap().len() < 4096 {
        let (st, _) = env
            .call("POST", "/v1/responses", &env.tagged("local/a"), r#"{"model":"m","input":"go"}"#)
            .await;
        assert_eq!(st, StatusCode::OK);
        env.next_booked().await;
    }
    env.gw.shutdown().await.unwrap();
    let before = std::fs::read(&env.ledger).unwrap();
    let size = before.len() as u64;
    let open_with = |max_bytes: u64| {
        let c = Config::from_json(&format!(
            r#"{{"mode":"mock","ledger":{{"max_bytes":{max_bytes},"max_record_bytes":512}}}}"#
        ))
        .unwrap();
        Gateway::open(c, SECRET.to_vec(), &env.dir, RUN, Faults::default())
            .map(drop)
            .unwrap_err()
            .to_string()
    };
    // Exactly full: the `open` record has no room; nothing is written.
    let err = open_with(size);
    assert!(err.contains("bytes limit"), "{err}");
    assert_eq!(std::fs::read(&env.ledger).unwrap(), before, "the journal is byte-identical");
    // Over a lowered bound: refused before the read.
    let err = open_with(size - 1);
    assert!(err.contains("bytes limit"), "{err}");
    assert_eq!(std::fs::read(&env.ledger).unwrap(), before, "the journal is byte-identical");
    // A raised bound opens and serves.
    env.reopen(Faults::default(), mock).await;
    let (st, _) = env
        .call("POST", "/v1/responses", &env.tagged("local/a"), r#"{"model":"m","input":"go"}"#)
        .await;
    assert_eq!(st, StatusCode::OK);
}

// The report's bound is checked at open too: a spend.jsonl over a lowered `max_spend_bytes` refuses
// before the read.
#[tokio::test]
async fn oversized_report_refuses_at_open() {
    let mock = r#"{"mode":"mock"}"#;
    let env = gateway(mock).await;
    let (st, _) = env
        .call("POST", "/v1/responses", &env.tagged("local/a"), r#"{"model":"m","input":"go"}"#)
        .await;
    assert_eq!(st, StatusCode::OK);
    env.gw.shutdown().await.unwrap();
    // Raw padding past 64 KiB: the size check comes before any parse.
    let mut f = std::fs::OpenOptions::new().append(true).open(&env.spend).unwrap();
    std::io::Write::write_all(&mut f, &vec![b' '; 70 << 10]).unwrap();
    let c = Config::from_json(r#"{"mode":"mock","ledger":{"max_spend_bytes":65536}}"#).unwrap();
    let err = Gateway::open(c, SECRET.to_vec(), &env.dir, RUN, Faults::default())
        .map(drop)
        .unwrap_err()
        .to_string();
    assert!(err.contains("spend bytes limit"), "{err}");
}

// `ledger.json` / `ledger-detail.json` are bounded before either is truncated: over the bound the
// seal is not written, the ledger fails (a storage failure) and the run cannot complete.
#[tokio::test]
async fn summary_bound_refuses_the_seal_and_fails_the_ledger() {
    let env =
        gateway_with(r#"{"mode":"mock"}"#, Faults { summary_bound: Some(64), ..Faults::default() })
            .await;
    let (st, _) = env
        .call("POST", "/v1/responses", &env.tagged("local/a"), r#"{"model":"m","input":"go"}"#)
        .await;
    assert_eq!(st, StatusCode::OK);
    std::fs::write(env.dir.join("ledger.json"), b"previous\n").unwrap();
    let err = env.gw.shutdown().await.unwrap_err().to_string();
    assert!(err.contains("summary bytes limit (64)"), "{err}");
    assert_eq!(std::fs::read(env.dir.join("ledger.json")).unwrap(), b"previous\n", "not truncated");
    assert!(!env.kinds().contains(&"seal".to_string()), "no seal without its summary");
    assert!(env.gw.ledger().failure().unwrap().contains("summary bytes"));
    let live = env.gw.ledger().summary();
    assert!(live.storage_failures == 1 && !live.complete, "{live:?}");
    let s = env.summary();
    assert!(!s.sealed && !s.complete, "{s:?}");
}

/// Finalize through the admin socket (stop-admission, the finalizer seals) and wait for the sealed
/// wire view.
async fn finalize(env: &Env) -> openswarm_gateway::LedgerSummary {
    let (st, _) = env.admin("POST", "/stop-admission").await;
    assert_eq!(st, StatusCode::OK);
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let (_, status) = env.admin("GET", "/status").await;
            if let Ok(w) = openswarm_gateway::from_status(&status) {
                break w;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("sealed after stop-admission")
}

// A native process stops after the controller finalized: shutdown's seal on the unchanged,
// already-sealed run returns the retained seal's summary and appends nothing; a run changed since
// its seal still refuses.
#[tokio::test]
async fn shutdown_after_finalization_returns_the_retained_seal() {
    let me = Owner::RootOrUid(openswarm_gateway::safeopen::current_uid());
    let up = upstream(usage_reply()).await;
    let mut env = gateway(&config(&up.url, "")).await;
    let (st, _) = call(&env, "local/a").await;
    assert_eq!(st, StatusCode::OK);
    env.next_booked().await;
    let wire = finalize(&env).await;
    assert!(wire.complete && wire.reconciled, "{wire:?}");
    let (journal, spend) =
        (std::fs::read(&env.ledger).unwrap(), std::fs::read(&env.spend).unwrap());
    let detail = std::fs::read(env.dir.join("ledger-detail.json")).unwrap();
    let sealed = openswarm_gateway::finalized(&env.dir, me).unwrap();
    let s = env.gw.shutdown().await.expect("shutdown after the finalizer is idempotent");
    assert_eq!(s, sealed, "the retained seal's summary");
    assert_eq!(s.wire(), wire);
    assert_eq!(std::fs::read(&env.ledger).unwrap(), journal, "no second seal");
    assert_eq!(std::fs::read(&env.spend).unwrap(), spend);
    assert_eq!(std::fs::read(env.dir.join("ledger-detail.json")).unwrap(), detail);
    assert_eq!(env.kinds().iter().filter(|k| *k == "seal").count(), 1);
    assert!(env.gw.ledger().failure().is_none());
    assert_eq!(
        openswarm_gateway::finalized(&env.dir, me).unwrap(),
        sealed,
        "the digests still bind"
    );

    // Changed after the seal (a report line appended): the second seal is refused, typed, and
    // nothing is appended.
    let mut env = gateway(&config(&up.url, "")).await;
    let (st, _) = call(&env, "local/a").await;
    assert_eq!(st, StatusCode::OK);
    let line = env.next_booked().await;
    finalize(&env).await;
    let journal = std::fs::read(&env.ledger).unwrap();
    let mut f = std::fs::OpenOptions::new().append(true).open(&env.spend).unwrap();
    std::io::Write::write_all(
        &mut f,
        format!("{}\n", serde_json::to_string(&line).unwrap()).as_bytes(),
    )
    .unwrap();
    let err = env.gw.shutdown().await.unwrap_err();
    assert!(
        matches!(&err, LedgerError::InvalidJournal { why, .. } if why.contains("seal after the seal; only an open may follow it")),
        "{err:?}"
    );
    assert_eq!(std::fs::read(&env.ledger).unwrap(), journal, "nothing appended after the seal");
    assert!(env.gw.ledger().failure().is_some(), "a changed sealed run fails the ledger");
}

// Refusals after the seal (admission is stopped, so every request is refused) are counted, never
// appended: the sealed report stays byte-identical and shutdown still returns the retained seal.
#[tokio::test]
async fn refusals_after_the_seal_leave_the_sealed_files_unchanged() {
    let me = Owner::RootOrUid(openswarm_gateway::safeopen::current_uid());
    let up = upstream(usage_reply()).await;
    let mut env = gateway(&config(&up.url, "")).await;
    let (st, _) = call(&env, "local/a").await;
    assert_eq!(st, StatusCode::OK);
    env.next_booked().await;
    finalize(&env).await;
    let files = |env: &Env| {
        [&env.ledger, &env.spend, &env.dir.join("ledger-detail.json"), &env.dir.join("ledger.json")]
            .map(|p| std::fs::read(p).unwrap())
    };
    let before = files(&env);
    let sealed = openswarm_gateway::finalized(&env.dir, me).unwrap();
    let (st, _) = env.call("POST", "/v1/responses", &[], BODY).await;
    assert_eq!(st, StatusCode::UNAUTHORIZED, "untagged");
    let (st, b) = call(&env, "local/a").await;
    assert_eq!(
        (st, Env::code(&b).as_str()),
        (StatusCode::SERVICE_UNAVAILABLE, "admission_stopped")
    );
    tokio::time::timeout(Duration::from_secs(10), async {
        while env.gw.ledger().refused_after_seal() < 2 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("both refusals reached the writer");
    let (_, status) = env.admin("GET", "/status").await;
    assert_eq!(status["totals"]["refused_after_seal"], 2);
    assert_eq!(status["totals"]["ledger"]["state"], "sealed", "{status}");
    let s = env.gw.shutdown().await.expect("the retained seal");
    assert_eq!(s, sealed);
    assert_eq!(files(&env), before, "journal, report and summaries byte-identical");
    assert_eq!(openswarm_gateway::finalized(&env.dir, me).unwrap(), sealed);
    assert!(env.gw.ledger().failure().is_none());
    // A detail file between 1 and 8 MiB (the write bound) still publishes the seal.
    let mut f =
        std::fs::OpenOptions::new().append(true).open(env.dir.join("ledger-detail.json")).unwrap();
    std::io::Write::write_all(&mut f, &vec![b' '; 2 << 20]).unwrap();
    assert!(
        openswarm_gateway::finalized(&env.dir, me).unwrap().complete,
        "read with MAX_SUMMARY_BYTES"
    );
}
