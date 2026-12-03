//! The edge against fake world and gateway unix servers, driven over the per-agent sockets like a
//! guest would.

use std::{
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

use openswarm_edge::{AgentListener, Bound, Edge, EdgeAuth, EdgeConfig, Limits};
use openswarm_proto::{tag, Access, ConnClose, ConnEvent, Connection};
use serde_json::Value;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{UnixListener, UnixStream},
    sync::{mpsc, watch},
};

const SECRET: &[u8] = b"0123456789abcdef0123456789abcdef";

/// A scratch dir under /tmp (short: unix socket paths are capped at 104 bytes on macOS), removed on
/// drop.
struct Tmp(PathBuf);

impl Tmp {
    fn new() -> Tmp {
        static N: AtomicU64 = AtomicU64::new(0);
        let p = PathBuf::from(format!(
            "/tmp/osw-edge-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        Tmp(p)
    }
}

impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Fake world / gateway. Every request is answered with an echo of what arrived, except:
/// `/world/wait` reports its arrival and parks until released; `/mcp?hang` parks silently until
/// released; `/v1/stream` and `/mcp?sse` send one SSE chunk, wait for release, then send the rest;
/// `/v1/slow` sends a fixed-length head and half its body, waits for release, then sends the rest;
/// `/v1/head` reports arrival and waits for release before sending its response head.
struct Fake {
    arrived: mpsc::UnboundedReceiver<String>,
    release: watch::Sender<bool>,
}

fn fake(path: &Path, name: &'static str) -> Fake {
    let listener = UnixListener::bind(path).unwrap();
    let (atx, arx) = mpsc::unbounded_channel();
    let (rtx, rrx) = watch::channel(false);
    tokio::spawn(async move {
        loop {
            let Ok((s, _)) = listener.accept().await else { return };
            let (atx, mut rrx) = (atx.clone(), rrx.clone());
            tokio::spawn(async move {
                let mut s = s;
                let Some((head, body)) = read_request(&mut s).await else { return };
                let target = head.1.clone();
                if target.starts_with("/world/wait") {
                    let _ = atx.send(target.clone());
                    let _ = rrx.wait_for(|r| *r).await;
                } else if target == "/mcp?hang" {
                    let _ = rrx.wait_for(|r| *r).await;
                } else if target == "/v1/head" {
                    let _ = atx.send(target.clone());
                    let _ = rrx.wait_for(|r| *r).await;
                } else if target == "/v1/slow" {
                    let _ =
                        s.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 10\r\n\r\nhello").await;
                    let _ = rrx.wait_for(|r| *r).await;
                    let _ = s.write_all(b"world").await;
                    return;
                } else if target == "/v1/stream" || target == "/mcp?sse" {
                    let _ = s
                        .write_all(b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\nd\r\ndata: first\n\n\r\n")
                        .await;
                    let _ = rrx.wait_for(|r| *r).await;
                    let _ = s.write_all(b"e\r\ndata: second\n\n\r\n0\r\n\r\n").await;
                    return;
                }
                let echo = serde_json::json!({
                    "server": name,
                    "method": head.0,
                    "target": target,
                    "headers": head.2,
                    "body_len": body.len(),
                })
                .to_string();
                let _ = s
                    .write_all(
                        format!(
                            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{echo}",
                            echo.len()
                        )
                        .as_bytes(),
                    )
                    .await;
            });
        }
    });
    Fake { arrived: arx, release: rtx }
}

type Head = (String, String, Vec<(String, String)>);

async fn read_request(s: &mut UnixStream) -> Option<(Head, Vec<u8>)> {
    let mut buf = Vec::new();
    let end = loop {
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i + 4;
        }
        let mut c = [0u8; 4096];
        let n = s.read(&mut c).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&c[..n]);
    };
    let mut hs = [httparse::EMPTY_HEADER; 64];
    let mut req = httparse::Request::new(&mut hs);
    req.parse(&buf[..end]).ok()?;
    let headers: Vec<(String, String)> = req
        .headers
        .iter()
        .map(|h| (h.name.to_string(), String::from_utf8_lossy(h.value).into_owned()))
        .collect();
    let len: usize = headers
        .iter()
        .find(|(n, _)| n.eq_ignore_ascii_case("content-length"))
        .map_or(0, |(_, v)| v.parse().unwrap());
    let head = (req.method?.to_string(), req.path?.to_string(), headers);
    let mut body = buf[end..].to_vec();
    while body.len() < len {
        let mut c = [0u8; 4096];
        let n = s.read(&mut c).await.ok()?;
        if n == 0 {
            return None;
        }
        body.extend_from_slice(&c[..n]);
    }
    Some((head, body))
}

#[derive(Debug)]
struct Resp {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Resp {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body)
            .unwrap_or_else(|e| panic!("{e}: {:?}", String::from_utf8_lossy(&self.body)))
    }
    /// The echoed upstream headers with this name.
    fn upstream(&self, name: &str) -> Vec<String> {
        self.json()["headers"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|h| h[0].as_str().unwrap().eq_ignore_ascii_case(name))
            .map(|h| h[1].as_str().unwrap().to_string())
            .collect()
    }
}

/// A guest-side connection with its own read buffer (keep-alive aware).
struct Client<S> {
    s: S,
    buf: Vec<u8>,
}

impl<S: AsyncRead + AsyncWrite + Unpin> Client<S> {
    fn new(s: S) -> Self {
        Client { s, buf: Vec::new() }
    }

    async fn fill(&mut self) -> bool {
        let mut c = [0u8; 8192];
        let n = self.s.read(&mut c).await.unwrap_or(0);
        self.buf.extend_from_slice(&c[..n]);
        n > 0
    }

    async fn head(&mut self) -> (u16, Vec<(String, String)>) {
        loop {
            if let Some(i) = self.buf.windows(4).position(|w| w == b"\r\n\r\n") {
                let mut hs = [httparse::EMPTY_HEADER; 64];
                let mut r = httparse::Response::new(&mut hs);
                r.parse(&self.buf[..i + 4]).unwrap();
                let st = r.code.unwrap();
                let headers = r
                    .headers
                    .iter()
                    .map(|h| {
                        (h.name.to_ascii_lowercase(), String::from_utf8_lossy(h.value).into_owned())
                    })
                    .collect();
                self.buf.drain(..i + 4);
                return (st, headers);
            }
            assert!(
                self.fill().await,
                "connection closed before a response head: {:?}",
                String::from_utf8_lossy(&self.buf)
            );
        }
    }

    async fn need(&mut self, n: usize) {
        while self.buf.len() < n {
            assert!(self.fill().await, "connection closed mid-body");
        }
    }

    async fn line(&mut self) -> String {
        loop {
            if let Some(i) = self.buf.windows(2).position(|w| w == b"\r\n") {
                let l = String::from_utf8_lossy(&self.buf[..i]).into_owned();
                self.buf.drain(..i + 2);
                return l;
            }
            assert!(self.fill().await, "connection closed mid-chunk");
        }
    }

