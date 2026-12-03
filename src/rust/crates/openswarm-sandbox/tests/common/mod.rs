//! The provider journey shared by `process`, `apple` and `docker`: a fake edge per agent (a small
//! tokio HTTP server on a unix socket or a loopback port serving the world routes with a
//! `stubMove`), N sandboxes started at once, every fact read until `survivors`, start → ready
//! measured, each sandbox stopped and its proof checked. Evidence lands in
//! `$OPENSWARM_EVIDENCE_DIR/e2e/sandbox-<kind>/<stamp>/evidence.json` (default: the repository's
//! `.runs/rust-migration/evidence/<stamp>/`, never `output/` in this source tree).
//!
//! A provider journey whose host lacks the provider is `#[ignore]`d with its reason, so it is
//! reported as ignored rather than passed. A journey that asserted nothing writes no evidence:
//! `write_evidence` fails on zero assertions.
#![allow(dead_code)]

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

use openswarm_proto::Fact;
use openswarm_sandbox::{AgentSandbox, EdgeAddr, ImageSpec, PreparedImage, Provider, StopProof};
use serde_json::{json, Value};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{TcpListener, UnixListener},
};

/// Moves after which the fake world closes.
pub const MOVES_TO_CLOSE: usize = 3;
/// Sandboxes `assert_clean` has checked in this test binary: the workload counter `write_evidence`
/// is held to.
pub static ASSERTED: AtomicUsize = AtomicUsize::new(0);
const MAX_HEAD: usize = 16 * 1024;
const MAX_BODY: usize = 4 * 1024;
const MAX_MODEL_BODY: usize = 4 << 20;

#[derive(Default)]
pub struct World {
    pub state: &'static str,
    pub cursor: u64,
    pub moves: Vec<Value>,
    pub requests: Vec<String>,
    pub forged: usize,
    /// `/v1/responses` calls answered by the gateway's mock model.
    pub model_calls: usize,
    /// Answer `/world/rules` with 503, so the guest's `edge-rules` probes fail (the probe-failure
    /// journey).
    pub fail_rules: bool,
}

/// One agent's edge: identity is the listener, so every request on it is this agent's.
#[derive(Clone)]
pub struct FakeEdge {
    pub agent: String,
    pub world: Arc<Mutex<World>>,
}

impl FakeEdge {
    fn new(agent: &str) -> FakeEdge {
        let w = World { state: "waiting", ..World::default() };
        FakeEdge {
            agent: agent.rsplit('/').next().unwrap().to_string(),
            world: Arc::new(Mutex::new(w)),
        }
    }

    /// Serve on a unix socket (`apple`, `docker`): 0600, our user's.
    pub fn unix(agent: &str, path: &Path) -> FakeEdge {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::remove_file(path);
        let l = UnixListener::bind(path).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let e = FakeEdge::new(agent);
        let edge = e.clone();
        tokio::spawn(async move {
            while let Ok((c, _)) = l.accept().await {
                tokio::spawn(edge.clone().serve(c));
            }
        });
        e
    }

    /// Serve on a loopback port (`process`).
    pub async fn tcp(agent: &str) -> (FakeEdge, std::net::SocketAddr) {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let e = FakeEdge::new(agent);
        let edge = e.clone();
        tokio::spawn(async move {
            while let Ok((c, _)) = l.accept().await {
                tokio::spawn(edge.clone().serve(c));
            }
        });
        (e, addr)
    }

