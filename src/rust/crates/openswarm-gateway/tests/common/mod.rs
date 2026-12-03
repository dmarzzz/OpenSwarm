//! Shared harness: a fake upstream (a hyper server in the test), a gateway with its ledger in a run
//! directory on a real filesystem (`.runs/gateway-tests`, never `/tmp`), its model and admin
//! sockets, and a client.
#![allow(dead_code)]

use std::{
    convert::Infallible,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

use bytes::Bytes;
use http_body_util::{combinators::BoxBody, BodyExt, Full};
use hyper::{
    body::{Frame, Incoming},
    header::HeaderMap,
    Request, Response, StatusCode,
};
use hyper_util::rt::TokioIo;
use openswarm_gateway::{journal::Summary, server, Config, Faults, Gateway, Public};
use openswarm_proto::Spend;
use serde_json::Value;
use tokio::{
    net::{TcpListener, UnixStream},
    sync::{broadcast, mpsc, Notify},
};

pub const KEY: &str = "sk-test-SECRET-0123456789abcdef";
pub const SECRET: &[u8] = b"edge-secret-for-tests";
pub const RUN: &str = "r-test";

/// What the fake upstream does with the next requests.
#[derive(Clone)]
pub enum Behaviour {
    /// Reply with these chunks (as given), content type and status.
    Reply { status: u16, content_type: &'static str, chunks: Vec<String> },
    /// Send `head`, wait for `go`, then send `tail` chunks.
    Gated { head: String, go: Arc<Notify>, tail: Vec<String> },
    /// Read the request, then close the connection without a response.
    CloseAfterRead,
    /// Read the request, then never answer (until the gateway's timeout).
    Stall,
}

pub struct Seen {
    pub headers: HeaderMap,
    pub path: String,
    pub body: Value,
}

pub struct Upstream {
    pub url: String,
    pub behaviour: Arc<Mutex<Behaviour>>,
    pub seen: Arc<Mutex<Vec<Seen>>>,
}

type Body = BoxBody<Bytes, Infallible>;

/// Run inside the fake upstream's request handler, after the request is read and before the reply.
pub type Hook = Arc<dyn Fn() + Send + Sync>;

pub async fn upstream(b: Behaviour) -> Upstream {
    upstream_with(b, None).await
}

/// A fake upstream that runs `hook` on every request it receives, before answering.
pub async fn upstream_with(b: Behaviour, hook: Option<Hook>) -> Upstream {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", l.local_addr().unwrap());
    let behaviour = Arc::new(Mutex::new(b));
    let seen: Arc<Mutex<Vec<Seen>>> = Arc::default();
    let (bh, sn) = (behaviour.clone(), seen.clone());
    tokio::spawn(async move {
        loop {
            let (s, _) = l.accept().await.unwrap();
            s.set_nodelay(true).unwrap();
            let (bh, sn, hook) = (bh.clone(), sn.clone(), hook.clone());
            tokio::spawn(async move {
                let svc = hyper::service::service_fn(move |req: Request<Incoming>| {
                    let (bh, sn, hook) = (bh.clone(), sn.clone(), hook.clone());
                    async move {
                        let (parts, body) = req.into_parts();
                        let body = body.collect().await.unwrap().to_bytes();
                        sn.lock().unwrap().push(Seen {
                            headers: parts.headers,
                            path: parts.uri.path().to_string(),
                            body: serde_json::from_slice(&body).unwrap_or(Value::Null),
                        });
                        if let Some(h) = &hook {
                            h();
                        }
                        let b = bh.lock().unwrap().clone();
                        match b {
                            Behaviour::CloseAfterRead => Err("closing"),
                            Behaviour::Stall => {
                                tokio::time::sleep(Duration::from_secs(3600)).await;
                                Err("stalled")
                            }
                            b => Ok::<_, &str>(reply(b)),
                        }
                    }
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(TokioIo::new(s), svc)
                    .await;
            });
        }
    });
    Upstream { url, behaviour, seen }
}

fn reply(b: Behaviour) -> Response<Body> {
    match b {
        Behaviour::Reply { status, content_type, chunks } => {
            let (tx, rx) = mpsc::channel::<Bytes>(64);
            tokio::spawn(async move {
                for c in chunks {
                    if tx.send(Bytes::from(c)).await.is_err() {
                        return;
                    }
                }
            });
            Response::builder()
                .status(status)
                .header("content-type", content_type)
                .header("x-upstream-secret-header", "must-not-pass")
                .body(BoxBody::new(ChanBody(rx)))
                .unwrap()
        }
        Behaviour::Gated { head, go, tail } => {
            let (tx, rx) = mpsc::channel::<Bytes>(64);
            tokio::spawn(async move {
                let _ = tx.send(Bytes::from(head)).await;
                go.notified().await;
                for c in tail {
                    let _ = tx.send(Bytes::from(c)).await;
                }
            });
            Response::builder()
                .status(200)
                .header("content-type", "text/event-stream")
                .body(BoxBody::new(ChanBody(rx)))
                .unwrap()
        }
        Behaviour::CloseAfterRead | Behaviour::Stall => unreachable!(),
    }
}

/// A response body fed from a channel.
pub struct ChanBody(pub mpsc::Receiver<Bytes>);

impl http_body::Body for ChanBody {
    type Data = Bytes;
    type Error = Infallible;
    fn poll_frame(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<Frame<Bytes>, Infallible>>> {
        self.0.poll_recv(cx).map(|o| o.map(|b| Ok(Frame::data(b))))
    }
}

pub fn sse(chunks: &[(&str, Value)]) -> Vec<String> {
    chunks
        .iter()
        .map(|(e, d)| {
            if e.is_empty() {
                format!("data: {d}\n\n")
            } else {
                format!("event: {e}\ndata: {d}\n\n")
            }
        })
        .collect()
}

pub struct Env {
    /// The run directory: ledger.jsonl, ledger.lock, ledger.json, spend.jsonl, the sockets, the
    /// key.
    pub dir: PathBuf,
    pub sock: PathBuf,
    pub admin: PathBuf,
    pub spend: PathBuf,
    /// The public projection of every call (N4).
    pub public: PathBuf,
    /// The public copy of `bodies.jsonl` (N4), written only with `record_bodies`.
    pub public_bodies: PathBuf,
    pub calls: PathBuf,
    pub ledger: PathBuf,
    pub gw: Arc<Gateway>,
    pub booked: broadcast::Receiver<Spend>,
    pub config: String,
    next: AtomicU64,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl Drop for Env {
    fn drop(&mut self) {
        for t in &self.tasks {
            t.abort();
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// A gateway serving `config` (JSON; `KEYFILE` is replaced by the key file's path).
pub async fn gateway(config: &str) -> Env {
    gateway_with(config, Faults::default()).await
}

/// A gateway with fault injection.
pub async fn gateway_with(config: &str, faults: Faults) -> Env {
    gateway_with_capture(config, faults, None).await
}

/// Same real-socket harness with optional bounded typed capture; ordinary callers stay disabled.
pub async fn gateway_with_capture(
    config: &str,
    faults: Faults,
    capture: Option<openswarm_gateway::capture::Capture>,
) -> Env {
    let dir = openswarm_gateway::testdir::new("g");
    let keyfile = dir.join("key");
    std::fs::write(&keyfile, format!("{KEY}\n")).unwrap();
    std::fs::set_permissions(&keyfile, std::fs::Permissions::from_mode(0o600)).unwrap();
    let config = config.replace("KEYFILE", keyfile.to_str().unwrap());
    let cfg = Config::from_json(&config).unwrap();
    // every test gateway also publishes to a pre-created `public/calls.jsonl` and
    // `public/bodies.jsonl` (LIVE_API N4)
    let public = dir.join("public-calls.jsonl");
    std::fs::write(&public, b"").unwrap();
    let public_bodies = dir.join("public-bodies.jsonl");
    std::fs::write(&public_bodies, b"").unwrap();
    let gw = Gateway::open_publishing_with_capture(
        cfg,
        SECRET.to_vec(),
        &dir,
        RUN,
        faults,
        Public { calls: Some(&public), bodies: Some(&public_bodies) },
        capture,
    )
    .unwrap();
    let mut env = Env {
        sock: dir.join("gw.sock"),
        admin: dir.join("gw-admin.sock"),
        spend: dir.join("spend.jsonl"),
        calls: dir.join("calls.jsonl"),
        public,
        public_bodies,
        ledger: dir.join("ledger.jsonl"),
        booked: gw.subscribe(),
        gw,
        config,
        dir,
        next: AtomicU64::new(0),
        tasks: Vec::new(),
    };
    env.spawn();
    env
}

impl Env {
    fn spawn(&mut self) {
        let listener = server::bind(&self.sock).unwrap();
        let admin = server::bind(&self.admin).unwrap();
        self.tasks.push(tokio::spawn(self.gw.clone().serve(listener)));
        self.tasks.push(tokio::spawn(self.gw.clone().serve_admin(admin)));
    }

    pub fn cfg(&self) -> Config {
        Config::from_json(&self.config).unwrap()
    }

    /// Try to open a second gateway on this run directory (the running one keeps serving); the
    /// opened one, if any, is dropped at once (its ledger closes and releases the lock).
    pub async fn open_again(&self, faults: Faults) -> anyhow::Result<()> {
        let gw = Gateway::open(self.cfg(), SECRET.to_vec(), &self.dir, RUN, faults)?;
        gw.ledger().close().await;
        Ok(())
    }

    /// Clean stop: no new admissions, in-flight calls settle, ledger.json written, the lock
    /// released; then a fresh gateway opens the same run with `faults`.
    pub async fn restart_with(&mut self, faults: Faults) {
        self.gw.shutdown().await.expect("a clean stop seals the run");
        self.reopen(faults, &self.config.clone()).await;
    }

    pub async fn restart(&mut self) {
        self.restart_with(Faults::default()).await;
    }

    /// After an in-process crash (the actor closed its files): abandon the old gateway and open the
    /// run again.
    pub async fn reopen(&mut self, faults: Faults, config: &str) {
        for t in self.tasks.drain(..) {
            t.abort();
        }
        let config = config.replace("KEYFILE", self.dir.join("key").to_str().unwrap());
        let cfg = Config::from_json(&config).unwrap();
        self.config = config;
        self.gw = Gateway::open_publishing(
            cfg,
            SECRET.to_vec(),
            &self.dir,
            RUN,
            faults,
            Public { calls: Some(&self.public), bodies: Some(&self.public_bodies) },
        )
        .unwrap();
        self.booked = self.gw.subscribe();
        self.spawn();
    }

    /// The next booked spend line (waits for it, bounded).
    pub async fn next_booked(&mut self) -> Spend {
        tokio::time::timeout(Duration::from_secs(20), self.booked.recv())
            .await
            .expect("a booking within 20 s")
            .unwrap()
    }

    pub fn spend_lines(&self) -> Vec<Spend> {
        std::fs::read_to_string(&self.spend)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    /// Every `public/calls.jsonl` line (N4), once every line queued so far is written.
    pub fn public_lines(&self) -> Vec<Value> {
        self.gw.test_flush_calls();
        std::fs::read_to_string(&self.public)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    /// Every `calls.jsonl` line, once every line queued so far is written.
    pub fn calls_lines(&self) -> Vec<Value> {
        self.gw.test_flush_calls();
        calls_at(&self.calls)
    }

    pub fn journal_text(&self) -> String {
        std::fs::read_to_string(&self.ledger).unwrap()
    }

    /// Every journal record's `kind`, in order.
    pub fn kinds(&self) -> Vec<String> {
        self.journal_text()
            .lines()
            .map(|l| {
                serde_json::from_str::<Value>(l).unwrap()["kind"].as_str().unwrap().to_string()
            })
            .collect()
    }

    /// `ledger::verify` on the journal as it is on disk.
    pub fn verify(&self) -> Result<Summary, openswarm_gateway::LedgerError> {
        openswarm_gateway::verify(&self.ledger)
    }

    pub fn summary(&self) -> Summary {
        self.verify().unwrap()
    }

    /// Wait (bounded) until no call is open on disk: settles land after the guest has its whole
    /// body.
    pub async fn wait_settled(&self) {
        tokio::time::timeout(Duration::from_secs(20), async {
            while self.verify().map(|s| s.held_reservations > 0).unwrap_or(true) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("every call settled within 20 s");
    }

    pub fn tagged(&self, agent: &str) -> Vec<(String, String)> {
        let request = format!("req-{}", self.next.fetch_add(1, Ordering::Relaxed));
        self.tagged_as(agent, &request)
    }

    pub fn tagged_as(&self, agent: &str, request: &str) -> Vec<(String, String)> {
        let tag = openswarm_proto::tag::sign(SECRET, agent, request);
        vec![
            ("x-openswarm-agent".into(), agent.into()),
            ("x-openswarm-request".into(), request.into()),
            ("x-openswarm-tag".into(), tag),
            // What a guest might add; neither may reach the upstream.
            ("authorization".into(), "Bearer dummy-guest-key".into()),
            ("x-openswarm-extra".into(), "guest".into()),
        ]
    }

    pub async fn open(
        &self,
        method: &str,
        path: &str,
        headers: &[(String, String)],
        body: Bytes,
    ) -> Conn {
        open(&self.sock, method, path, headers, body).await
    }

    /// Send a request and read the whole reply.
    pub async fn call(
        &self,
        method: &str,
        path: &str,
        headers: &[(String, String)],
        body: impl Into<Bytes>,
    ) -> (StatusCode, Bytes) {
        let c = self.open(method, path, headers, body.into()).await;
        let status = c.resp.status();
        let b = c.resp.into_body().collect().await.unwrap().to_bytes();
        (status, b)
    }

    /// A request on the admin socket.
    pub async fn admin(&self, method: &str, path: &str) -> (StatusCode, Value) {
        let c = open(&self.admin, method, path, &[], Bytes::new()).await;
        let status = c.resp.status();
        let b = c.resp.into_body().collect().await.unwrap().to_bytes();
        (status, serde_json::from_slice(&b).unwrap_or(Value::Null))
    }

    /// The error code of a JSON error body.
    pub fn code(b: &Bytes) -> String {
        serde_json::from_slice::<Value>(b)
            .ok()
            .and_then(|v| v["error"]["code"].as_str().map(String::from))
            .unwrap_or_default()
    }
}

/// Every line of a `calls.jsonl` file as it is on disk.
pub fn calls_at(path: &Path) -> Vec<Value> {
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

pub struct Conn {
    pub resp: Response<Incoming>,
    pub task: tokio::task::JoinHandle<()>,
}

pub async fn open(
    sock: &Path,
    method: &str,
    path: &str,
    headers: &[(String, String)],
    body: Bytes,
) -> Conn {
    let s = UnixStream::connect(sock).await.unwrap();
    let (mut send, conn) = hyper::client::conn::http1::handshake(TokioIo::new(s)).await.unwrap();
    let task = tokio::spawn(async move {
        let _ = conn.await;
    });
    let mut req = Request::builder().method(method).uri(path).header("host", "gateway");
    for (k, v) in headers {
        req = req.header(k.as_str(), v.as_str());
    }
    let resp = send.send_request(req.body(Full::new(body)).unwrap()).await.unwrap();
    Conn { resp, task }
}

/// The token input bound for the encoded request body.
pub fn input_bound(cfg: &Config, bytes: usize) -> u64 {
    bytes as u64 + cfg.agent.request_overhead_tokens
}