    /// One chunk of a chunked body (empty = the last; no trailers, so its CRLF ends the body).
    async fn chunk(&mut self) -> Vec<u8> {
        let n = usize::from_str_radix(self.line().await.trim(), 16).unwrap();
        self.need(n + 2).await;
        let c: Vec<u8> = self.buf.drain(..n).collect();
        self.buf.drain(..2);
        c
    }

    async fn body(&mut self, headers: &[(String, String)]) -> Vec<u8> {
        let h = |n: &str| headers.iter().find(|(k, _)| k == n).map(|(_, v)| v.clone());
        if let Some(l) = h("content-length") {
            let n: usize = l.parse().unwrap();
            self.need(n).await;
            self.buf.drain(..n).collect()
        } else if h("transfer-encoding").is_some() {
            let mut out = Vec::new();
            loop {
                let c = self.chunk().await;
                if c.is_empty() {
                    return out;
                }
                out.extend(c);
            }
        } else {
            while self.fill().await {}
            std::mem::take(&mut self.buf)
        }
    }

    async fn send(&mut self, raw: &[u8]) -> Resp {
        self.s.write_all(raw).await.unwrap();
        self.read().await
    }

    async fn read(&mut self) -> Resp {
        let (status, headers) = self.head().await;
        let body = self.body(&headers).await;
        Resp { status, headers, body }
    }

    /// Whether the peer closes (EOF) with nothing more than optional bytes, within the deadline.
    async fn closes(&mut self) -> bool {
        self.closes_within(Duration::from_secs(5)).await
    }

    async fn closes_within(&mut self, d: Duration) -> bool {
        tokio::time::timeout(d, async { while self.fill().await {} }).await.is_ok()
    }
}

fn get(path: &str) -> Vec<u8> {
    format!("GET {path} HTTP/1.1\r\nhost: 127.0.0.1:4000\r\n\r\n").into_bytes()
}

fn post(path: &str, body: &[u8]) -> Vec<u8> {
    let mut v = format!(
        "POST {path} HTTP/1.1\r\nhost: x\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n",
        body.len()
    )
    .into_bytes();
    v.extend_from_slice(body);
    v
}

struct Rig {
    tmp: Tmp,
    edge: Option<Edge>,
    world: Fake,
    gateway: Fake,
    access: PathBuf,
}

impl Rig {
    async fn new(agents: usize, limits: Limits) -> Rig {
        let tmp = Tmp::new();
        let world = fake(&tmp.0.join("world.sock"), "world");
        let gateway = fake(&tmp.0.join("gw.sock"), "gateway");
        let secret = tmp.0.join("edge.secret");
        std::fs::write(&secret, SECRET).unwrap();
        std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o600)).unwrap();
        let cfg = EdgeConfig {
            auth: EdgeAuth::Development {},
            agents: (1..=agents)
                .map(|i| AgentListener {
                    agent: format!("agent-{i}"),
                    unix: Some(tmp.0.join(format!("sock/agent-{i}/edge.sock"))),
                    tcp: None,
                })
                .collect(),
            world: tmp.0.join("world.sock"),
            gateway: Some(tmp.0.join("gw.sock")),
            secret_file: secret,
            limits,
        };
        let access = tmp.0.join("access.jsonl");
        let edge = Edge::start(cfg, &access).await.unwrap();
        Rig { tmp, edge: Some(edge), world, gateway, access }
    }

    fn sock(&self, i: usize) -> PathBuf {
        self.tmp.0.join(format!("sock/agent-{i}/edge.sock"))
    }

    async fn client(&self, i: usize) -> Client<UnixStream> {
        Client::new(UnixStream::connect(self.sock(i)).await.unwrap())
    }

    /// Waits until the access log satisfies `ok` (lines are written after the reply goes out):
    /// rereads the file each time the edge reports a flushed batch.
    async fn access_until(&self, ok: impl Fn(&[Access]) -> bool) -> Vec<Access> {
        let mut written = self.edge.as_ref().unwrap().access_written();
        let until = Instant::now() + Duration::from_secs(5);
        loop {
            written.borrow_and_update();
            let lines: Vec<Access> = std::fs::read_to_string(&self.access)
                .unwrap_or_default()
                .lines()
                .map(|l| serde_json::from_str(l).unwrap())
                .collect();
            if ok(&lines) {
                return lines;
            }
            let changed = tokio::time::timeout_at(until.into(), written.changed()).await;
            assert!(matches!(changed, Ok(Ok(()))), "access log never matched: {lines:#?}");
        }
    }

    /// Waits until the connection log beside the access log satisfies `ok`, as [`access_until`].
    async fn conns_until(&self, ok: impl Fn(&[Connection]) -> bool) -> Vec<Connection> {
        let mut written = self.edge.as_ref().unwrap().connections_written();
        let until = Instant::now() + Duration::from_secs(5);
        loop {
            written.borrow_and_update();
            let lines = conns(&self.tmp.0);
            if ok(&lines) {
                return lines;
            }
            let changed = tokio::time::timeout_at(until.into(), written.changed()).await;
            assert!(matches!(changed, Ok(Ok(()))), "connection log never matched: {lines:#?}");
        }
    }
}