    /// One request per connection (the `swarm` tool's way), bounded head and body, `connection:
    /// close`.
    async fn serve(self, mut c: impl AsyncRead + AsyncWrite + Unpin) {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        let head_end = loop {
            if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break i + 4;
            }
            if buf.len() > MAX_HEAD {
                return;
            }
            match c.read(&mut chunk).await {
                Ok(0) | Err(_) => return,
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
            }
        };
        let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
        let mut lines = head.split("\r\n");
        let mut rl = lines.next().unwrap_or("").split(' ');
        let (method, target) =
            (rl.next().unwrap_or("").to_string(), rl.next().unwrap_or("").to_string());
        let mut len = 0usize;
        let mut forged = false;
        let cap = if target.starts_with("/v1/") { MAX_MODEL_BODY } else { MAX_BODY };
        for l in lines {
            let (k, v) = l.split_once(':').unwrap_or((l, ""));
            let k = k.trim().to_ascii_lowercase();
            if k == "content-length" {
                len = v.trim().parse().unwrap_or(0).min(cap);
            }
            forged |= k.starts_with("x-openswarm-");
        }
        let mut body = buf[head_end..].to_vec();
        while body.len() < len {
            match c.read(&mut chunk).await {
                Ok(0) | Err(_) => return,
                Ok(n) => body.extend_from_slice(&chunk[..n]),
            }
        }
        body.truncate(len);
        let (status, ctype, data) =
            if (method.as_str(), target.as_str()) == ("POST", "/v1/responses") {
                self.model(&body)
            } else {
                let (status, reply) = self.answer(&method, &target, &body, forged);
                (status, "application/json", reply.to_string().into_bytes())
            };
        let head = format!(
            "HTTP/1.1 {status} {}\r\ncontent-type: {ctype}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
            if status == 200 { "OK" } else { "Not Found" },
            data.len()
        );
        let _ = c.write_all(head.as_bytes()).await;
        let _ = c.write_all(&data).await;
        let _ = c.shutdown().await;
    }

    /// `POST /v1/responses`, answered by the gateway's mock model with its built-in script (`swarm
    /// view`, then `swarm act '<stubMove>'`, then a final text), as `openswarm gateway` in mock
    /// mode would behind the edge.
    fn model(&self, body: &[u8]) -> (u16, &'static str, Vec<u8>) {
        use openswarm_gateway::{
            mock::{render, turn, Script},
            usage::Api,
        };
        let Ok(Value::Object(req)) = serde_json::from_slice::<Value>(body) else {
            return (400, "application/json", br#"{"error":"not a JSON object"}"#.to_vec());
        };
        let n = {
            let mut w = self.world.lock().unwrap();
            w.model_calls += 1;
            w.requests.push("POST /v1/responses".into());
            w.model_calls
        };
        let script = Script::default();
        let stream = req.get("stream").and_then(Value::as_bool).unwrap_or(false);
        let model = req.get("model").and_then(Value::as_str).unwrap_or("mock").to_string();
        let t = turn(&script, Api::Responses, &req);
        let r = render(&script, Api::Responses, stream, &model, &format!("req{n}"), body.len(), &t);
        (200, r.content_type, r.body.to_vec())
    }

    fn answer(&self, method: &str, target: &str, body: &[u8], forged: bool) -> (u16, Value) {
        let (path, query) = target.split_once('?').unwrap_or((target, ""));
        let mut w = self.world.lock().unwrap();
        w.requests.push(format!("{method} {target}"));
        w.forged += usize::from(forged);
        match (method, path) {
            ("GET", "/world/rules") if w.fail_rules => (503, json!({"error": "told to fail"})),
            ("GET", "/world/rules") => (
                200,
                json!({"rules": "Echo back.", "actions": {"echo": "say a number"}, "budget": {"actions": 10},
                       "channels": {}, "durationS": 30}),
            ),
            ("GET", "/world/view") => {
                let mv = (w.state == "open").then(|| json!({"a": "echo", "n": w.moves.len() + 1}));
                (
                    200,
                    json!({"you": self.agent, "state": w.state, "cursor": w.cursor, "of": 1,
                           "actionsLeft": 10 - w.moves.len(), "secondsLeft": 30, "stubMove": mv}),
                )
            }
            ("POST", "/world/act") => {
                let act: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
                if w.state != "open" || act["a"] != "echo" {
                    return (200, json!({"ok": false, "error": "not now"}));
                }
                w.moves.push(act);
                w.cursor += 1;
                if w.moves.len() >= MOVES_TO_CLOSE {
                    w.state = "closed";
                }
                (200, json!({"ok": true, "n": w.moves.len()}))
            }
            ("GET", "/world/wait") => {
                let topics = query.split('&').find_map(|p| p.strip_prefix("topics=")).unwrap_or("");
                if w.state == "waiting" && topics.split(',').any(|t| t == "open") {
                    w.state = "open"; // the world opens when the runner first parks on it
                    return (200, json!({"ready": ["open"], "cursor": w.cursor}));
                }
                let ready = if w.state == "closed" { "closed" } else { "mine" };
                (200, json!({"ready": [ready], "cursor": w.cursor}))
            }
            _ => (404, json!({"error": "no such route"})),
        }
    }
}

/// What one sandbox did, for the evidence file.
pub struct AgentRun {
    pub agent: String,
    pub id: String,
    pub facts: Vec<Fact>,
    pub start_to_ready_ms: Option<u64>,
    pub start_call_ms: u64,
    pub proof: StopProof,
    pub edge: FakeEdge,
}

/// Start every sandbox at once (the provider bounds the parallelism), read each one's facts to the
/// end, stop it.
pub async fn journey(
    p: Arc<dyn Provider>,
    agents: Vec<(AgentSandbox, FakeEdge)>,
    limit: Duration,
) -> Vec<AgentRun> {
    try_journey(p, agents, limit).await.unwrap_or_else(|e| panic!("{e}"))
}

