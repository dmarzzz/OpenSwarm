//! Added latency of the gateway on streamed calls, against the fake upstream. Ignored by default;
//! run with `cargo test --release -p openswarm-gateway --test latency -- --ignored --nocapture`.

mod common;

use std::time::{Duration, Instant};

use bytes::Bytes;
use common::*;
use http_body_util::{BodyExt, Full};
use hyper::{client::conn::http1::SendRequest, Request};
use hyper_util::rt::TokioIo;
use serde_json::json;
use tokio::io::{AsyncRead, AsyncWrite};

const CALLS: usize = 1000;
const WARMUP: usize = 100;

async fn connect<T: AsyncRead + AsyncWrite + Unpin + Send + 'static>(
    io: T,
) -> SendRequest<Full<Bytes>> {
    let (send, conn) = hyper::client::conn::http1::handshake(TokioIo::new(io)).await.unwrap();
    tokio::spawn(async move {
        let _ = conn.await;
    });
    send
}

/// (time to first byte, time to the end of the stream) for `n` calls on one kept-alive connection.
async fn run(
    send: &mut SendRequest<Full<Bytes>>,
    n: usize,
    headers: impl Fn() -> Vec<(String, String)>,
) -> (Vec<Duration>, Vec<Duration>) {
    let body = Bytes::from(json!({"model": "gpt-5", "stream": true, "input": "hello"}).to_string());
    let (mut first, mut total) = (Vec::with_capacity(n), Vec::with_capacity(n));
    for _ in 0..n {
        send.ready().await.unwrap();
        let mut req = Request::post("/v1/responses")
            .header("host", "x")
            .header("content-type", "application/json");
        for (k, v) in headers() {
            req = req.header(k, v);
        }
        let t0 = Instant::now();
        let mut resp = send.send_request(req.body(Full::new(body.clone())).unwrap()).await.unwrap();
        assert_eq!(resp.status(), 200);
        let mut got_first = false;
        while let Some(f) = resp.body_mut().frame().await {
            f.unwrap();
            if !got_first {
                first.push(t0.elapsed());
                got_first = true;
            }
        }
        total.push(t0.elapsed());
    }
    (first, total)
}

fn pct(v: &mut [Duration], p: f64) -> Duration {
    v.sort();
    v[((v.len() as f64 - 1.0) * p).round() as usize]
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "benchmark: run with --release --ignored --nocapture"]
async fn added_latency_streamed() {
    let mut events =
        vec![("response.created", json!({"type": "response.created", "response": {"id": "r"}}))];
    for i in 0..20 {
        events.push((
            "response.output_text.delta",
            json!({"type": "response.output_text.delta", "delta": format!("token {i} ")}),
        ));
    }
    events.push((
        "response.completed",
        json!({"type": "response.completed", "response": {"usage": {"input_tokens": 10, "output_tokens": 20}}}),
    ));
    let up = upstream(Behaviour::Reply {
        status: 200,
        content_type: "text/event-stream",
        chunks: sse(&events),
    })
    .await;
    let env = gateway(&format!(
        r#"{{"mode":"openai","key_file":"KEYFILE","upstream":"{}","models":["gpt-5"]}}"#,
        up.url
    ))
    .await;

    let tcp = tokio::net::TcpStream::connect(up.url.trim_start_matches("http://")).await.unwrap();
    tcp.set_nodelay(true).unwrap();
    let mut direct = connect(tcp).await;
    let mut via = connect(tokio::net::UnixStream::connect(&env.sock).await.unwrap()).await;

    run(&mut direct, WARMUP, Vec::new).await;
    run(&mut via, WARMUP, || env.tagged("local/bench")).await;
    let (mut d_first, mut d_total) = run(&mut direct, CALLS, Vec::new).await;
    let (mut g_first, mut g_total) = run(&mut via, CALLS, || env.tagged("local/bench")).await;

    let us = |d: Duration| d.as_secs_f64() * 1e6;
    println!("streamed calls: {CALLS} per path (after {WARMUP} warm-up), 22 SSE events each");
    for (name, d, g) in
        [("first byte", &mut d_first, &mut g_first), ("full stream", &mut d_total, &mut g_total)]
    {
        let (d50, d99, g50, g99) = (pct(d, 0.5), pct(d, 0.99), pct(g, 0.5), pct(g, 0.99));
        println!(
            "{name:>11}: direct p50 {:.0} us p99 {:.0} us | via gateway p50 {:.0} us p99 {:.0} us | added p50 {:.0} us p99 {:.0} us",
            us(d50),
            us(d99),
            us(g50),
            us(g99),
            us(g50) - us(d50),
            us(g99) - us(d99)
        );
    }
    let booked = std::fs::read_to_string(&env.spend).unwrap().lines().count();
    assert_eq!(booked, CALLS + WARMUP, "every call booked");
}