/// Every line of the connection log in `dir`; each must parse.
fn conns(dir: &Path) -> Vec<Connection> {
    std::fs::read_to_string(dir.join(openswarm_edge::CONNECTIONS_FILE))
        .unwrap_or_default()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn identity_comes_from_the_socket() {
    let rig = Rig::new(2, Limits::default()).await;
    let forged = b"GET /world/view?since_msg=0 HTTP/1.1\r\nhost: x\r\nx-openswarm-agent: agent-1\r\n\
        X-OpenSwarm-Tag: deadbeef\r\nx-openswarm-request: agent-1-1\r\nx-openswarm-anything: 1\r\n\
        OpenSwarm-Request-Id: forged-9\r\n\
        authorization: Bearer stolen\r\nx-api-key: k\r\napi-key: k\r\nproxy-authorization: p\r\nx-keep: kept\r\n\r\n";
    let mut c = rig.client(2).await;
    for _ in 0..2 {
        let r = c.send(forged).await;
        assert_eq!(r.status, 200);
        assert_eq!(r.json()["server"], "world");
        assert_eq!(r.json()["target"], "/world/view?since_msg=0");
        assert_eq!(r.upstream("x-openswarm-agent"), ["agent-2"]);
        let req = r.upstream("x-openswarm-request");
        assert_eq!(req.len(), 1);
        assert!(req[0].starts_with("agent-2-"), "{req:?}");
        // the trusted echo: the reply names the id the upstream saw, and a guest's own copy of
        // the header never reaches the upstream
        assert_eq!(r.header("openswarm-request-id"), Some(req[0].as_str()));
        assert!(
            r.upstream("openswarm-request-id").is_empty(),
            "a forged echo header was forwarded"
        );
        let t = r.upstream("x-openswarm-tag");
        assert_eq!(t.len(), 1);
        assert!(tag::verify(SECRET, "agent-2", &req[0], &t[0]));
        assert!(!tag::verify(SECRET, "agent-1", &req[0], &t[0]));
        for h in
            ["authorization", "x-api-key", "api-key", "proxy-authorization", "x-openswarm-anything"]
        {
            assert!(r.upstream(h).is_empty(), "{h} reached upstream");
        }
        assert_eq!(r.upstream("x-keep"), ["kept"]);
    }
    // The model route is the same: the dummy key never leaves the edge.
    let mut c = rig.client(1).await;
    let r = c
        .send(b"POST /v1/responses HTTP/1.1\r\nauthorization: Bearer dummy\r\nx-openswarm-agent: agent-2\r\ncontent-length: 2\r\n\r\n{}")
        .await;
    assert_eq!(r.status, 200);
    assert_eq!(r.json()["server"], "gateway");
    assert_eq!(r.json()["body_len"], 2);
    assert_eq!(r.upstream("x-openswarm-agent"), ["agent-1"]);
    assert!(r.upstream("authorization").is_empty());
    // Request ids are unique across the run.
    let log = rig.access_until(|l| l.len() == 3).await;
    let ids: std::collections::BTreeSet<_> = log.iter().map(|a| a.request.clone()).collect();
    assert_eq!(ids.len(), 3);
    assert!(log.iter().all(|a| a.status == 200 && a.refused.is_none()));
    assert_eq!(log.iter().filter(|a| a.agent == "agent-2").count(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn routes() {
    let rig = Rig::new(1, Limits::default()).await;
    let mut c = rig.client(1).await;
    let r = c.send(&get("/world/rules")).await;
    assert_eq!((r.status, r.json()["server"].as_str()), (200, Some("world")));
    let r = c.send(&post("/mcp", br#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#)).await;
    assert_eq!(
        (r.status, r.json()["server"].as_str(), r.json()["target"].as_str()),
        (200, Some("world"), Some("/mcp"))
    );
    let r = c.send(&get("/v1/models")).await;
    assert_eq!((r.status, r.json()["server"].as_str()), (200, Some("gateway")));
    let r = c.send(&get("/edge/health")).await;
    assert_eq!(r.status, 200);
    assert_eq!(r.json()["agent"], "agent-1");
    assert_eq!(r.json()["limits"]["rps"], 20.0);
    assert_eq!(r.json()["limits"]["burst"], 40);
    assert_eq!(r.json()["limits"]["max_parked_waits"], 2);
    for p in ["/", "/nope", "/worldx", "/world", "/v1", "/mcp/x", "/edge/other"] {
        let r = c.send(&get(p)).await;
        assert_eq!(r.status, 404, "{p}");
        assert_eq!(r.json()["error"], "no such route");
        assert!(
            r.header("openswarm-request-id").is_some_and(|v| v.starts_with("agent-")),
            "an edge-made refusal echoes its request id: {:?}",
            r.headers
        );
    }
    // `/world/%77ait` would decode to `/world/wait` upstream and dodge the parked-wait cap: any
    // escape is refused.
    for p in [
        "/world/../v1/models",
        "/world/%2e%2e/v1/models",
        "/world//rules",
        "http://x/world/rules",
        "/world/%77ait",
    ] {
        let r = c.send(&get(p)).await;
        assert_eq!(r.status, 400, "{p}");
    }
    let r = c.send(b"PUT /world/act HTTP/1.1\r\n\r\n").await;
    assert_eq!(r.status, 405);
    // keep-alive held all of that on one connection; access lines carry the 404s
    let log = rig.access_until(|l| l.len() == 17).await;
    assert_eq!(log.iter().filter(|a| a.status == 404).count(), 7);
    assert!(log.iter().any(|a| a.path == "/nope" && a.refused.as_deref() == Some("no such route")));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn oversized_head_and_body_get_413() {
    let rig = Rig::new(1, Limits::default()).await;
    let mut c = rig.client(1).await;
    let big = format!("GET /world/rules HTTP/1.1\r\nx-pad: {}\r\n\r\n", "a".repeat(17 * 1024));
    let r = c.send(big.as_bytes()).await;
    assert_eq!(r.status, 413);
    assert_eq!(r.header("connection"), Some("close"));
    assert!(c.closes().await);
    // body over the world limit (4 KiB), refused before it is read
    let mut c = rig.client(1).await;
    let r = c
        .send(format!("POST /world/act HTTP/1.1\r\ncontent-length: {}\r\n\r\n", 4097).as_bytes())
        .await;
    assert_eq!(r.status, 413);
    assert_eq!(r.json()["error"], "body too large");
    // exactly at the limit passes; the model route allows 4 MiB
    let mut c = rig.client(1).await;
    let r = c.send(&post("/world/act", &[b'x'; 4096])).await;
    assert_eq!((r.status, r.json()["body_len"].as_u64()), (200, Some(4096)));
    let r = c.send(&post("/v1/messages", &vec![b'x'; 100_000])).await;
    assert_eq!((r.status, r.json()["body_len"].as_u64()), (200, Some(100_000)));
    let r = c
        .send(
            format!(
                "POST /v1/messages HTTP/1.1\r\ncontent-length: {}\r\n\r\n",
                4 * 1024 * 1024 + 1
            )
            .as_bytes(),
        )
        .await;
    assert_eq!(r.status, 413);
    // too many headers is an oversized head too
    let mut c = rig.client(1).await;
    let many: String = (0..100).map(|i| format!("x-h{i}: v\r\n")).collect();
    let r = c.send(format!("GET /world/rules HTTP/1.1\r\n{many}\r\n").as_bytes()).await;
    assert_eq!(r.status, 413);
    let log = rig.access_until(|l| l.iter().filter(|a| a.status == 413).count() == 4).await;
    assert!(log.iter().any(|a| a.refused.as_deref() == Some("request head too large")));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rate_limit_gives_429_with_retry_after() {
    let rig = Rig::new(2, Limits { rps: 0.5, burst: 3, ..Limits::default() }).await;
    let mut c = rig.client(1).await;
    for _ in 0..3 {
        assert_eq!(c.send(&get("/edge/health")).await.status, 200);
    }
    let r = c.send(&get("/world/rules")).await;
    assert_eq!(r.status, 429);
    assert_eq!(r.header("retry-after"), Some("2"));
    assert_eq!(r.json()["error"], "rate limited");
    // the bucket is per agent
    let mut c2 = rig.client(2).await;
    assert_eq!(c2.send(&get("/world/rules")).await.status, 200);
    rig.access_until(|l| {
        l.iter().any(|a| {
            a.agent == "agent-1" && a.status == 429 && a.refused.as_deref() == Some("rate limited")
        })
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn third_parked_wait_gets_429() {
    let mut rig = Rig::new(1, Limits::default()).await;
    let mut w1 = rig.client(1).await;
    let mut w2 = rig.client(1).await;
    w1.s.write_all(&get("/world/wait?since=0&topics=a")).await.unwrap();
    w2.s.write_all(&get("/world/wait?since=0&topics=b")).await.unwrap();
    let mut arrived =
        vec![rig.world.arrived.recv().await.unwrap(), rig.world.arrived.recv().await.unwrap()];
    arrived.sort();
    assert_eq!(arrived, ["/world/wait?since=0&topics=a", "/world/wait?since=0&topics=b"]);
    let mut w3 = rig.client(1).await;
    let r = w3.send(&get("/world/wait?since=0")).await;
    assert_eq!(r.status, 429);
    assert_eq!(r.header("retry-after"), Some("1"));
    assert_eq!(r.json()["error"], "too many parked waits");
    // other routes still flow while two waits are parked
    assert_eq!(w3.send(&get("/world/view")).await.status, 200);
    rig.world.release.send(true).unwrap();
    assert_eq!(w1.read().await.status, 200);
    assert_eq!(w2.read().await.status, 200);
    // the slots are free again
    assert_eq!(w3.send(&get("/world/wait?since=1")).await.status, 200);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn streams_pass_through_unbuffered() {
    let rig = Rig::new(1, Limits::default()).await;
    let mut c = rig.client(1).await;
    c.s.write_all(&post("/v1/stream", b"{}")).await.unwrap();
    let (status, headers) = c.head().await;
    assert_eq!(status, 200);
    assert!(headers.iter().any(|(k, v)| k == "transfer-encoding" && v == "chunked"));
    // the first chunk arrives while the upstream is still holding the rest
    assert_eq!(c.chunk().await, b"data: first\n\n");
    rig.gateway.release.send(true).unwrap();
    assert_eq!(c.chunk().await, b"data: second\n\n");
    assert!(c.chunk().await.is_empty());
    // and the connection is still usable
    assert_eq!(c.send(&get("/world/rules")).await.status, 200);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn connection_cap_and_protocol_refusals() {
    // the eight held connections stay between requests for the whole check
    let rig = Rig::new(2, Limits { keepalive_idle_ms: 60_000, ..Limits::default() }).await;
    let mut held = Vec::new();
    for _ in 0..8 {
        let mut c = rig.client(1).await;
        assert_eq!(c.send(&get("/edge/health")).await.status, 200);
        held.push(c);
    }
    let mut ninth = rig.client(1).await;
    let r = ninth.read().await;
    assert_eq!(r.status, 429);
    assert_eq!(r.json()["error"], "too many connections");
    let access =
        rig.access_until(|l| l.iter().any(|a| a.refused.as_deref() == Some("connections"))).await;
    let refusal = access.iter().find(|a| a.refused.as_deref() == Some("connections")).unwrap();
    // the connection log shows what held the slots: eight opens counting up, then the refusal
    // at eight, tied to its access line
    let log = rig.conns_until(|l| l.iter().any(|c| c.event == ConnEvent::Refused)).await;
    let opens: Vec<u32> =
        log.iter().filter(|c| c.event == ConnEvent::Open).map(|c| c.open).collect();
    assert_eq!(opens, (1..=8).collect::<Vec<_>>());
    let refused = log.iter().find(|c| c.event == ConnEvent::Refused).unwrap();
    assert_eq!(
        (refused.agent.as_str(), refused.open, refused.request.as_deref()),
        ("agent-1", 8, Some(refusal.request.as_str()))
    );
    let mut numbers: Vec<u64> = log.iter().map(|c| c.conn).collect();
    numbers.dedup();
    assert_eq!(numbers, (1..=9).collect::<Vec<_>>(), "one number per connection");
    drop(held);
    // closed by the guest: each close gives its slot back and says so
    let log =
        rig.conns_until(|l| l.iter().filter(|c| c.event == ConnEvent::Close).count() == 8).await;
    let closes: Vec<&Connection> = log.iter().filter(|c| c.event == ConnEvent::Close).collect();
    assert!(closes.iter().all(|c| c.how == Some(ConnClose::Client) && c.requests == Some(1)));
    let mut left: Vec<u32> = closes.iter().map(|c| c.open).collect();
    left.sort_unstable();
    assert_eq!(left, (0..8).collect::<Vec<_>>());

    let mut c = rig.client(2).await;
    assert_eq!(c.send(b"GET /world/rules HTTP/1.0\r\n\r\n").await.status, 505);
    let mut c = rig.client(2).await;
    let r = c
        .send(b"POST /world/act HTTP/1.1\r\ntransfer-encoding: chunked\r\n\r\n2\r\n{}\r\n0\r\n\r\n")
        .await;
    assert_eq!(r.status, 411);
    let mut c = rig.client(2).await;
    let r = c
        .send(b"POST /world/act HTTP/1.1\r\ncontent-length: 2\r\ncontent-length: 3\r\n\r\n{}")
        .await;
    assert_eq!(r.status, 400);
    // the edge's own route is held to the same framing rules, and takes no body
    for (req, want) in [
        (&b"GET /edge/health HTTP/1.1\r\ntransfer-encoding: chunked\r\n\r\n0\r\n\r\n"[..], 411),
        (b"GET /edge/health HTTP/1.1\r\ncontent-length: x\r\n\r\n", 400),
        (b"GET /edge/health HTTP/1.1\r\ncontent-length: 1\r\ncontent-length: 2\r\n\r\n", 400),
        (b"GET /edge/health HTTP/1.1\r\ncontent-length: 2\r\n\r\n{}", 413),
    ] {
        let mut c = rig.client(2).await;
        let r = c.send(req).await;
        assert_eq!(r.status, want, "{}", String::from_utf8_lossy(req));
        assert!(c.closes().await);
    }
    let mut c = rig.client(2).await;
    assert_eq!(c.send(b"GET /edge/health HTTP/1.1\r\ncontent-length: 0\r\n\r\n").await.status, 200);
    // expect: 100-continue gets the interim reply, then the real one
    let mut c = rig.client(2).await;
    c.s.write_all(b"POST /world/act HTTP/1.1\r\nexpect: 100-continue\r\ncontent-length: 2\r\n\r\n")
        .await
        .unwrap();
    let (st, _) = c.head().await;
    assert_eq!(st, 100);
    let r = c.send(b"{}").await;
    assert_eq!((r.status, r.upstream("expect").len()), (200, 0));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn upstream_down_is_502() {
    let tmp = Tmp::new();
    let secret = tmp.0.join("s");
    std::fs::write(&secret, SECRET).unwrap();
    std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o600)).unwrap();
    let cfg = EdgeConfig {
        auth: EdgeAuth::Development {},
        agents: vec![AgentListener {
            agent: "a".into(),
            unix: None,
            tcp: Some("127.0.0.1:0".parse().unwrap()),
        }],
        world: tmp.0.join("nobody.sock"),
        gateway: None,
        secret_file: secret,
        limits: Limits::default(),
    };
    let edge = Edge::start(cfg, &tmp.0.join("access.jsonl")).await.unwrap();
    let Bound::Tcp(addr) = edge.bound()[0].1 else { panic!() };
    let mut c = Client::new(tokio::net::TcpStream::connect(addr).await.unwrap());
    let r = c.send(&get("/world/rules")).await;
    assert_eq!((r.status, r.json()["error"].as_str()), (502, Some("upstream unavailable")));
    let mut c = Client::new(tokio::net::TcpStream::connect(addr).await.unwrap());
    assert_eq!(c.send(&get("/v1/models")).await.status, 503);
    edge.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn refuses_unsafe_setup() {
    let tmp = Tmp::new();
    let secret = tmp.0.join("s");
    std::fs::write(&secret, SECRET).unwrap();
    std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o644)).unwrap();
    let mut cfg = EdgeConfig {
        auth: EdgeAuth::Development {},
        agents: vec![AgentListener {
            agent: "a".into(),
            unix: Some(tmp.0.join("open/edge.sock")),
            tcp: None,
        }],
        world: tmp.0.join("w.sock"),
        gateway: None,
        secret_file: secret.clone(),
        limits: Limits::default(),
    };
    let err = Edge::start(cfg.clone(), &tmp.0.join("a.jsonl")).await.err().unwrap();
    assert!(err.to_string().contains("readable by group or others"), "{err}");
    std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o600)).unwrap();
    std::fs::create_dir(tmp.0.join("open")).unwrap();
    std::fs::set_permissions(tmp.0.join("open"), std::fs::Permissions::from_mode(0o755)).unwrap();
    let err = Edge::start(cfg.clone(), &tmp.0.join("a.jsonl")).await.err().unwrap();
    assert!(format!("{err:#}").contains("open to group or others"), "{err:#}");
    // a fresh dir is made 0700 and the socket 0600
    cfg.agents[0].unix = Some(tmp.0.join("fresh/edge.sock"));
    let edge = Edge::start(cfg, &tmp.0.join("a.jsonl")).await.unwrap();
    let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&tmp.0.join("fresh")), 0o700);
    assert_eq!(mode(&tmp.0.join("fresh/edge.sock")), 0o600);
    edge.shutdown().await.unwrap();
    assert!(!tmp.0.join("fresh/edge.sock").exists());

    // Two agents on one socket would share an identity: refused before anything is bound.
    let mut two = cfg_two(&tmp, &secret);
    two.agents[1].unix = Some(tmp.0.join("fresh/./edge.sock"));
    let err = Edge::start(two, &tmp.0.join("a.jsonl")).await.err().unwrap();
    assert!(err.to_string().contains("b: listener is already used by a"), "{err}");
    assert!(!tmp.0.join("fresh/edge.sock").exists());
    // A socket something is still accepting on is not replaced.
    let live = std::os::unix::net::UnixListener::bind(tmp.0.join("fresh/edge.sock")).unwrap();
    let err = Edge::start(cfg_two(&tmp, &secret), &tmp.0.join("a.jsonl")).await.err().unwrap();
    assert!(format!("{err:#}").contains("is a live socket"), "{err:#}");
    drop(live);
    // Once nothing listens, the stale socket is replaced.
    Edge::start(cfg_two(&tmp, &secret), &tmp.0.join("a.jsonl"))
        .await
        .unwrap()
        .shutdown()
        .await
        .unwrap();
}

fn cfg_two(tmp: &Tmp, secret: &Path) -> EdgeConfig {
    EdgeConfig {
        auth: EdgeAuth::Development {},
        agents: vec![
            AgentListener {
                agent: "a".into(),
                unix: Some(tmp.0.join("fresh/edge.sock")),
                tcp: None,
            },
            AgentListener {
                agent: "b".into(),
                unix: Some(tmp.0.join("fresh-b/edge.sock")),
                tcp: None,
            },
        ],
        world: tmp.0.join("w.sock"),
        gateway: None,
        secret_file: secret.to_path_buf(),
        limits: Limits::default(),
    }
}

/// Fixed-length replies are held to the total request cap (`/mcp` to `request_timeout_ms`, `/v1/*`
/// to `model_request_timeout_ms`); a `text/event-stream` reply is not, once it has started.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn non_streams_are_held_to_the_request_cap() {
    let limits =
        Limits { request_timeout_ms: 300, model_request_timeout_ms: 400, ..Limits::default() };
    let rig = Rig::new(1, limits).await;
    let mut sse = rig.client(1).await;
    sse.s.write_all(&post("/mcp?sse", b"{}")).await.unwrap();
    assert_eq!(sse.head().await.0, 200);
    assert_eq!(sse.chunk().await, b"data: first\n\n");

    let t0 = Instant::now();
    let mut slow = rig.client(1).await;
    slow.s.write_all(&post("/v1/slow", b"{}")).await.unwrap();
    assert_eq!(slow.head().await.0, 200);
    // half the body, then the edge cuts the connection at the model cap
    assert!(slow.closes().await);
    assert!(t0.elapsed() >= Duration::from_millis(400), "{:?}", t0.elapsed());

    let t0 = Instant::now();
    let mut hang = rig.client(1).await;
    let r = hang.send(&post("/mcp?hang", b"{}")).await;
    assert_eq!((r.status, r.json()["error"].as_str()), (504, Some("upstream timed out")));
    assert!(t0.elapsed() >= Duration::from_millis(300), "{:?}", t0.elapsed());

    // The SSE stream has outlived both caps and is still open.
    rig.world.release.send(true).unwrap();
    rig.gateway.release.send(true).unwrap();
    assert_eq!(sse.chunk().await, b"data: second\n\n");
    assert!(sse.chunk().await.is_empty());
    let log = rig.access_until(|l| l.len() == 3).await;
    let by = |p: &str| log.iter().find(|a| a.path == p).unwrap();
    assert_eq!(by("/v1/slow").refused.as_deref(), Some("upstream timed out mid-reply"));
    let mut mcp: Vec<_> =
        log.iter().filter(|a| a.path == "/mcp").map(|a| (a.status, a.refused.as_deref())).collect();
    mcp.sort();
    assert_eq!(mcp, [(200, None), (504, Some("upstream timed out"))]);
}

/// A non-streamed model can compute longer than the transport idle limit before its response
/// head. The model's total request deadline still bounds that wait.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn model_head_wait_uses_model_deadline() {
    let limits =
        Limits { idle_timeout_ms: 100, model_request_timeout_ms: 1_000, ..Limits::default() };
    let mut rig = Rig::new(1, limits).await;
    let mut client = rig.client(1).await;
    client.s.write_all(&post("/v1/head", b"{}")).await.unwrap();
    assert_eq!(rig.gateway.arrived.recv().await.as_deref(), Some("/v1/head"));
    tokio::time::sleep(Duration::from_millis(250)).await;
    rig.gateway.release.send(true).unwrap();
    let (status, headers) = client.head().await;
    assert_eq!(status, 200);
    let body = client.body(&headers).await;
    let echo: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(echo["server"], "gateway");
    let log = rig.access_until(|rows| rows.len() == 1).await;
    assert_eq!((log[0].status, log[0].refused.as_deref()), (200, None));

    let rig = Rig::new(
        1,
        Limits { idle_timeout_ms: 100, model_request_timeout_ms: 350, ..Limits::default() },
    )
    .await;
    let t0 = Instant::now();
    let mut client = rig.client(1).await;
    let reply = client.send(&post("/v1/head", b"{}")).await;
    assert_eq!((reply.status, reply.json()["error"].as_str()), (504, Some("upstream timed out")));
    assert!(t0.elapsed() >= Duration::from_millis(350), "{:?}", t0.elapsed());
}

/// Waiting for a model response head does not extend guest upload or response-body idle limits.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn model_head_wait_preserves_body_idle_limits() {
    let rig = Rig::new(
        1,
        Limits { idle_timeout_ms: 100, model_request_timeout_ms: 1_000, ..Limits::default() },
    )
    .await;
    let mut upload = rig.client(1).await;
    upload
        .s
        .write_all(b"POST /v1/head HTTP/1.1\r\nhost: x\r\ncontent-length: 2\r\n\r\n{")
        .await
        .unwrap();
    assert_eq!(upload.head().await.0, 408);

    let mut download = rig.client(1).await;
    download.s.write_all(&post("/v1/slow", b"{}")).await.unwrap();
    assert_eq!(download.head().await.0, 200);
    assert!(download.closes().await);
    let log = rig.access_until(|rows| rows.len() == 2).await;
    let slow = log.iter().find(|row| row.path == "/v1/slow").unwrap();
    assert_eq!(slow.refused.as_deref(), Some("upstream timed out mid-reply"));
}

/// A stream gets no total cap, but an upstream that goes silent for the idle timeout is cut like
/// any other: an SSE reply mid-stream is closed, and a parked `/world/wait` that never answers gets
/// 504.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn silent_streams_are_cut_at_the_idle_timeout() {
    let rig = Rig::new(1, Limits { idle_timeout_ms: 300, ..Limits::default() }).await;
    let t0 = Instant::now();
    let mut sse = rig.client(1).await;
    sse.s.write_all(&post("/v1/stream", b"{}")).await.unwrap();
    assert_eq!(sse.head().await.0, 200);
    assert_eq!(sse.chunk().await, b"data: first\n\n");
    assert!(sse.closes().await);
    assert!(t0.elapsed() >= Duration::from_millis(300), "{:?}", t0.elapsed());

    let t0 = Instant::now();
    let mut wait = rig.client(1).await;
    let r = wait.send(&get("/world/wait?since=0")).await;
    assert_eq!((r.status, r.json()["error"].as_str()), (504, Some("upstream timed out")));
    assert!(t0.elapsed() >= Duration::from_millis(300), "{:?}", t0.elapsed());

    let log = rig.access_until(|l| l.len() == 2).await;
    let by = |p: &str| log.iter().find(|a| a.path == p).unwrap();
    assert_eq!(
        (by("/v1/stream").status, by("/v1/stream").refused.as_deref()),
        (200, Some("upstream timed out mid-reply"))
    );
    assert_eq!(
        (by("/world/wait").status, by("/world/wait").refused.as_deref()),
        (504, Some("upstream timed out"))
    );
}

/// Shutdown: idle connections close at once, a request in flight finishes within the grace, one
/// that outlasts it is cut; every one of them has its access line before `shutdown` returns.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn shutdown_drains_and_logs_every_request() {
    let mut rig = Rig::new(1, Limits::default()).await;
    let mut idle = rig.client(1).await;
    assert_eq!(idle.send(&get("/edge/health")).await.status, 200);
    let mut wait = rig.client(1).await;
    wait.s.write_all(&get("/world/wait?since=0")).await.unwrap();
    rig.world.arrived.recv().await.unwrap();
    let mut slow = rig.client(1).await;
    slow.s.write_all(&post("/v1/slow", b"{}")).await.unwrap();
    assert_eq!(slow.head().await.0, 200);

    let edge = rig.edge.take().unwrap();
    let stopped = tokio::spawn(edge.shutdown());
    assert!(idle.closes().await);
    assert!(UnixStream::connect(rig.sock(1)).await.is_err());
    rig.gateway.release.send(true).unwrap();
    assert_eq!(slow.body(&[("content-length".into(), "10".into())]).await, b"helloworld");
    // cut once the 5 s grace is over
    assert!(wait.closes_within(Duration::from_secs(15)).await);
    stopped.await.unwrap().unwrap();

    let log: Vec<Access> = std::fs::read_to_string(&rig.access)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(log.len(), 3, "{log:#?}");
    let by = |p: &str| log.iter().find(|a| a.path == p).unwrap();
    assert_eq!((by("/v1/slow").status, by("/v1/slow").refused.as_deref()), (200, None));
    assert_eq!(
        (by("/world/wait").status, by("/world/wait").refused.as_deref()),
        (0, Some("edge stopped"))
    );
    // every connection has its close line by the time `shutdown` returns: the idle one and the
    // finished stream drained between requests, the parked wait cut
    let mut hows: Vec<_> = conns(&rig.tmp.0)
        .into_iter()
        .filter(|c| c.event == ConnEvent::Close)
        .map(|c| (c.conn, c.how.unwrap()))
        .collect();
    hows.sort_unstable_by_key(|(n, _)| *n);
    assert_eq!(hows, [(1, ConnClose::Drain), (2, ConnClose::Cut), (3, ConnClose::Drain)]);
}

/// A restarted edge (same run, same access log) continues each agent's request counter, and
/// tightens the log's mode.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn restart_keeps_request_ids_unique() {
    let tmp = Tmp::new();
    let _world = fake(&tmp.0.join("w.sock"), "world");
    let secret = tmp.0.join("s");
    std::fs::write(&secret, SECRET).unwrap();
    std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o600)).unwrap();
    let access = tmp.0.join("access.jsonl");
    std::fs::write(&access, "{torn line\n").unwrap();
    std::fs::set_permissions(&access, std::fs::Permissions::from_mode(0o644)).unwrap();
    let cfg = EdgeConfig {
        auth: EdgeAuth::Development {},
        agents: vec![AgentListener {
            agent: "a".into(),
            unix: Some(tmp.0.join("sock/edge.sock")),
            tcp: None,
        }],
        world: tmp.0.join("w.sock"),
        gateway: None,
        secret_file: secret,
        limits: Limits::default(),
    };
    let mut ids = Vec::new();
    for _ in 0..2 {
        let edge = Edge::start(cfg.clone(), &access).await.unwrap();
        assert_eq!(std::fs::metadata(&access).unwrap().permissions().mode() & 0o777, 0o600);
        let mut c = Client::new(UnixStream::connect(tmp.0.join("sock/edge.sock")).await.unwrap());
        for _ in 0..2 {
            ids.extend(c.send(&get("/world/rules")).await.upstream("x-openswarm-request"));
        }
        edge.shutdown().await.unwrap();
    }
    assert_eq!(ids, ["a-1", "a-2", "a-3", "a-4"]);
    // connection numbers continue across the restart too
    let numbers: Vec<_> = conns(&tmp.0).iter().map(|c| (c.conn, c.event)).collect();
    assert_eq!(
        numbers,
        [(1, ConnEvent::Open), (1, ConnEvent::Close), (2, ConnEvent::Open), (2, ConnEvent::Close)]
    );
}