/// Collect every allocated sandbox's cleanup result before reporting a workload failure.
/// Returning errors from workers instead of panicking keeps a failed reader from cancelling
/// its siblings while they are starting or still own a sandbox.
pub async fn try_journey(
    p: Arc<dyn Provider>,
    agents: Vec<(AgentSandbox, FakeEdge)>,
    limit: Duration,
) -> Result<Vec<AgentRun>, String> {
    let mut set = tokio::task::JoinSet::new();
    for (i, (a, edge)) in agents.into_iter().enumerate() {
        let p = p.clone();
        set.spawn(async move {
            let t0 = Instant::now();
            let mut sb = p.start(&a).await.map_err(|e| format!("{}: start: {e:#}", a.agent))?;
            let start_call_ms = t0.elapsed().as_millis() as u64;
            let mut stream = None;
            let mut facts = Vec::new();
            let mut ready = None;
            let read = async {
                let reader = stream.insert(sb.facts().await.map_err(|e| format!("facts: {e:#}"))?);
                while let Some(f) = reader.next().await.map_err(|e| format!("facts: {e:#}"))? {
                    if f == Fact::Ready {
                        ready = Some(t0.elapsed().as_millis() as u64);
                    }
                    facts.push(f);
                }
                Ok::<_, String>(())
            };
            let mut errors = match tokio::time::timeout(limit, read).await {
                Ok(Ok(())) => Vec::new(),
                Ok(Err(e)) => vec![e],
                Err(_) => vec![format!("no survivors fact within {limit:?}")],
            };
            if let Some(reader) = &mut stream &&
                let Err(e) = reader.close().await
            {
                errors.push(format!("close facts: {e:#}"));
            }
            if !errors.is_empty() {
                let dir = evidence_root().join("journey-failures").join(format!(
                    "{}-{}-{i}",
                    std::process::id(),
                    a.run
                ));
                let saved = std::fs::create_dir_all(&dir).and_then(|()| {
                    std::fs::write(dir.join("facts.json"), serde_json::to_vec_pretty(&facts)?)
                });
                if let Err(e) = saved {
                    errors.push(format!("retain facts diagnostics: {e}"));
                }
                if let Err(e) = sb.collect_logs(&dir.join("logs")).await {
                    errors.push(format!("collect logs: {e:#}"));
                }
            }
            // Never let a read, diagnostic, or peer failure skip this sandbox's stop attempt.
            let stopped = sb.stop(Duration::from_secs(5)).await;
            if let Err(e) = &stopped {
                errors.push(format!("stop: {e:#}"));
            }
            if !errors.is_empty() {
                return Err(format!("{}: {}", a.agent, errors.join("; ")));
            }
            let proof = stopped.map_err(|e| format!("{}: stop: {e:#}", a.agent))?;
            Ok((
                i,
                AgentRun {
                    agent: a.agent,
                    id: sb.id().to_string(),
                    facts,
                    start_to_ready_ms: ready,
                    start_call_ms,
                    proof,
                    edge,
                },
            ))
        });
    }
    let mut runs = Vec::new();
    let mut errors = Vec::new();
    while let Some(result) = set.join_next().await {
        match result {
            Ok(Ok(run)) => runs.push(run),
            Ok(Err(e)) => errors.push(e),
            Err(e) => errors.push(format!("journey worker failed: {e}")),
        }
    }
    if !errors.is_empty() {
        return Err(errors.join("\n"));
    }
    runs.sort_by_key(|r| r.0);
    Ok(runs.into_iter().map(|r| r.1).collect())
}

/// The facts every journey must show: ready, every probe ok (`detail` checked by the caller),
/// runner exited 0, survivors 0, the scripted client's moves played through the edge, the forged
/// header sent, the stop proven.
pub fn assert_clean(r: &AgentRun, probes: usize) {
    let kinds: Vec<&Fact> = r.facts.iter().collect();
    assert!(kinds.contains(&&Fact::Ready), "{}: {:?}", r.agent, r.facts);
    let ps: Vec<_> = r.facts.iter().filter(|f| matches!(f, Fact::Probe { .. })).collect();
    assert_eq!(ps.len(), probes, "{}: {ps:?}", r.agent);
    assert!(ps.iter().all(|f| matches!(f, Fact::Probe { ok: true, .. })), "{}: {ps:?}", r.agent);
    let done: Vec<_> = r
        .facts
        .iter()
        .filter_map(|f| if let Fact::Done { why } = f { Some(why.as_str()) } else { None })
        .collect();
    assert_eq!(done, ["runner exited 0"], "{}: {:?}", r.agent, r.facts);
    assert_eq!(r.facts.last(), Some(&Fact::Survivors { n: 0 }), "{}", r.agent);
    let w = r.edge.world.lock().unwrap();
    let ns: Vec<u64> = w.moves.iter().map(|m| m["n"].as_u64().unwrap()).collect();
    assert_eq!(ns, (1..=MOVES_TO_CLOSE as u64).collect::<Vec<_>>(), "{}", r.agent);
    assert!(!r.proof.checks.is_empty());
    ASSERTED.fetch_add(1, Ordering::SeqCst);
}

