//! Key hygiene: the provider key never appears in spend.jsonl, the gateway's logs, or any body a
//! guest sees. Its own test binary, so the tracing capture is the only subscriber in the process.

mod common;

use std::sync::{Arc, Mutex};

use common::*;
use hyper::StatusCode;
use serde_json::json;

fn openai_config(up: &str) -> String {
    format!(
        r#"{{"mode":"openai","key_file":"KEYFILE","upstream":"{up}","models":["gpt-5"],"agent":{{"max_output_tokens":1000}}}}"#
    )
}

/// Captures every tracing line the gateway writes.
#[derive(Clone, Default)]
struct Capture(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Capture {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[tokio::test(flavor = "current_thread")]
async fn key_never_leaks_to_spend_logs_or_bodies() {
    let cap = Capture::default();
    let w = cap.clone();
    let sub = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_writer(move || w.clone())
        .finish();
    let _guard = tracing::subscriber::set_default(sub);

    // An upstream that echoes the key in an error body (as a provider rejecting a key might).
    let echo =
        json!({"error": {"message": format!("Incorrect API key provided: {KEY}")}}).to_string();
    let up = upstream(Behaviour::Reply {
        status: 401,
        content_type: "application/json",
        chunks: vec![echo],
    })
    .await;
    let mut env = gateway(&openai_config(&up.url)).await;
    let mut bodies = Vec::new();
    let (st, b) =
        env.call("POST", "/v1/responses", &env.tagged("local/a"), r#"{"model":"gpt-5"}"#).await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    assert!(String::from_utf8_lossy(&b).contains("[redacted]"));
    bodies.push(b);
    env.next_booked().await;
    *up.behaviour.lock().unwrap() = Behaviour::Reply {
        status: 200,
        content_type: "text/event-stream",
        chunks: vec![
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":4}}\n\ndata: [DONE]\n\n".into(),
        ],
    };
    let (_, b) = env
        .call(
            "POST",
            "/v1/chat/completions",
            &env.tagged("local/a"),
            r#"{"model":"gpt-5","stream":true}"#,
        )
        .await;
    bodies.push(b);
    env.next_booked().await;
    for (h, body) in [
        (vec![], "{}".to_string()),
        (env.tagged("local/a"), "{".into()),
        (env.tagged("local/a"), "x".repeat(5 << 20)),
    ] {
        bodies.push(env.call("POST", "/v1/responses", &h, body).await.1);
        env.next_booked().await;
    }
    // An unreachable upstream: the connect error is logged; the dispatch was durable, so the call
    // is charged at its reservation (root decision 3), never free.
    let mut dead = gateway(&openai_config("http://127.0.0.1:1")).await;
    let (st, b) =
        dead.call("POST", "/v1/responses", &dead.tagged("local/a"), r#"{"model":"gpt-5"}"#).await;
    assert_eq!(st, StatusCode::BAD_GATEWAY);
    bodies.push(b);
    let s = dead.next_booked().await;
    assert_eq!(s.basis, "reservation");
    assert!(s.input_tokens > 0);

    let logs = String::from_utf8(cap.0.lock().unwrap().clone()).unwrap();
    assert!(logs.contains("call"), "the capture saw the gateway's logs: {logs}");
    assert!(!logs.contains(KEY), "key in logs");
    for f in [&env.spend, &dead.spend, &env.ledger, &dead.ledger] {
        let text = std::fs::read_to_string(f).unwrap();
        assert!(!text.is_empty() && !text.contains(KEY), "key in {}", f.display());
    }
    let (_, status) = env.admin("GET", "/status").await;
    assert!(!status.to_string().contains(KEY), "key in /status");
    for b in bodies {
        assert!(!String::from_utf8_lossy(&b).contains(KEY), "key in a response body");
    }
    let keyfile = env.dir.join("key");
    let cfg = openswarm_gateway::Config::from_json(
        &openai_config(&up.url).replace("KEYFILE", keyfile.to_str().unwrap()),
    );
    let shown = format!("{:?}", cfg.unwrap());
    assert!(
        shown.contains("Secret(redacted)") && !shown.contains(KEY),
        "key in the config's Debug"
    );
}