/// Random bytes on a socket: the edge answers or closes, never hangs or panics, and keeps serving.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn malformed_input_closes_cleanly() {
    let rig = Rig::new(1, Limits { rps: 1e6, burst: 1_000_000, ..Limits::default() }).await;
    let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
    let mut rnd = move || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x
    };
    let prefixes: [&[u8]; 5] = [
        b"",
        b"GET ",
        b"GET /world/rules HTTP/1.1\r\n",
        b"POST /world/act HTTP/1.1\r\ncontent-length: ",
        b"\r\n\r\n",
    ];
    for i in 0..300 {
        let len = (rnd() % 20_000) as usize;
        let mut bytes = prefixes[i % prefixes.len()].to_vec();
        bytes.extend((0..len).map(|_| rnd() as u8));
        if i % 3 == 0 {
            bytes.extend_from_slice(b"\r\n\r\n");
        }
        let mut c = rig.client(1).await;
        let _ = c.s.write_all(&bytes).await; // the edge may close first
        let _ = c.s.shutdown().await;
        assert!(c.closes().await, "case {i}: edge kept the connection open");
    }
    let mut c = rig.client(1).await;
    assert_eq!(c.send(&get("/edge/health")).await.status, 200);
}

/// The CLI subcommand is exercised in bin/openswarm/tests; this is the load evidence (run with
/// --run-ignored).
#[tokio::test(flavor = "multi_thread")]
#[ignore = "load test; run explicitly for evidence"]
async fn load_50_agents_x_200_requests() {
    const AGENTS: usize = 50;
    const REQS: usize = 200;
    let rig = Rig::new(AGENTS, Limits { rps: 1e6, burst: 1_000_000, ..Limits::default() }).await;
    let pct = |v: &mut Vec<Duration>, p: f64| {
        v.sort();
        v[((v.len() as f64 * p) as usize).min(v.len() - 1)]
    };
    // baseline: the fake world directly, one connection per request (what the edge does upstream)
    let world = rig.tmp.0.join("world.sock");
    let base = Arc::new(tokio::sync::Mutex::new(Vec::new()));
    let mut js = tokio::task::JoinSet::new();
    for _ in 0..AGENTS {
        let (world, base) = (world.clone(), base.clone());
        js.spawn(async move {
            let mut lat = Vec::with_capacity(REQS);
            for _ in 0..REQS {
                let t = Instant::now();
                let mut c = Client::new(UnixStream::connect(&world).await.unwrap());
                let r = c.send(&get("/world/view")).await;
                assert_eq!(r.status, 200);
                lat.push(t.elapsed());
            }
            base.lock().await.extend(lat);
        });
    }
    while js.join_next().await.is_some() {}
    // through the edge: each agent on its own socket, keep-alive
    let lats = Arc::new(tokio::sync::Mutex::new(Vec::new()));
    let t0 = Instant::now();
    for i in 1..=AGENTS {
        let (sock, lats) = (rig.sock(i), lats.clone());
        js.spawn(async move {
            let mut c = Client::new(UnixStream::connect(sock).await.unwrap());
            let mut lat = Vec::with_capacity(REQS);
            for _ in 0..REQS {
                let t = Instant::now();
                let r = c.send(&get("/world/view")).await;
                assert_eq!(r.status, 200);
                lat.push(t.elapsed());
            }
            lats.lock().await.extend(lat);
        });
    }
    while let Some(r) = js.join_next().await {
        r.unwrap();
    }
    let wall = t0.elapsed();
    let mut base = base.lock().await.clone();
    let mut lats = lats.lock().await.clone();
    let (b50, b99) = (pct(&mut base, 0.50), pct(&mut base, 0.99));
    let (e50, e99) = (pct(&mut lats, 0.50), pct(&mut lats, 0.99));
    let n = AGENTS * REQS;
    println!(
        "LOAD {AGENTS} agents x {REQS} requests = {n}: {:.0} req/s through the edge ({wall:?}); \
         direct p50 {b50:?} p99 {b99:?}; via edge p50 {e50:?} p99 {e99:?}; added p50 {:?} p99 {:?}",
        n as f64 / wall.as_secs_f64(),
        e50.saturating_sub(b50),
        e99.saturating_sub(b99)
    );
    let log = rig.access_until(|l| l.len() == n).await;
    assert!(log.iter().all(|a| a.status == 200));
}

