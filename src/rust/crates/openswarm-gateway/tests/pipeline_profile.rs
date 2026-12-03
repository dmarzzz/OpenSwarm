//! Bounded on-host component profile, using the real gateway and durable ledger with a local
//! synthetic upstream. This is neither a native isolation test nor a swarm throughput result.
//! Run the ignored matrix in release mode, without other tests. Capture stdout as evidence.
//! `OPENSWARM_PROFILE_SOURCE` (40 hex) and `OPENSWARM_PROFILE_HOST_RECEIPT_SHA256` (64 hex)
//! bind the operator's source/host receipts; this test does not authenticate those receipts.
//! The separate trace test requires `OPENSWARM_PROFILE_ARM=0..15`; its latencies must not be
//! pooled with the untraced matrix. No provider service or real credential is used.

mod common;

use std::{
    collections::{BTreeMap, BTreeSet},
    io::{BufRead as _, Read as _},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use bytes::Bytes;
use common::{gateway, sse, upstream, Behaviour, Env};
use http_body_util::{BodyExt as _, Full};
use hyper::{client::conn::http1::SendRequest, Request};
use hyper_util::rt::TokioIo;
use openswarm_gateway::bodies::BODIES;
use serde_json::{json, Value};
use sha2::{Digest as _, Sha256};
use tokio::task::{JoinHandle, JoinSet};

const SCORED: usize = 128;
const WARMUP: usize = 16;
const DEADLINE: Duration = Duration::from_secs(120);

struct Client {
    send: SendRequest<Full<Bytes>>,
    connection: JoinHandle<Result<(), hyper::Error>>,
}

struct Sample {
    first_ns: u64,
    stream_ns: u64,
}

#[derive(Clone, Copy)]
struct Arm {
    order: usize,
    bytes: usize,
    concurrency: usize,
    bodies: bool,
}

fn arms() -> Vec<Arm> {
    let mut out = Vec::new();
    for bytes in [4096, 262_144] {
        for concurrency in [1, 10] {
            // Two adjacent matched pairs, off/on then on/off. There is no replacement sampling.
            for bodies in [false, true, true, false] {
                out.push(Arm { order: out.len(), bytes, concurrency, bodies });
            }
        }
    }
    out
}

fn pin(name: &str, len: usize) -> String {
    let value = std::env::var(name).expect("an explicit operator receipt pin");
    assert!(value.len() == len && value.bytes().all(|b| b.is_ascii_hexdigit()));
    value
}

fn ns(d: Duration) -> u64 {
    d.as_nanos().try_into().expect("bounded profile duration")
}

// Linux process counters include every thread in this component test, including synthetic clients.
// Reads are outside the latency clocks but are not atomic with each other. Their bounded overhead
// and CPU tick quantization are retained rather than presented as sub-tick CPU precision.
struct ProcessCost {
    start_ticks: u64,
    user_ticks: u64,
    system_ticks: u64,
    io: BTreeMap<String, u64>,
    read_ns: u64,
}

impl ProcessCost {
    fn read() -> Self {
        let began = Instant::now();
        let stat = std::fs::read_to_string("/proc/self/stat").unwrap();
        let fields: Vec<_> = stat.rsplit_once(')').unwrap().1.split_whitespace().collect();
        let number = |i: usize| fields[i].parse::<u64>().expect("process stat counter");
        let values = std::fs::read_to_string("/proc/self/io").unwrap();
        let io = values
            .lines()
            .map(|line| {
                let (name, value) = line.split_once(':').unwrap();
                (name.to_owned(), value.trim().parse::<u64>().expect("process I/O counter"))
            })
            .collect::<BTreeMap<_, _>>();
        assert_eq!(
            io.keys().map(String::as_str).collect::<Vec<_>>(),
            [
                "cancelled_write_bytes",
                "rchar",
                "read_bytes",
                "syscr",
                "syscw",
                "wchar",
                "write_bytes"
            ]
        );
        Self {
            start_ticks: number(19),
            user_ticks: number(11),
            system_ticks: number(12),
            io,
            read_ns: ns(began.elapsed()),
        }
    }

    fn value(&self) -> Value {
        json!({"start_ticks": self.start_ticks, "user_ticks": self.user_ticks,
            "system_ticks": self.system_ticks, "io": self.io, "snapshot_read_ns": self.read_ns})
    }

    fn delta(&self, after: &Self, scope: &str) -> Value {
        assert_eq!(self.start_ticks, after.start_ticks, "same process incarnation");
        let subtract =
            |before: u64, after: u64| after.checked_sub(before).expect("monotonic process counter");
        let io: BTreeMap<_, _> = self
            .io
            .iter()
            .map(|(name, before)| (name, subtract(*before, after.io[name])))
            .collect();
        let ticks: u64 = std::env::var("OPENSWARM_PROFILE_CLK_TCK")
            .expect("host-receipt SC_CLK_TCK")
            .parse()
            .unwrap();
        assert!((1..=1_000_000).contains(&ticks));
        json!({"scope": scope, "before": self.value(), "after": after.value(),
            "user_ticks": subtract(self.user_ticks, after.user_ticks),
            "system_ticks": subtract(self.system_ticks, after.system_ticks),
            "clock_ticks_per_second": ticks, "counter_quantum_ns": 1_000_000_000_u64 / ticks,
            "io_delta": io,
            "measurement_caveat": "process-wide, non-atomic snapshots; CPU below one tick is unresolved; logical I/O includes bounded snapshot reads, not solely storage traffic"})
    }
}

fn process_context() -> Value {
    let cgroup = std::fs::read_to_string("/proc/self/cgroup").unwrap();
    let membership = cgroup
        .lines()
        .find_map(|line| line.strip_prefix("0::"))
        .expect("unified cgroup v2 membership");
    let relative = membership.strip_prefix('/').expect("absolute cgroup membership");
    assert!(Path::new(relative).components().all(|c| matches!(c, std::path::Component::Normal(_))));
    let root = Path::new("/sys/fs/cgroup");
    let mut current = root.join(relative);
    let mut limits = Vec::new();
    loop {
        let limit = match std::fs::read_to_string(current.join("cpu.max")) {
            Ok(value) => json!({"available": true, "value": value.trim()}),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                json!({"available": false, "reason": "absent"})
            }
            Err(error) => panic!("CPU controller read failed: {error}"),
        };
        limits.push(json!({"cgroup": current.strip_prefix(root).unwrap(), "cpu_max": limit}));
        if current == root {
            break;
        }
        assert!(limits.len() < 64 && current.pop(), "bounded cgroup ancestry");
    }
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    let allowed = status
        .lines()
        .find_map(|line| line.strip_prefix("Cpus_allowed_list:"))
        .expect("process CPU allowance")
        .trim();
    let floor_before = ProcessCost::read();
    let floor_after = ProcessCost::read();
    json!({
        "back_to_back_snapshot_floor": floor_before.delta(&floor_after, "no intervening workload; observed snapshot overhead floor"),
        "boot_id": std::fs::read_to_string("/proc/sys/kernel/random/boot_id").unwrap().trim(),
        "kernel": std::fs::read_to_string("/proc/sys/kernel/osrelease").unwrap().trim(),
        "cpuinfo_sha256": hex::encode(Sha256::digest(std::fs::read("/proc/cpuinfo").unwrap())),
        "cpus_allowed_list": allowed, "membership": membership, "cpu_max_ancestors": limits,
        "scope": "component process owns gateway, fake upstream, and clients; no native service caps"
    })
}