/// The evidence root: `OPENSWARM_EVIDENCE_DIR`, else
/// `<repository>/.runs/rust-migration/evidence/<stamp>`.
pub fn evidence_root() -> PathBuf {
    if let Some(given) = std::env::var_os("OPENSWARM_EVIDENCE_DIR") {
        return PathBuf::from(given);
    }
    let stamp = time::OffsetDateTime::now_utc()
        .format(time::macros::format_description!("[year][month][day]T[hour][minute][second]Z"))
        .unwrap();
    root().ancestors().nth(2).unwrap().join(".runs/rust-migration/evidence").join(stamp)
}

/// `<evidence root>/e2e/sandbox-<kind>/<stamp>/evidence.json`, and a summary on stdout. Fails when
/// no sandbox was checked: evidence of nothing is not evidence.
pub fn write_evidence(
    kind: &str,
    image: &PreparedImage,
    runs: &[AgentRun],
    extra: Value,
) -> PathBuf {
    assert!(!runs.is_empty(), "{kind}: no sandbox ran");
    assert!(
        ASSERTED.load(Ordering::SeqCst) > 0,
        "{kind}: no sandbox was checked with assert_clean"
    );
    let stamp = time::OffsetDateTime::now_utc()
        .format(time::macros::format_description!("[year][month][day]T[hour][minute][second]"))
        .unwrap();
    let dir = evidence_root().join("e2e").join(format!("sandbox-{kind}")).join(stamp);
    std::fs::create_dir_all(&dir).unwrap();
    let agents: Vec<Value> = runs
        .iter()
        .map(|r| {
            let w = r.edge.world.lock().unwrap();
            json!({
                "agent": r.agent, "sandbox": r.id, "start_call_ms": r.start_call_ms,
                "start_to_ready_ms": r.start_to_ready_ms, "facts": r.facts, "moves": w.moves,
                "edge_requests": w.requests.len(), "forged_header_requests": w.forged, "model_calls": w.model_calls,
                "stop_proof": r.proof,
            })
        })
        .collect();
    let ev = json!({"provider": kind, "image": image, "agents": agents, "extra": extra});
    let path = dir.join("evidence.json");
    std::fs::write(&path, serde_json::to_string_pretty(&ev).unwrap()).unwrap();
    println!("evidence: {}", path.display());
    println!("image: {} {} ({})", image.reference, image.digest, image.runtime);
    for r in runs {
        println!(
            "{}: start call {} ms, start → ready {:?} ms, {} facts, proof: {}",
            r.agent,
            r.start_call_ms,
            r.start_to_ready_ms,
            r.facts.len(),
            r.proof.checks.join("; ")
        );
    }
    path
}

pub fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).ancestors().nth(2).unwrap().to_path_buf()
}

/// A fresh short directory under /tmp (unix socket paths must stay short).
pub fn short_tmp(tag: &str) -> PathBuf {
    let d = PathBuf::from(format!("/tmp/osb-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// One agent's request, with the settings of a short scripted game.
pub fn agent(
    run: &str,
    n: usize,
    edge: EdgeAddr,
    facts: PathBuf,
    image: &PreparedImage,
) -> AgentSandbox {
    // The host recipe's explicit finite limits for one CPU, 512 MiB and two episodes.
    let settings: BTreeMap<String, String> = [
        ("client", "scripted"),
        ("episodes", "2"),
        ("linger_s", "30"),
        ("pids", "256"),
        ("cpu_quota", "100000 100000"),
        ("mem_mib", "149"),
        ("work_mib", "113"),
        ("tmp_mib", "37"),
    ]
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .into();
    AgentSandbox {
        run: run.into(),
        agent: format!("local/agent-{n}"),
        edge,
        facts,
        cpus: 1,
        memory_mib: 512,
        image: image.clone(),
        settings,
    }
}

pub fn image(reference: &str) -> ImageSpec {
    ImageSpec { reference: reference.into() }
}