/// A keep-alive connection that sends nothing more keeps its slot until the idle timeout, and its
/// close line says so: held for the timeout, one request, idle the whole time since it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn idle_keep_alive_connections_are_recorded_as_idle() {
    let rig = Rig::new(1, Limits { idle_timeout_ms: 300, ..Limits::default() }).await;
    let mut c = rig.client(1).await;
    assert_eq!(c.send(&get("/edge/health")).await.status, 200);
    let mut quiet = rig.client(1).await;
    assert!(c.closes().await);
    assert!(quiet.closes().await);
    let log =
        rig.conns_until(|l| l.iter().filter(|c| c.event == ConnEvent::Close).count() == 2).await;
    let close = |conn: u64| log.iter().find(|c| c.conn == conn && c.event == ConnEvent::Close);
    let used = close(1).unwrap();
    assert_eq!((used.how, used.requests), (Some(ConnClose::Idle), Some(1)));
    assert!(used.idle_ms.unwrap() >= 300 && used.ms.unwrap() >= used.idle_ms.unwrap(), "{used:?}");
    let never = close(2).unwrap();
    assert_eq!((never.how, never.requests), (Some(ConnClose::Idle), Some(0)));
    assert!(never.idle_ms.unwrap() >= 300, "{never:?}");
    // a connection asking to close is closed by its request, not by the guest
    let mut once = rig.client(1).await;
    let r = once.send(b"GET /edge/health HTTP/1.1\r\nconnection: close\r\n\r\n").await;
    assert_eq!(r.status, 200);
    let log =
        rig.conns_until(|l| l.iter().filter(|c| c.event == ConnEvent::Close).count() == 3).await;
    let last = log.iter().rfind(|c| c.event == ConnEvent::Close).unwrap();
    assert_eq!(
        (last.conn, last.how, last.requests, last.open),
        (3, Some(ConnClose::Closed), Some(1), 0)
    );
}