fn distribution(values: &[u64]) -> Value {
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    let at = |percent: usize| sorted[((sorted.len() - 1) * percent + 50) / 100];
    json!({"n": sorted.len(), "p50_ns": at(50), "p95_ns": at(95), "p99_ns": at(99),
        "max_ns": sorted.last(), "sum_ns": sorted.iter().sum::<u64>()})
}

/// Exactly the requested SSE wire bytes in 22 events, with fixed, declared synthetic usage.
fn response(bytes: usize) -> Vec<String> {
    let events = |padding: usize| {
        let mut events = vec![(
            "response.created",
            json!({
                "type": "response.created", "response": {"id": "profile-response"}
            }),
        )];
        for i in 0..20 {
            events.push((
                "response.output_text.delta",
                json!({
                    "type": "response.output_text.delta",
                    "delta": "x".repeat(padding / 20 + usize::from(i < padding % 20))
                }),
            ));
        }
        events.push((
            "response.completed",
            json!({
                "type": "response.completed", "response": {"usage": {
                    "input_tokens": 16, "output_tokens": bytes / 4
                }}
            }),
        ));
        sse(&events)
    };
    let base: usize = events(0).iter().map(String::len).sum();
    let chunks = events(bytes.checked_sub(base).expect("SSE framing fits target"));
    assert_eq!(chunks.iter().map(String::len).sum::<usize>(), bytes);
    chunks
}