/// Run r1022-025934's slot pattern (2026-10-22): `quiet` model connections that each carried one
/// request and then went silent with no close the edge can see (vsock carries no half-close, so a
/// guest client's close reaches the edge only when the forwarder's 5 s drain ends), then, 1.5 s
/// later, `burst` fresh connections each holding a world request in flight. Returns how many of
/// the burst were refused and the close lines of the quiet connections by then.
async fn quiet_then_burst(limits: Limits, quiet: usize, burst: usize) -> (usize, Vec<Connection>) {
    let rig = Rig::new(1, limits).await;
    let mut held = Vec::new();
    for _ in 0..quiet {
        let mut c = rig.client(1).await;
        assert_eq!(c.send(&post("/v1/responses", b"{}")).await.status, 200);
        held.push(c);
    }
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let mut inflight = Vec::new();
    for _ in 0..burst {
        let mut c = rig.client(1).await;
        // a refused connection may be answered and closed before the request is written
        let _ = c.s.write_all(&get("/mcp?hang")).await;
        inflight.push(c);
    }
    // every burst connection has either taken a slot or been refused
    let log = rig
        .conns_until(|l| {
            l.iter().filter(|c| matches!(c.event, ConnEvent::Open | ConnEvent::Refused)).count() ==
                quiet + burst
        })
        .await;
    let refused = log.iter().filter(|c| c.event == ConnEvent::Refused).count();
    let quiet_closes: Vec<Connection> = log
        .iter()
        .filter(|c| c.event == ConnEvent::Close && c.conn <= quiet as u64)
        .cloned()
        .collect();
    rig.world.release.send(true).unwrap();
    let mut statuses = Vec::new();
    for c in &mut inflight {
        statuses.push(c.read().await.status);
    }
    assert_eq!(statuses.iter().filter(|&&s| s == 429).count(), refused, "{statuses:?}");
    assert!(statuses.iter().all(|&s| s == 200 || s == 429), "{statuses:?}");
    drop(held);
    (refused, quiet_closes)
}

/// A keep-alive connection between requests gives its slot back after the short keep-alive limit,
/// not the 60 s idle timeout, so connections a guest client left idle no longer crowd out a burst.
/// Before (the keep-alive wait equal to the idle timeout, the edge until 2026-10-22): four quiet
/// connections and a burst of eight leave four of the burst refused. After (1 s): none, and each
/// quiet connection closed as `idle` about 1 s after its request, with no linger.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn idle_keep_alive_slots_come_back_before_a_burst() {
    let before =
        quiet_then_burst(Limits { keepalive_idle_ms: 60_000, ..Limits::default() }, 4, 8).await;
    assert_eq!((before.0, before.1.len()), (4, 0), "{before:?}");
    let (refused, closes) = quiet_then_burst(Limits::default(), 4, 8).await;
    assert_eq!((refused, closes.len()), (0, 4), "{closes:?}");
    for c in &closes {
        assert_eq!((c.how, c.requests), (Some(ConnClose::Idle), Some(1)), "{c:?}");
        let idle = c.idle_ms.unwrap();
        assert!((1_000..1_400).contains(&idle), "held {idle} ms after its request: {c:?}");
        assert!(c.ms.unwrap() < 1_500, "no linger after an idle close: {c:?}");
    }
    eprintln!(
        "quiet 4 + burst 8: refused before {} after {refused}; idle close idle_ms {:?} ms {:?}",
        before.0,
        closes.iter().map(|c| c.idle_ms.unwrap()).collect::<Vec<_>>(),
        closes.iter().map(|c| c.ms.unwrap()).collect::<Vec<_>>()
    );

    // reuse within the limit is kept: a second request 300 ms after the first rides the same
    // connection
    let rig = Rig::new(1, Limits::default()).await;
    let mut c = rig.client(1).await;
    assert_eq!(c.send(&post("/v1/responses", b"{}")).await.status, 200);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(c.send(&post("/v1/responses", b"{}")).await.status, 200);
    // and the first request's wait is still the idle timeout, not the keep-alive limit
    let mut fresh = rig.client(1).await;
    tokio::time::sleep(Duration::from_millis(1_300)).await;
    assert_eq!(fresh.send(&get("/edge/health")).await.status, 200);
    let log =
        rig.conns_until(|l| l.iter().filter(|c| c.event == ConnEvent::Open).count() == 2).await;
    assert!(!log.iter().any(|c| c.event == ConnEvent::Close && c.conn == 2), "{log:?}");
}