async fn clients(env: &Env, n: usize) -> Vec<Client> {
    let mut out = Vec::new();
    for _ in 0..n {
        let io = tokio::net::UnixStream::connect(&env.sock).await.unwrap();
        let (send, connection) =
            hyper::client::conn::http1::handshake(TokioIo::new(io)).await.unwrap();
        out.push(Client { send, connection: tokio::spawn(connection) });
    }
    out
}

async fn batch(
    env: Arc<Env>,
    clients: Vec<Client>,
    calls: usize,
    expected: [u8; 32],
    bytes: usize,
) -> (Vec<Client>, Vec<Sample>) {
    let concurrency = clients.len();
    let mut tasks = JoinSet::new();
    for (worker, mut client) in clients.into_iter().enumerate() {
        let env = env.clone();
        tasks.spawn(async move {
            let body = Bytes::from(
                json!({
                    "model": "gpt-5", "stream": true, "input": "deterministic profile prompt",
                    "max_output_tokens": 70_000
                })
                .to_string(),
            );
            let mut samples = Vec::new();
            for _ in (worker..calls).step_by(concurrency) {
                client.send.ready().await.unwrap();
                let mut req = Request::post("/v1/responses")
                    .header("host", "profile")
                    .header("content-type", "application/json");
                for (key, value) in env.tagged(&format!("local/profile-{worker}")) {
                    req = req.header(key, value);
                }
                let started = Instant::now();
                let mut reply = client
                    .send
                    .send_request(req.body(Full::new(body.clone())).unwrap())
                    .await
                    .unwrap();
                assert_eq!(reply.status(), 200);
                let mut first = None;
                let mut frames = Vec::new();
                while let Some(frame) = reply.body_mut().frame().await {
                    if let Ok(data) = frame.unwrap().into_data() {
                        if !data.is_empty() && first.is_none() {
                            first = Some(ns(started.elapsed()));
                        }
                        frames.push(data);
                    }
                }
                let stream_ns = ns(started.elapsed());
                // Validate exact bytes after stopping the request latency clock. Overall batch
                // throughput still includes this client validation, identically in both arms.
                assert_eq!(frames.iter().map(Bytes::len).sum::<usize>(), bytes);
                let mut hash = Sha256::new();
                for frame in frames {
                    hash.update(frame);
                }
                assert_eq!(<[u8; 32]>::from(hash.finalize()), expected);
                samples.push(Sample { first_ns: first.expect("nonempty SSE"), stream_ns });
            }
            (client, samples)
        });
    }
    let mut clients = Vec::new();
    let mut samples = Vec::new();
    while let Some(result) = tasks.join_next().await {
        let (client, part) = result.expect("owned request worker completed");
        clients.push(client);
        samples.extend(part);
    }
    assert_eq!(samples.len(), calls);
    (clients, samples)
}