/// The connection log is a diagnostic and never stops the edge: one at its cap gets a `truncated`
/// line and the edge goes on routing; one that cannot be opened (a directory in its place) is
/// skipped. Either way requests are routed and logged and shutdown succeeds.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_full_or_unwritable_connection_log_never_stops_routing() {
    for full in [true, false] {
        let tmp = Tmp::new();
        let _world = fake(&tmp.0.join("w.sock"), "world");
        let secret = tmp.0.join("s");
        std::fs::write(&secret, SECRET).unwrap();
        std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o600)).unwrap();
        let path = tmp.0.join(openswarm_edge::CONNECTIONS_FILE);
        if full {
            // sparse: within the cap, past the point where ordinary lines stop
            let f = std::fs::File::create(&path).unwrap();
            f.set_len(openswarm_edge::MAX_CONNECTION_LOG_BYTES - 600).unwrap();
            drop(f);
            let mut f = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
            std::io::Write::write_all(&mut f, b"\n").unwrap();
        } else {
            std::fs::create_dir(&path).unwrap();
        }
        let cfg = EdgeConfig {
            auth: EdgeAuth::Development {},
            agents: vec![AgentListener {
                agent: "a".into(),
                unix: Some(tmp.0.join("sock/edge.sock")),
                tcp: None,
            }],
            world: tmp.0.join("w.sock"),
            gateway: None,
            secret_file: secret,
            limits: Limits::default(),
        };
        let access = tmp.0.join("access.jsonl");
        let edge = Edge::start(cfg, &access).await.unwrap();
        for _ in 0..3 {
            let mut c =
                Client::new(UnixStream::connect(tmp.0.join("sock/edge.sock")).await.unwrap());
            assert_eq!(c.send(&get("/world/rules")).await.status, 200, "full: {full}");
        }
        edge.shutdown().await.unwrap();
        assert_eq!(std::fs::read_to_string(&access).unwrap().lines().count(), 3);
        if full {
            let raw = std::fs::read(&path).unwrap();
            assert!(raw.len() as u64 <= openswarm_edge::MAX_CONNECTION_LOG_BYTES);
            let last = raw[..raw.len() - 1].rsplit(|b| *b == b'\n').next().unwrap();
            let line: Connection = serde_json::from_slice(last).unwrap();
            assert_eq!(line.event, ConnEvent::Truncated, "{line:?}");
        }
    }
}