async fn idle(env: &Env) {
    tokio::time::timeout(Duration::from_secs(30), async {
        while env.gw.totals()["in_flight"].as_u64() != Some(0) {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("all accounting and body-enqueue call tasks drained");
}

fn file_pin(path: &Path) -> Value {
    let mut file = std::fs::File::open(path).unwrap();
    let mut hash = Sha256::new();
    let mut bytes = 0_u64;
    let mut buf = [0; 65536];
    loop {
        let n = file.read(&mut buf).unwrap();
        if n == 0 {
            break;
        }
        bytes += n as u64;
        hash.update(&buf[..n]);
    }
    json!({"bytes": bytes, "sha256": hex::encode(hash.finalize())})
}

async fn one(arm: Arm, source: &str, host: &str, mode: &str) -> PathBuf {
    let chunks = response(arm.bytes);
    let expected: [u8; 32] = Sha256::digest(chunks.concat().as_bytes()).into();
    let up =
        upstream(Behaviour::Reply { status: 200, content_type: "text/event-stream", chunks }).await;
    let env = Arc::new(
        gateway(
            &json!({
                "mode": "openai", "key_file": "KEYFILE", "upstream": up.url,
                "models": ["gpt-5"], "agent": {"max_output_tokens": 70_000},
                "record_bodies": arm.bodies, "drain_s": 30, "timeout_s": 30
            })
            .to_string(),
        )
        .await,
    );
    let clients = clients(&env, arm.concurrency).await;
    let (clients, _) = batch(env.clone(), clients, WARMUP, expected, arm.bytes).await;
    idle(&env).await;
    env.gw.ledger().flush_bodies().await;
    env.wait_settled().await;
    let warm_projections = env.clone();
    tokio::task::spawn_blocking(move || warm_projections.gw.test_flush_calls()).await.unwrap();

    let cpu_before = ProcessCost::read();
    let started = Instant::now();
    let (clients, samples) = batch(env.clone(), clients, SCORED, expected, arm.bytes).await;
    let responses_ns = ns(started.elapsed());
    idle(&env).await;
    let call_tasks_drained_ns = ns(started.elapsed());
    // Accounting shutdown drains and seals its record. This timing includes durable finalization,
    // unlike full-stream latency, which can end before settlement and body capture complete.
    let seal_started = Instant::now();
    let sealed = env.gw.shutdown().await.expect("complete durable accounting seal");
    let seal_ns = ns(seal_started.elapsed());
    let projection_started = Instant::now();
    let projections = env.clone();
    tokio::task::spawn_blocking(move || projections.gw.test_flush_calls()).await.unwrap();
    let calls_projection_drain_ns = ns(projection_started.elapsed());
    let sealed_and_projected_ns = ns(started.elapsed());
    let cpu_after = ProcessCost::read();
    for client in clients {
        drop(client.send);
        client.connection.await.expect("connection task joined").expect("clean connection close");
    }
    let verified = env.verify().expect("journal and spend replay match");
    assert!(sealed.complete && verified.complete && verified.sealed && verified.spend_reconciled);
    assert_eq!(verified.calls, (SCORED + WARMUP) as u64);
    assert_eq!(verified.held_reservations, 0);
    assert_eq!(verified.storage_failures, 0);
    assert_eq!(verified.unknown_settlements + verified.uncertain_settlements, 0);
    let spend = env.spend_lines();
    assert_eq!(spend.len(), SCORED + WARMUP);
    for line in &spend {
        assert_eq!(
            (line.status, line.basis.as_str(), line.input_tokens, line.output_tokens),
            (200, "usage", 16, (arm.bytes / 4) as u64)
        );
    }
    let spend_calls: BTreeSet<_> = spend.iter().map(|line| line.call.unwrap()).collect();
    assert_eq!(spend_calls.len(), SCORED + WARMUP);
    let mut record_counts = BTreeMap::<String, usize>::new();
    for kind in env.kinds() {
        *record_counts.entry(kind).or_default() += 1;
    }
    for kind in ["reserve", "dispatch", "settle"] {
        assert_eq!(record_counts.get(kind).copied(), Some(SCORED + WARMUP));
    }
    let calls = env.calls_lines();
    assert_eq!(calls.len(), SCORED + WARMUP);
    assert!(calls.iter().all(|row| row["phase"] == "dispatched"));
    assert_eq!(
        calls.iter().map(|row| row["call"].as_u64().unwrap()).collect::<BTreeSet<_>>(),
        spend_calls
    );
    let public = env.public_lines();
    assert_eq!(public.len(), 2 * (SCORED + WARMUP));
    for phase in ["dispatched", "settled"] {
        let rows: Vec<_> = public.iter().filter(|row| row["phase"] == phase).collect();
        assert_eq!(rows.len(), SCORED + WARMUP);
        assert_eq!(
            rows.iter().map(|row| row["call"].as_u64().unwrap()).collect::<BTreeSet<_>>(),
            spend_calls
        );
    }
    assert_eq!(up.seen.lock().unwrap().len(), SCORED + WARMUP);
    let totals = env.gw.totals();
    assert_eq!(totals["calls_log"]["dropped"].as_u64(), Some(0));
    assert_eq!(totals["calls_log"]["failed"].as_u64(), Some(0));
    let body_pin = if arm.bodies {
        assert!(env.gw.ledger().bodies_stopped().is_none());
        let path = env.dir.join(BODIES);
        let mut count = 0;
        let mut body_calls = BTreeSet::new();
        for line in std::io::BufReader::new(std::fs::File::open(&path).unwrap()).lines() {
            let value: Value = serde_json::from_str(&line.unwrap()).unwrap();
            assert_eq!(value["truncated"], json!({"request": false, "response": false}));
            assert_eq!(value["status"], 200);
            assert!(body_calls.insert(value["call"].as_u64().unwrap()));
            let response = value["responseBody"].as_str().expect("untruncated SSE text");
            assert_eq!(response.len(), arm.bytes);
            assert_eq!(<[u8; 32]>::from(Sha256::digest(response.as_bytes())), expected);
            count += 1;
        }
        assert_eq!(count, SCORED + WARMUP);
        assert_eq!(body_calls, spend_calls);
        let private = file_pin(&path);
        assert_eq!(private, file_pin(&env.public_bodies));
        private
    } else {
        assert!(!env.dir.join(BODIES).exists());
        assert_eq!(std::fs::metadata(&env.public_bodies).unwrap().len(), 0);
        Value::Null
    };
    let first: Vec<_> = samples.iter().map(|s| s.first_ns).collect();
    let stream: Vec<_> = samples.iter().map(|s| s.stream_ns).collect();
    println!(
        "{}",
        json!({
            "schema": "openswarm.component.gateway-pipeline-profile.v1", "mode": mode,
            "source": source, "host_receipt_sha256": host, "pid": std::process::id(),
            "arm": arm.order, "record_bodies": arm.bodies, "concurrency": arm.concurrency,
            "response_bytes": arm.bytes, "response_sha256": hex::encode(expected), "sse_events": 22,
            "scored_calls": SCORED, "warmup_calls": WARMUP, "first_byte": distribution(&first),
            "full_stream": distribution(&stream), "raw_first_ns": first, "raw_stream_ns": stream,
            "batch_responses_ns": responses_ns, "batch_call_tasks_drained_ns": call_tasks_drained_ns,
            "idle_poll_ms": 1, "seal_ns": seal_ns,
            "batch_sealed_and_projected_ns": sealed_and_projected_ns,
            "endpoint_scope": "ledger sealed plus body/call projection barriers; before connection/runtime teardown",
            "process_cost": cpu_before.delta(&cpu_after, "scored requests through ledger seal and body/call projection barriers; aggregate gateway/upstream/client incl inline response checks; excludes fixture creation, warmup, post-measurement file verification and runtime teardown"),
            "calls_projection_drain_ns": calls_projection_drain_ns,
            "journal": file_pin(&env.ledger), "spend": file_pin(&env.spend), "bodies": body_pin,
            "journal_record_counts": record_counts,
            "verified_calls": verified.calls, "accounting_complete": true, "security_acceptance": false
        })
    );
    env.dir.clone()
}

fn profile(selected: Option<usize>, mode: &str) {
    let source = pin("OPENSWARM_PROFILE_SOURCE", 40);
    let host = pin("OPENSWARM_PROFILE_HOST_RECEIPT_SHA256", 64);
    let context = process_context();
    let probe = openswarm_gateway::testdir::new("profile-path");
    let short = probe.join("gw-admin.sock").as_os_str().len() < 100;
    std::fs::remove_dir(&probe).unwrap();
    assert!(short, "use an owned short real-disk gateway-tests root before profiling");
    for arm in arms().into_iter().filter(|a| selected.is_none_or(|n| n == a.order)) {
        println!(
            "{}",
            json!({"schema": "openswarm.component.gateway-profile-start.v1",
            "mode": mode, "arm": arm.order, "source": source, "host_receipt_sha256": host,
            "pid": std::process::id(), "process": context})
        );
        // Each arm owns its runtime, including the historical helper's upstream listener tasks.
        // Dropping it stops those tasks; Env removes only its unique run directory on failure too.
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .enable_all()
            .build()
            .unwrap();
        let owned = runtime.block_on(async {
            tokio::time::timeout(DEADLINE, one(arm, &source, &host, mode))
                .await
                .expect("bounded component arm")
        });
        runtime.shutdown_timeout(Duration::from_secs(5));
        assert!(!owned.exists(), "the historical fixture removed its unique owned directory");
        println!(
            "{}",
            json!({"schema": "openswarm.component.gateway-profile-cleanup.v1",
            "arm": arm.order, "owned_directory_removed": true})
        );
    }
}

#[test]
#[ignore = "release component profile: 16 arms, 2304 local synthetic requests"]
fn gateway_pipeline_matrix() {
    profile(None, "untraced");
}

#[test]
#[ignore = "separate syscall attribution; never pool its timings with the matrix"]
fn gateway_pipeline_trace_arm() {
    let order: usize = std::env::var("OPENSWARM_PROFILE_ARM")
        .expect("one explicit arm")
        .parse()
        .expect("arm index");
    assert!(order < 16);
    profile(Some(order), "syscall-summary");
}
