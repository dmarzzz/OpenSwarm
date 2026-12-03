//! openswarm-edge: the one door out of every guest (SPEC §3.2, `docs/EDGE.md`).
//!
//! `openswarm edge` is the host process that owns agent identity. It binds one listener per agent
//! before that agent's sandbox starts, and the listener a request arrives on **is** the agent.
//! Everything a guest sends is hostile; the edge strips it of identity, tags it, limits it and
//! routes it, and nothing else on the host accepts a guest's bytes. It calls `openswarm-proto`
//! for the tag and the access record and `openswarm-service-auth` for peer checks; `openswarm run`
//! starts it and hands each listener's socket to exactly one sandbox.
//!
//! ```text
//!   run/sock/<agent>/edge.sock ──► parse the head (≤ 16 KiB, ≤ 64 headers) ──► drop x-openswarm-*
//!     ──► add x-openswarm-agent, x-openswarm-request, x-openswarm-tag (HMAC) ──► the limits
//!     ──► /world/*, /mcp ──► world.sock          replies stream back unbuffered
//!     ──► /v1/*         ──► gateway.sock         one Access line per request ──► access.jsonl
//!   each connection: open (with the slots held), close (held for, requests, idle, how), or
//!   refused (every slot taken) ──► connections.jsonl, beside access.jsonl
//! ```
//!
//! [`Edge::start`] takes an [`EdgeConfig`] (the agents and their [`AgentListener`]s, the two
//! upstream sockets, the secret file, the [`Limits`], the [`EdgeAuth`] peer policy and, on the
//! native profile, the [`RootRelay`]) and returns a running [`Edge`], whose listeners
//! [`Edge::bound`] reports (a [`Bound`] unix path or, for the `process` provider, a loopback TCP
//! port). [`Edge::shutdown`] drains requests in flight, removes the sockets and writes out the
//! access log. [`http`] is the bounded HTTP/1.1 reader and the edge's own replies; [`config`] the
//! file format and the fixed limits.
//!
//! Trust and invariants. Identity is never read from a request: every header under
//! [`openswarm_proto::HDR_PREFIX`] is dropped, and the edge adds the agent id, a run-unique request
//! id and the tag [`openswarm_proto::tag::sign`] computes, which the world server and the gateway
//! verify. Every parse has a bound and fails closed with the status SPEC §4.1 names: a request head
//! over [`config::MAX_HEAD_BYTES`] or [`http::MAX_HEADERS`] headers, a body over
//! [`config::WORLD_MAX_BODY_BYTES`] on world routes or [`config::MODEL_MAX_BODY_BYTES`] on `/v1/*`,
//! a body without `content-length`, a method other than `GET`, `POST` or `DELETE`, or a version
//! other than HTTP/1.1 is refused. Per agent: at most [`config::MAX_CONNECTIONS`] open connections,
//! [`config::MAX_PARKED_WAITS`] parked waits and the configured request rate; a connection or
//! upstream silent for [`config::IDLE_TIMEOUT_MS`] is closed, streams included, and a connection
//! between requests after [`config::KEEPALIVE_IDLE_MS`] once it has carried one. The access log is
//! append-only and capped at [`MAX_ACCESS_LOG_BYTES`]; reaching the cap closes admission rather
//! than truncating. The connection log ([`CONNECTIONS_FILE`]) is a diagnostic, not evidence: at
//! its cap ([`MAX_CONNECTION_LOG_BYTES`]) or on a write failure it ends with one `truncated` line
//! and the edge goes on routing. On the native profile the relay's peer
//! UID is checked ([`openswarm_service_auth::authorize`]) before a byte is read.

mod auth;
pub mod config;
pub mod http;

#[cfg(test)]
mod access_tests;
#[cfg(test)]
mod auth_tests;

use std::{
    collections::BTreeMap,
    fs,
    io::{BufRead, ErrorKind},
    net::SocketAddr,
    os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{bail, Context};
use openswarm_proto::{
    tag, Access, ConnClose, ConnEvent, Connection, HDR_AGENT, HDR_PREFIX, HDR_REQUEST,
    HDR_RESPONSE_REQUEST, HDR_TAG,
};
use openswarm_service_auth::{
    authorize, connect_checked, sealed::SealedReader, AuthError, ExpectedPeer,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{TcpListener, UnixListener},
    sync::{mpsc, watch, Semaphore},
    task::{JoinHandle, JoinSet},
    time::{timeout, timeout_at, Instant},
};

use auth::Peers;
pub use config::{AgentListener, EdgeAuth, EdgeConfig, Limits, RootRelay};
use http::{error_body, reply, BodyErr, Framing, ParseErr, ReadErr, ReqHead};

/// Upstream response heads are ours, but still bounded.
const MAX_UPSTREAM_HEAD: usize = 64 * 1024;
const COPY_BUF: usize = 16 * 1024;
const LINGER: Duration = Duration::from_secs(1);
const LINGER_BYTES: usize = 1024 * 1024;
/// On shutdown, requests in flight get this long to finish before they are cut (and logged as cut).
const DRAIN_GRACE: Duration = Duration::from_secs(5);

/// Maximum retained access-log bytes per run, including records from a previous edge process.
/// Exhaustion fails the writer and closes admission; the log is never truncated or rotated.
pub const MAX_ACCESS_LOG_BYTES: u64 = 64 * 1024 * 1024;
/// A request head is at most 16 KiB; allow its worst-case JSON escaping plus record fields.
const MAX_ACCESS_RECORD_BYTES: usize = 128 * 1024;
/// Bound each batch even if producers continually refill the queue.
const ACCESS_BATCH: usize = 64;
const ACCESS_BATCH_BYTES: usize = 256 * 1024;

/// The connection log's file name, beside the access log (`access.with_file_name`).
pub const CONNECTIONS_FILE: &str = "connections.jsonl";
/// Maximum retained connection-log bytes per run, including a previous edge process's lines. At
/// most two lines per connection (one when refused) of about 200 bytes each. Reaching it ends the
/// log with a `truncated` line; it never stops the edge.
pub const MAX_CONNECTION_LOG_BYTES: u64 = 64 * 1024 * 1024;
/// A connection line holds only edge-made fields; anything near this is a bug.
const MAX_CONNECTION_RECORD_BYTES: usize = 4 * 1024;
/// The tail of the connection log's cap kept for its `truncated` line: ordinary lines stop this
/// far short of the cap.
const CONNECTION_TRUNCATED_RESERVE: u64 = 1024;

/// The edge's lifecycle, broadcast to every connection.
const RUNNING: u8 = 0;
/// No new requests; requests in flight finish.
const DRAINING: u8 = 1;
/// Requests in flight are cut and logged with `refused: "edge stopped"`.
const CUT: u8 = 2;

/// Where one agent's listener ended up (a `tcp` port 0 resolves here).
#[derive(Debug, Clone, PartialEq)]
pub enum Bound {
    Unix(PathBuf),
    Tcp(SocketAddr),
}

/// A running edge. Dropping it stops accepting and leaves open connections running;
/// [`Edge::shutdown`] drains them, removes the unix sockets and writes out the access log.
pub struct Edge {
    bound: Vec<(String, Bound)>,
    accept: JoinSet<()>,
    access: mpsc::Sender<Access>,
    written: watch::Receiver<u64>,
    writer: JoinHandle<std::io::Result<()>>,
    connections: mpsc::Sender<Connection>,
    conns_written: watch::Receiver<u64>,
    conn_writer: JoinHandle<()>,
    stop: watch::Sender<u8>,
    /// Closes once every connection task (each holds a sender) has ended.
    conns: mpsc::Receiver<()>,
}

struct Shared {
    world: Upstream,
    gateway: Option<Upstream>,
    secret: Vec<u8>,
    limits: Limits,
    access: mpsc::Sender<Access>,
    connections: mpsc::Sender<Connection>,
    /// The last connection number used in this run (resumed from the connection log).
    conn_counter: AtomicU64,
    stop: watch::Receiver<u8>,
}

struct Upstream {
    path: PathBuf,
    peer: ExpectedPeer,
}

struct Agent {
    name: String,
    bucket: Mutex<Bucket>,
    conns: Arc<Semaphore>,
    waits: Arc<Semaphore>,
    counter: AtomicU64,
}

impl Agent {
    /// The next request id, in the canonical spelling (`agent-N-K`,
    /// [`openswarm_proto::request_id`]): the namespace of the listener's agent never enters it.
    fn next_request(&self) -> String {
        openswarm_proto::request_id(&self.name, self.counter.fetch_add(1, Ordering::Relaxed) + 1)
    }
}

/// Token bucket: `rps` refill, `burst` capacity, starts full.
struct Bucket {
    tokens: f64,
    last: Instant,
}

impl Bucket {
    /// Takes one token, or says how long until one is available.
    fn take(&mut self, rps: f64, burst: u32, now: Instant) -> Result<(), Duration> {
        let dt = now.saturating_duration_since(self.last).as_secs_f64();
        self.tokens = (self.tokens + dt * rps).min(f64::from(burst));
        self.last = now;
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            Ok(())
        } else {
            Err(Duration::from_secs_f64((1.0 - self.tokens) / rps))
        }
    }
}

impl Edge {
    /// Reads the secret, opens `access` and the connection log beside it ([`CONNECTIONS_FILE`])
    /// for append, binds every listener, and starts serving.
    pub async fn start(cfg: EdgeConfig, access: &Path) -> anyhow::Result<Edge> {
        Self::start_publishing(cfg, access, None).await
    }

    /// [`Edge::start`], also appending every access line to `public`, the native host's
    /// `public/access.jsonl` (LIVE_API N4): a regular file registration pre-created, owned by the
    /// edge, never created or followed here. The copy is best effort: a failure to open or write
    /// it is logged once and the edge goes on; `access` stays the record that fails closed.
    pub async fn start_publishing(
        cfg: EdgeConfig,
        access: &Path,
        public: Option<&Path>,
    ) -> anyhow::Result<Edge> {
        cfg.validate().map_err(anyhow::Error::msg)?;
        let peers = cfg.auth.resolve(cfg.gateway.is_some())?;
        Self::start_with_peers(cfg, access, public, peers).await
    }

    async fn start_with_peers(
        cfg: EdgeConfig,
        access: &Path,
        public: Option<&Path>,
        peers: Peers,
    ) -> anyhow::Result<Edge> {
        let secret = read_secret(&cfg.secret_file, &cfg.auth)?;
        let (file, last) = open_access(access)?;
        let public = public.and_then(|p| match open_public(p, peers.own_uid) {
            Ok(f) => Some(tokio::fs::File::from_std(f)),
            Err(e) => {
                eprintln!(
                    "openswarm edge: public access copy {} not opened: {e}; nothing is published",
                    p.display()
                );
                None
            }
        });
        let conns_path = access.with_file_name(CONNECTIONS_FILE);
        // Diagnostic only: a log that cannot be opened is reported, and the edge runs without it.
        let (conns_file, last_conn) = match open_connections(&conns_path) {
            Ok((f, last)) => (Some(tokio::fs::File::from_std(f)), last),
            Err(e) => {
                eprintln!(
                    "openswarm edge: connection log {} not opened: {e:#}; no connection lines",
                    conns_path.display()
                );
                (None, 0)
            }
        };
        let (tx, rx) = mpsc::channel(8192);
        let (lines, written) = watch::channel(0);
        let writer = tokio::spawn(write_access(
            tokio::fs::File::from_std(file),
            public,
            rx,
            lines,
            MAX_ACCESS_LOG_BYTES,
        ));
        let (ctx, crx) = mpsc::channel(8192);
        let (clines, conns_written) = watch::channel(0);
        let conn_writer =
            tokio::spawn(write_connections(conns_file, crx, clines, MAX_CONNECTION_LOG_BYTES));
        let (stop, stop_rx) = watch::channel(RUNNING);
        let (alive, conns) = mpsc::channel::<()>(1);
        let shared = Arc::new(Shared {
            world: Upstream { path: cfg.world.clone(), peer: peers.world },
            gateway: cfg
                .gateway
                .clone()
                .zip(peers.gateway)
                .map(|(path, peer)| Upstream { path, peer }),
            secret,
            limits: cfg.limits.clone(),
            access: tx.clone(),
            connections: ctx.clone(),
            conn_counter: AtomicU64::new(last_conn),
            stop: stop_rx,
        });
        let l = &cfg.limits;
        let uid = peers.own_uid;
        let mut accept = JoinSet::new();
        let mut bound = Vec::new();
        for a in &cfg.agents {
            let agent = Arc::new(Agent {
                name: a.agent.clone(),
                bucket: Mutex::new(Bucket { tokens: f64::from(l.burst), last: Instant::now() }),
                conns: Arc::new(Semaphore::new(l.max_connections as usize)),
                waits: Arc::new(Semaphore::new(l.max_parked_waits as usize)),
                counter: AtomicU64::new(last.get(&a.agent).copied().unwrap_or(0)),
            });
            let sh = shared.clone();
            let alive = alive.clone();
            if let Some(path) = &a.unix {
                let listener = bind_unix(path, uid)
                    .with_context(|| format!("{}: listen on {}", a.agent, path.display()))?;
                bound.push((a.agent.clone(), Bound::Unix(path.clone())));
                accept.spawn(async move {
                    loop {
                        match listener.accept().await {
                            Ok((s, _)) => {
                                // A denied peer receives no application response and occupies no
                                // request task.
                                if authorize(&s, peers.relay).is_err() {
                                    continue;
                                }
                                drop(tokio::spawn(serve(
                                    sh.clone(),
                                    agent.clone(),
                                    s,
                                    alive.clone(),
                                )));
                            }
                            Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
                        }
                    }
                });
            } else if let Some(addr) = a.tcp {
                let listener = TcpListener::bind(addr)
                    .await
                    .with_context(|| format!("{}: listen on {addr}", a.agent))?;
                bound.push((a.agent.clone(), Bound::Tcp(listener.local_addr()?)));
                accept.spawn(async move {
                    loop {
                        match listener.accept().await {
                            Ok((s, _)) => {
                                let _ = s.set_nodelay(true);
                                drop(tokio::spawn(serve(
                                    sh.clone(),
                                    agent.clone(),
                                    s,
                                    alive.clone(),
                                )));
                            }
                            Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
                        }
                    }
                });
            }
        }
        Ok(Edge {
            bound,
            accept,
            access: tx,
            written,
            writer,
            connections: ctx,
            conns_written,
            conn_writer,
            stop,
            conns,
        })
    }

    pub fn bound(&self) -> &[(String, Bound)] {
        &self.bound
    }

    /// Access lines written and flushed so far; changes after every batch.
    pub fn access_written(&self) -> watch::Receiver<u64> {
        self.written.clone()
    }

    /// Connection lines written and flushed so far; changes after every batch.
    pub fn connections_written(&self) -> watch::Receiver<u64> {
        self.conns_written.clone()
    }

    /// Resolves if the access log can no longer be written. The edge has then stopped serving
    /// requests (each gets 503 and a close), because a request it cannot record is a request it
    /// must not route. The connection log never does this: it truncates instead.
    pub async fn failed(&self) {
        self.access.closed().await;
    }

    /// Stops accepting and removes the unix sockets; lets requests in flight finish for up to 5 s,
    /// then cuts the rest; returns once every request has its access line and every connection
    /// its close line written (or the connection log has truncated). Errs if the access log could
    /// not be written; the connection log never fails it.
    pub async fn shutdown(mut self) -> anyhow::Result<()> {
        self.accept.shutdown().await;
        for (_, b) in &self.bound {
            if let Bound::Unix(p) = b {
                let _ = fs::remove_file(p);
            }
        }
        self.stop.send_replace(DRAINING);
        if timeout(DRAIN_GRACE, self.conns.recv()).await.is_err() {
            self.stop.send_replace(CUT);
            self.conns.recv().await;
        }
        // Every connection task is gone, and with it every other sender: the writer drains and
        // ends.
        drop(self.access);
        drop(self.connections);
        if let Err(e) = self.conn_writer.await {
            eprintln!("openswarm edge: connection log writer ended abnormally: {e}");
        }
        match self.writer.await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => Err(anyhow::Error::new(e).context("write access log")),
            Err(e) => Err(anyhow::Error::new(e).context("access log writer")),
        }
    }
}

/// `openswarm edge --config <edge.json> --access <access.jsonl> [--public <public/access.jsonl>]`:
/// prints one JSON line with the listeners once they are all bound, then serves until SIGINT or
/// SIGTERM, or until the access log fails (an error exit).
pub async fn run(config: &Path, access: &Path, public: Option<&Path>) -> anyhow::Result<()> {
    let file = fs::File::open(config).with_context(|| format!("open {}", config.display()))?;
    let mut bounded = std::io::Read::take(file, 1024 * 1024 + 1);
    let mut text = String::new();
    std::io::Read::read_to_string(&mut bounded, &mut text)
        .with_context(|| format!("read {}", config.display()))?;
    if text.len() > 1024 * 1024 {
        bail!("edge configuration exceeds byte limit");
    }
    let cfg = EdgeConfig::from_json(&text).map_err(anyhow::Error::msg)?;
    if matches!(cfg.auth, EdgeAuth::NativeLinux { .. }) {
        // The preliminary parse selects a stricter policy, never a file-mode based fallback.
        // Use the checked bytes for the config that starts the service.
        let (root, name) = sealed_path(config)?;
        let sealed = SealedReader::public_descriptor(root)?.read(name, 1024 * 1024)?;
        if sealed.expose() != text.as_bytes() {
            bail!("native edge configuration changed while opening");
        }
    }
    let edge = Edge::start_publishing(cfg, access, public).await?;
    let listeners: Vec<_> = edge
        .bound()
        .iter()
        .map(|(a, b)| match b {
            Bound::Unix(p) => serde_json::json!({"agent": a, "unix": p}),
            Bound::Tcp(s) => serde_json::json!({"agent": a, "tcp": s.to_string()}),
        })
        .collect();
    println!("{}", serde_json::json!({"ok": true, "listeners": listeners}));
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = term.recv() => {}
        () = edge.failed() => {}
    }
    edge.shutdown().await
}

fn sealed_path(path: &Path) -> anyhow::Result<(&Path, &Path)> {
    let parent = path.parent().context("sealed file has no parent")?;
    let name = path.file_name().context("sealed file has no file name")?;
    Ok((parent, Path::new(name)))
}

fn read_secret(path: &Path, auth: &EdgeAuth) -> anyhow::Result<Vec<u8>> {
    if let EdgeAuth::NativeLinux { edge_gid, .. } = *auth {
        let (root, name) = sealed_path(path)?;
        let raw = SealedReader::run_secret(root, edge_gid)?
            .read(name, tag::MAX_SECRET_FILE_BYTES as usize)?;
        let secret = raw.expose().trim_ascii();
        if secret.len() < tag::MIN_SECRET_BYTES {
            bail!("edge secret is shorter than {} bytes", tag::MIN_SECRET_BYTES);
        }
        return Ok(secret.to_vec());
    }
    let meta = fs::metadata(path).with_context(|| format!("edge secret {}", path.display()))?;
    if meta.permissions().mode() & 0o077 != 0 {
        bail!("edge secret {} is readable by group or others (want 0600)", path.display());
    }
    openswarm_proto::tag::read_secret(path).map_err(anyhow::Error::msg)
}

/// Opens `access.jsonl` for append, mode 0600 (tightened if it already exists). Returns it with the
/// highest request counter already logged per agent, so request ids stay run-unique across an edge
/// restart within the run.
fn open_access(path: &Path) -> anyhow::Result<(fs::File, BTreeMap<String, u64>)> {
    let file = open_log(path, MAX_ACCESS_LOG_BYTES, Log::ACCESS)?;
    let mut last = BTreeMap::new();
    let bounded = std::io::Read::take(&file, MAX_ACCESS_LOG_BYTES + 1);
    for line in std::io::BufReader::new(bounded).split(b'\n') {
        let line = line.with_context(|| format!("read {}", path.display()))?;
        // A torn last line (a crash mid-write) or anything else unparsable is skipped.
        let Ok(a) = serde_json::from_slice::<Access>(&line) else { continue };
        // the canonical `agent-N-K` (SPEC §3.2), or a log from before it spelled the request with
        // the agent's namespace (`local/agent-N-K`)
        let counter = |prefix: &str| {
            a.request
                .strip_prefix(prefix)
                .and_then(|r| r.strip_prefix('-'))
                .and_then(|n| n.parse::<u64>().ok())
        };
        let n = counter(openswarm_proto::agent_short(&a.agent)).or_else(|| counter(&a.agent));
        if let Some(n) = n {
            let e = last.entry(a.agent).or_insert(0);
            *e = n.max(*e);
        }
    }
    Ok((file, last))
}

/// Opens the connection log for append, as [`open_access`] does the access log. Returns it with
/// the highest connection number already logged, so connection numbers stay run-unique across an
/// edge restart within the run.
fn open_connections(path: &Path) -> anyhow::Result<(fs::File, u64)> {
    let file = open_log(path, MAX_CONNECTION_LOG_BYTES, Log::CONNECTIONS)?;
    let mut last = 0;
    let bounded = std::io::Read::take(&file, MAX_CONNECTION_LOG_BYTES + 1);
    for line in std::io::BufReader::new(bounded).split(b'\n') {
        let line = line.with_context(|| format!("read {}", path.display()))?;
        // A torn last line (a crash mid-write) or anything else unparsable is skipped.
        if let Ok(c) = serde_json::from_slice::<Connection>(&line) {
            last = last.max(c.conn);
        }
    }
    Ok((file, last))
}

/// Opens one of the edge's logs for append and reading, mode 0600 (tightened if it already
/// exists); refuses anything but a regular file and a log already over `max` bytes.
fn open_log(path: &Path, max: u64, what: Log) -> anyhow::Result<fs::File> {
    if fs::symlink_metadata(path).is_ok_and(|m| !m.is_file()) {
        bail!("{} exists and is not a regular file", path.display());
    }
    let file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .read(true)
        .mode(0o600)
        .open(path)
        .with_context(|| format!("open {}", path.display()))?;
    if file.metadata()?.len() > max {
        bail!("{} log exceeds retained byte limit", what.name);
    }
    file.set_permissions(fs::Permissions::from_mode(0o600))
        .with_context(|| format!("chmod {}", path.display()))?;
    Ok(file)
}

/// Which of the edge's logs a writer serves: its name in errors and its per-record bound.
#[derive(Clone, Copy)]
struct Log {
    name: &'static str,
    max_record: usize,
}

impl Log {
    const ACCESS: Log = Log { name: "access", max_record: MAX_ACCESS_RECORD_BYTES };
    const CONNECTIONS: Log = Log { name: "connection", max_record: MAX_CONNECTION_RECORD_BYTES };
}

/// A listener directory must be a real directory (not a symlink), owned by the edge, closed to
/// group and others: whoever owns it could unlink the socket and bind their own in its place,
/// taking over that agent's identity.
fn check_listener_dir(dir: &Path, m: &fs::Metadata, uid: u32) -> anyhow::Result<()> {
    if !m.is_dir() {
        bail!("{} is not a directory", dir.display());
    }
    if m.uid() != uid {
        bail!("{} is owned by uid {}, not the edge (uid {uid})", dir.display(), m.uid());
    }
    if m.permissions().mode() & 0o077 != 0 {
        bail!("{} is open to group or others (want 0700)", dir.display());
    }
    Ok(())
}

/// Binds a unix listener at `path`, mode 0600, inside a directory that is (or is made) 0700 and
/// owned by `uid` (the edge). A stale socket at `path` is replaced; a live one (something accepts
/// on it) or anything else there is refused.
fn bind_unix(path: &Path, uid: u32) -> anyhow::Result<UnixListener> {
    let dir = path
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .context("socket path has no directory")?;
    match fs::symlink_metadata(dir) {
        Err(e) if e.kind() == ErrorKind::NotFound => {
            fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
        }
        Err(e) => return Err(e.into()),
        Ok(_) => {}
    }
    // Checked after creating too: a racing creator would own it.
    check_listener_dir(dir, &fs::symlink_metadata(dir)?, uid)?;
    match fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_socket() => {
            if std::os::unix::net::UnixStream::connect(path).is_ok() {
                bail!("{} is a live socket (another listener owns it)", path.display());
            }
            fs::remove_file(path)?
        }
        Ok(_) => bail!("{} exists and is not a socket", path.display()),
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    let l = UnixListener::bind(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    Ok(l)
}

/// Open the native host's pre-created `public/access.jsonl` for append: a regular file owned by
/// `uid` (the edge's own) with one link, never created or followed here.
fn open_public(path: &Path, uid: u32) -> std::io::Result<fs::File> {
    use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
    let f = fs::OpenOptions::new()
        .append(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)?;
    let m = f.metadata()?;
    if !m.is_file() || m.nlink() != 1 || m.uid() != uid {
        return Err(std::io::Error::other("not a regular file owned by the edge with one link"));
    }
    Ok(f)
}

/// The one writer of `access.jsonl`: batches what is queued, writes, flushes. On a write error it
/// stops, which closes the channel: every request after that is refused (see [`Edge::failed`]).
/// `public`, when given, receives the same batches: its first failure is logged and ends the
/// copy, never the log.
async fn write_access(
    mut f: tokio::fs::File,
    public: Option<tokio::fs::File>,
    mut rx: mpsc::Receiver<Access>,
    lines: watch::Sender<u64>,
    max_bytes: u64,
) -> std::io::Result<()> {
    // returning drops `rx`, which closes the channel: admission closes with it
    write_lines(&mut f, public, &mut rx, &lines, max_bytes, Log::ACCESS).await
}

/// The one writer of `connections.jsonl`. It never closes its channel, so a connection line can
/// never stop the edge: when the log reaches `max_bytes` less [`CONNECTION_TRUNCATED_RESERVE`], a
/// record is oversized, or a write fails, it appends one `truncated` line (into the reserve, best
/// effort), says why on stderr, and from then on drops every connection line until the edge stops.
/// `f` is `None` when the log could not be opened: every line is dropped.
async fn write_connections(
    f: Option<tokio::fs::File>,
    mut rx: mpsc::Receiver<Connection>,
    lines: watch::Sender<u64>,
    max_bytes: u64,
) {
    if let Some(mut f) = f {
        let limit = max_bytes.saturating_sub(CONNECTION_TRUNCATED_RESERVE);
        let ended = write_lines(&mut f, None, &mut rx, &lines, limit, Log::CONNECTIONS).await;
        if let Err(why) = ended {
            eprintln!(
                "openswarm edge: connection log truncated: {why}; the edge goes on, its connections unlogged"
            );
            if truncate_connections(&mut f, &why.to_string(), max_bytes).await.is_ok() {
                lines.send_modify(|w| *w += 1);
            }
        }
    }
    while rx.recv().await.is_some() {}
}

/// Appends the connection log's last line, `{"event":"truncated","why":…}`, if it fits in
/// `max_bytes`.
async fn truncate_connections(
    f: &mut tokio::fs::File,
    why: &str,
    max_bytes: u64,
) -> std::io::Result<()> {
    let line = Connection {
        why: Some(why.chars().take(256).collect()),
        ..Connection::new(now_ms(), String::new(), 0, ConnEvent::Truncated, 0)
    };
    let text = serde_json::to_string(&line).map_err(std::io::Error::other)? + "\n";
    if f.metadata().await?.len() + text.len() as u64 > max_bytes {
        return Err(std::io::Error::other("no room for the truncated line"));
    }
    f.write_all(text.as_bytes()).await?;
    f.flush().await
}

/// The one writer of one of the edge's JSON-lines logs ([`write_access`], [`write_connections`]).
/// Each record is bounded by `what.max_record`, the retained file by `max_bytes`; either bound or
/// a write error ends the writer with the error.
async fn write_lines<T: serde::Serialize>(
    f: &mut tokio::fs::File,
    mut public: Option<tokio::fs::File>,
    rx: &mut mpsc::Receiver<T>,
    lines: &watch::Sender<u64>,
    max_bytes: u64,
    what: Log,
) -> std::io::Result<()> {
    let over = || std::io::Error::other(format!("{} log exceeds retained byte limit", what.name));
    let mut retained = f.metadata().await?.len();
    if retained > max_bytes {
        return Err(over());
    }
    while let Some(first) = rx.recv().await {
        let mut out = String::new();
        let mut n = 0;
        let mut next = Some(first);
        while let Some(a) = next {
            let text = serde_json::to_string(&a).map_err(std::io::Error::other)?;
            if text.len() + 1 > what.max_record {
                return Err(std::io::Error::other(format!(
                    "{} record exceeds byte limit",
                    what.name
                )));
            }
            let pending = (out.len() + text.len() + 1) as u64;
            if pending > max_bytes.saturating_sub(retained) {
                return Err(over());
            }
            out.push_str(&text);
            out.push('\n');
            n += 1;
            next = if n < ACCESS_BATCH && out.len() < ACCESS_BATCH_BYTES {
                rx.try_recv().ok()
            } else {
                None
            };
        }
        f.write_all(out.as_bytes()).await?;
        f.flush().await?;
        retained += out.len() as u64;
        if let Some(p) = public.as_mut() &&
            let Err(e) = async {
                p.write_all(out.as_bytes()).await?;
                p.flush().await
            }
            .await
        {
            eprintln!("openswarm edge: public access copy not written: {e}; the copy stops, the log goes on");
            public = None;
        }
        lines.send_modify(|w| *w += n as u64);
    }
    Ok(())
}

fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64)
}

/// Resolves once the edge's lifecycle reaches `state`. A dropped [`Edge`] (no shutdown) never stops
/// connections.
async fn reached(stop: &mut watch::Receiver<u8>, state: u8) {
    if stop.wait_for(|s| *s >= state).await.is_err() {
        std::future::pending::<()>().await;
    }
}

/// One agent connection: requests in turn until either side closes, a limit trips, the connection
/// idles out, or the edge stops. Its `open` and `close` lines (or its one `refused` line) go to
/// the connection log before `_alive` drops, so [`Edge::shutdown`] returns with every connection
/// recorded.
async fn serve<S: AsyncRead + AsyncWrite + Unpin>(
    sh: Arc<Shared>,
    ag: Arc<Agent>,
    mut s: S,
    _alive: mpsc::Sender<()>,
) {
    let idle = Duration::from_millis(sh.limits.idle_timeout_ms);
    let conn = sh.conn_counter.fetch_add(1, Ordering::Relaxed) + 1;
    let Ok(slot) = ag.conns.clone().try_acquire_owned() else {
        let request = ag.next_request();
        let line = refused(&ag, sh.limits.max_connections, conn, request.clone());
        let _ = sh.connections.send(line).await;
        let out = reply(
            429,
            &error_body("too many connections"),
            &[("retry-after", "1".into()), (HDR_RESPONSE_REQUEST, request.clone())],
            true,
        );
        let _ = timeout(idle, s.write_all(&out)).await;
        let _ = timeout(idle, s.shutdown()).await;
        log(
            &sh,
            access(
                &ag,
                request,
                now_ms(),
                "",
                "",
                429,
                0,
                0,
                out.len() as u64,
                Some("connections"),
            ),
        )
        .await;
        return;
    };
    let _ = sh
        .connections
        .send(connection(&ag, sh.limits.max_connections, conn, ConnEvent::Open))
        .await;
    let accepted = Instant::now();
    let mut tally = Tally { requests: 0, last_end: accepted };
    let mut stop = sh.stop.clone();
    let mut buf = Vec::with_capacity(4096);
    let how = loop {
        if let Err(how) = one_request(&sh, &ag, &mut s, &mut buf, &mut stop, &mut tally).await {
            break how;
        }
    };
    let _ = timeout(idle, s.shutdown()).await;
    // An idle close sent no reply, so there is none for a lingering read to protect, and on vsock
    // (no half-close) the linger would hold the slot its full second for a guest already gone.
    if *stop.borrow() == RUNNING && how != ConnClose::Idle {
        linger(&mut s).await;
    }
    // The slot is held until here, linger included: the close line reports the slot's whole hold.
    drop(slot);
    let closed = Connection {
        ms: Some(accepted.elapsed().as_millis() as u64),
        requests: Some(tally.requests),
        idle_ms: Some(tally.last_end.elapsed().as_millis() as u64),
        how: Some(how),
        ..connection(&ag, sh.limits.max_connections, conn, ConnEvent::Close)
    };
    let _ = sh.connections.send(closed).await;
}

/// What a connection has carried so far, for its close line.
struct Tally {
    requests: u64,
    /// When its last request's access line was queued (its accept, before any).
    last_end: Instant,
}

/// A connection line stamped now, with the agent's slots held as its semaphore reports them
/// (approximate: a concurrent accept or close can move the count between the event and the read).
fn connection(ag: &Agent, max: u32, conn: u64, event: ConnEvent) -> Connection {
    let free = ag.conns.available_permits().min(max as usize) as u32;
    Connection::new(now_ms(), ag.name.clone(), conn, event, max - free)
}

/// A refusal's line. A refusal means every slot was taken, so `open` is the limit itself: read
/// back from the semaphore after the failed acquire, a concurrent close could make it say less.
fn refused(ag: &Agent, max: u32, conn: u64, request: String) -> Connection {
    Connection {
        request: Some(request),
        ..Connection::new(now_ms(), ag.name.clone(), conn, ConnEvent::Refused, max)
    }
}

/// After our side is shut, read and discard what the guest is still sending (bounded), so a guest
/// mid-write sees our reply and a clean close instead of a broken pipe.
async fn linger<S: AsyncRead + Unpin>(s: &mut S) {
    let mut chunk = vec![0u8; COPY_BUF];
    let mut left = LINGER_BYTES;
    let _ = timeout(LINGER, async {
        while left > 0 {
            match s.read(&mut chunk).await {
                Ok(n) if n > 0 => left = left.saturating_sub(n),
                _ => return,
            }
        }
    })
    .await;
}

#[allow(clippy::too_many_arguments)]
fn access(
    ag: &Agent,
    request: String,
    at_ms: i64,
    method: &str,
    path: &str,
    status: u16,
    ms: u64,
    bytes_in: u64,
    bytes_out: u64,
    refused: Option<&str>,
) -> Access {
    Access {
        at_ms,
        agent: ag.name.clone(),
        request,
        method: method.into(),
        path: path.into(),
        status,
        ms,
        bytes_in,
        bytes_out,
        refused: refused.map(Into::into),
    }
}

/// Queues an access line; `false` if the writer has failed.
async fn log(sh: &Shared, a: Access) -> bool {
    sh.access.send(a).await.is_ok()
}

enum Route {
    Health,
    World { wait: bool },
    Model,
}

fn route(path: &str) -> Option<Route> {
    match path {
        "/edge/health" => Some(Route::Health),
        "/mcp" => Some(Route::World { wait: false }),
        "/world/wait" => Some(Route::World { wait: true }),
        p if p.starts_with("/world/") => Some(Route::World { wait: false }),
        p if p.starts_with("/v1/") => Some(Route::Model),
        _ => None,
    }
}

/// One request: what it was, and what became of it (for the reply and its one access line).
struct Req<'a> {
    sh: &'a Shared,
    ag: &'a Agent,
    request: String,
    at_ms: i64,
    start: Instant,
    method: String,
    path: String,
    bytes_in: u64,
    prog: Progress,
    refused: Option<String>,
    /// What ends the connection, if this request does (`None` and no keep-alive: a request that
    /// ended it in the ordinary way, [`ConnClose::Closed`]).
    how: Option<ConnClose>,
}

impl Req<'_> {
    /// Sends an edge-made error reply and returns whether the connection may carry another request.
    async fn refuse<S: AsyncWrite + Unpin>(
        &mut self,
        s: &mut S,
        status: u16,
        why: &str,
        extra: &[(&str, String)],
        close: bool,
    ) -> bool {
        let mut extra = extra.to_vec();
        extra.push((HDR_RESPONSE_REQUEST, self.request.clone()));
        let out = reply(status, &error_body(why), &extra, close);
        let idle = Duration::from_millis(self.sh.limits.idle_timeout_ms);
        self.prog.status = status;
        self.refused = Some(why.into());
        let sent = matches!(timeout(idle, s.write_all(&out)).await, Ok(Ok(())));
        if sent {
            self.prog.bytes_out = out.len() as u64;
        } else {
            self.how.get_or_insert(ConnClose::Client);
        }
        sent && !close
    }

    /// The request ended without a reply from us (the guest left, or it was cut), ending the
    /// connection `how`.
    fn ended(&mut self, why: &str, how: ConnClose) -> bool {
        self.refused.get_or_insert_with(|| why.into());
        self.how.get_or_insert(how);
        false
    }

    fn access(self) -> Access {
        Access {
            at_ms: self.at_ms,
            agent: self.ag.name.clone(),
            request: self.request,
            method: self.method,
            path: self.path,
            status: self.prog.status,
            ms: self.start.elapsed().as_millis() as u64,
            bytes_in: self.bytes_in,
            bytes_out: self.prog.bytes_out,
            refused: self.refused,
        }
    }
}

/// Serves one request and writes its access line. `Ok` to read another on this connection,
/// otherwise what ended it.
async fn one_request<S: AsyncRead + AsyncWrite + Unpin>(
    sh: &Shared,
    ag: &Agent,
    s: &mut S,
    buf: &mut Vec<u8>,
    stop: &mut watch::Receiver<u8>,
    tally: &mut Tally,
) -> Result<(), ConnClose> {
    let idle = Duration::from_millis(sh.limits.idle_timeout_ms);
    // Idle between requests: wait for the first byte, unless the edge is stopping. After a
    // request the wait is the short keep-alive limit: a guest client that pooled the connection
    // and went quiet, or closed it where the transport carries no close (vsock, where the
    // forwarder's 5 s drain stands in), gives the slot back within it instead of holding one of
    // the agent's few slots until the idle timeout.
    if buf.is_empty() {
        let wait = if tally.requests == 0 { idle } else { sh.limits.keepalive_idle() };
        let mut chunk = [0u8; 4096];
        tokio::select! {
            biased;
            () = reached(stop, DRAINING) => return Err(ConnClose::Drain),
            r = timeout(wait, s.read(&mut chunk)) => match r {
                Ok(Ok(n)) if n > 0 => buf.extend_from_slice(&chunk[..n]),
                Ok(_) => return Err(ConnClose::Client),
                Err(_) => return Err(ConnClose::Idle),
            },
        }
    }
    if sh.access.is_closed() {
        // Fail closed: a request the edge cannot record is not routed.
        let out = reply(503, &error_body("access log unavailable"), &[], true);
        let _ = timeout(idle, s.write_all(&out)).await;
        return Err(ConnClose::Error);
    }
    let mut r = Req {
        sh,
        ag,
        request: ag.next_request(),
        at_ms: now_ms(),
        start: Instant::now(),
        method: String::new(),
        path: String::new(),
        bytes_in: 0,
        prog: Progress::default(),
        refused: None,
        how: None,
    };
    let keep = tokio::select! {
        biased;
        () = reached(stop, CUT) => None,
        k = handle(&mut r, s, buf) => Some(k),
    };
    let keep = keep.unwrap_or_else(|| r.ended("edge stopped", ConnClose::Cut));
    let how = r.how.unwrap_or(ConnClose::Closed);
    let logged = log(sh, r.access()).await;
    tally.requests += 1;
    tally.last_end = Instant::now();
    match (logged, keep) {
        (false, _) => Err(ConnClose::Error),
        (true, true) => Ok(()),
        (true, false) => Err(how),
    }
}

/// Everything between the first byte of a request and the end of its reply; the outcome lands in
/// `r`.
async fn handle<S: AsyncRead + AsyncWrite + Unpin>(
    r: &mut Req<'_>,
    s: &mut S,
    buf: &mut Vec<u8>,
) -> bool {
    let (sh, ag) = (r.sh, r.ag);
    let l = &sh.limits;
    let idle = Duration::from_millis(l.idle_timeout_ms);
    let mut response_head_idle = idle;
    let mut deadline = r.start + Duration::from_millis(l.request_timeout_ms);
    let head_len = match http::read_head(s, buf, l.max_head_bytes, idle, deadline).await {
        Ok(Some(n)) => n,
        Ok(None) => return r.ended("client closed mid-head", ConnClose::Client),
        Err(ReadErr::TooLarge) => {
            r.bytes_in = buf.len() as u64;
            return r.refuse(s, 413, "request head too large", &[], true).await;
        }
        Err(ReadErr::Timeout) => {
            r.bytes_in = buf.len() as u64;
            return r.refuse(s, 408, "request head timed out", &[], true).await;
        }
        Err(ReadErr::Eof | ReadErr::Io) => {
            r.bytes_in = buf.len() as u64;
            return r.ended("client closed mid-head", ConnClose::Client);
        }
    };
    r.bytes_in = head_len as u64;
    let head = match http::parse_request(&buf[..head_len]) {
        Ok(h) => h,
        Err(e) => {
            let (st, why) = match e {
                ParseErr::TooManyHeaders => (413, "too many headers"),
                ParseErr::Version => (505, "HTTP/1.1 only"),
                ParseErr::Malformed => (400, "malformed request"),
            };
            return r.refuse(s, st, why, &[], true).await;
        }
    };
    buf.drain(..head_len);
    r.method = head.method.clone();
    let raw_path = head.target.split_once('?').map_or(head.target.as_str(), |(p, _)| p);
    r.path = raw_path.chars().take(256).collect();
    let length = head.content_length();
    // Anything that leaves body bytes unread on the socket ends the connection.
    let close = head.connection_has("close") || length != Ok(0);

    let refill =
        ag.bucket.lock().unwrap_or_else(|p| p.into_inner()).take(l.rps, l.burst, Instant::now());
    if let Err(wait) = refill {
        let secs = wait.as_secs_f64().ceil().max(1.0) as u64;
        return r.refuse(s, 429, "rate limited", &[("retry-after", secs.to_string())], close).await;
    }
    if !matches!(head.method.as_str(), "GET" | "POST" | "DELETE") {
        return r
            .refuse(s, 405, "method not allowed", &[("allow", "GET, POST, DELETE".into())], close)
            .await;
    }
    let Some(path) = http::clean_path(&head.target) else {
        return r.refuse(s, 400, "bad request target", &[], close).await;
    };
    let Some(rt) = route(path) else {
        return r.refuse(s, 404, "no such route", &[], close).await;
    };
    // Framing is checked for every route, the edge's own included.
    let n = match length {
        Ok(n) => n,
        Err(BodyErr::Chunked) => {
            return r.refuse(s, 411, "send content-length, not transfer-encoding", &[], true).await;
        }
        Err(BodyErr::Bad) => return r.refuse(s, 400, "bad content-length", &[], true).await,
    };
    let (upstream, max_body, wait) = match rt {
        Route::Health => {
            if head.method != "GET" {
                return r
                    .refuse(s, 405, "method not allowed", &[("allow", "GET".into())], close)
                    .await;
            }
            if n > 0 {
                return r.refuse(s, 413, "body too large", &[], true).await;
            }
            let body = serde_json::json!({"ok": true, "agent": ag.name, "limits": l}).to_string();
            let out = reply(200, &body, &[(HDR_RESPONSE_REQUEST, r.request.clone())], close);
            r.prog.status = 200;
            if !matches!(timeout(idle, s.write_all(&out)).await, Ok(Ok(()))) {
                return r.ended("client gone", ConnClose::Client);
            }
            r.prog.bytes_out = out.len() as u64;
            return !close;
        }
        Route::World { wait } => (&sh.world, l.world_max_body_bytes, wait),
        Route::Model => match &sh.gateway {
            Some(g) => {
                deadline = r.start + Duration::from_millis(l.model_request_timeout_ms);
                // A buffered model completion can compute without sending headers.
                // Keep guest uploads and all response bodies on the ordinary idle cap.
                response_head_idle = Duration::from_millis(l.model_request_timeout_ms);
                (g, l.model_max_body_bytes, false)
            }
            None => return r.refuse(s, 503, "no model gateway in this run", &[], close).await,
        },
    };
    if n > max_body {
        return r.refuse(s, 413, "body too large", &[], true).await;
    }
    let n = n as usize;
    let _parked = if wait {
        match ag.waits.clone().try_acquire_owned() {
            Ok(p) => Some(p),
            Err(_) => {
                return r
                    .refuse(s, 429, "too many parked waits", &[("retry-after", "1".into())], close)
                    .await
            }
        }
    } else {
        None
    };
    let mut expects = head.get("expect");
    if let Some(e) = expects.next() {
        if !e.eq_ignore_ascii_case(b"100-continue") || expects.next().is_some() {
            return r.refuse(s, 417, "unsupported expect", &[], true).await;
        }
        if n > buf.len() &&
            !matches!(
                timeout(idle, s.write_all(b"HTTP/1.1 100 Continue\r\n\r\n")).await,
                Ok(Ok(()))
            )
        {
            return r.ended("client gone", ConnClose::Client);
        }
    }
    while buf.len() < n {
        let mut chunk = vec![0u8; (n - buf.len()).min(COPY_BUF)];
        match timeout_at(deadline.min(Instant::now() + idle), s.read(&mut chunk)).await {
            Ok(Ok(k)) if k > 0 => buf.extend_from_slice(&chunk[..k]),
            Ok(_) => {
                r.bytes_in += buf.len() as u64;
                return r.ended("client closed mid-body", ConnClose::Client);
            }
            Err(_) => return r.refuse(s, 408, "request body timed out", &[], true).await,
        }
    }
    let body: Vec<u8> = buf.drain(..n).collect();
    r.bytes_in += n as u64;
    let close = head.connection_has("close");

    let req = upstream_request(&head, &body, &ag.name, &r.request, &sh.secret);
    let t = Timeouts {
        idle,
        response_head_idle,
        // `/world/wait` parks by design: only the upstream idle cap applies.
        deadline: (!wait).then_some(deadline),
    };
    match exchange(upstream, &req, s, close, t, &mut r.prog, &r.request).await {
        Ok(keep) => keep,
        Err(f) if !r.prog.started => {
            let (st, why) = match f {
                Fail::Timeout => (504, "upstream timed out"),
                Fail::Client => return r.ended("client gone", ConnClose::Client),
                Fail::Connect | Fail::Upstream => (502, "upstream unavailable"),
            };
            r.refuse(s, st, why, &[], true).await;
            false
        }
        Err(f) => match f {
            Fail::Timeout => r.ended("upstream timed out mid-reply", ConnClose::Error),
            Fail::Client => r.ended("client gone mid-reply", ConnClose::Client),
            Fail::Connect | Fail::Upstream => r.ended("upstream broke mid-reply", ConnClose::Error),
        },
    }
}

/// Headers a guest may not pass on: identity-shaped, credentials, and hop-by-hop (the edge frames
/// the hop itself).
fn dropped(name: &str) -> bool {
    name.starts_with(HDR_PREFIX) ||
        name == HDR_RESPONSE_REQUEST ||
        matches!(
            name,
            "authorization" |
                "proxy-authorization" |
                "x-api-key" |
                "api-key" |
                "host" |
                "connection" |
                "keep-alive" |
                "proxy-connection" |
                "te" |
                "trailer" |
                "transfer-encoding" |
                "upgrade" |
                "content-length" |
                "expect"
        )
}

fn upstream_request(
    head: &ReqHead,
    body: &[u8],
    agent: &str,
    request: &str,
    secret: &[u8],
) -> Vec<u8> {
    let mut out = Vec::with_capacity(512 + body.len());
    out.extend_from_slice(
        format!("{} {} HTTP/1.1\r\nhost: openswarm\r\n", head.method, head.target).as_bytes(),
    );
    for (n, v) in head.headers.iter().filter(|(n, _)| !dropped(n)) {
        out.extend_from_slice(n.as_bytes());
        out.extend_from_slice(b": ");
        out.extend_from_slice(v);
        out.extend_from_slice(b"\r\n");
    }
    if !body.is_empty() || head.method != "GET" {
        out.extend_from_slice(format!("content-length: {}\r\n", body.len()).as_bytes());
    }
    let t = tag::sign(secret, agent, request);
    out.extend_from_slice(
        format!("{HDR_AGENT}: {agent}\r\n{HDR_REQUEST}: {request}\r\n{HDR_TAG}: {t}\r\nconnection: close\r\n\r\n")
            .as_bytes(),
    );
    out.extend_from_slice(body);
    out
}

#[derive(Default)]
struct Progress {
    started: bool,
    status: u16,
    bytes_out: u64,
}

enum Fail {
    Connect,
    Upstream,
    Timeout,
    Client,
}

#[derive(Clone, Copy)]
struct Timeouts {
    /// Any single write to the guest; also upstream body silence, streams included.
    idle: Duration,
    /// Upstream response-head silence. A model gets its bounded computation allowance;
    /// other routes retain the ordinary idle limit.
    response_head_idle: Duration,
    /// The whole request, unless it is a stream. Lifted once a `text/event-stream` reply starts.
    deadline: Option<Instant>,
}

impl Timeouts {
    fn until(&self, d: Duration) -> Instant {
        let t = Instant::now() + d;
        self.deadline.map_or(t, |dl| dl.min(t))
    }
}

async fn to_client<S: AsyncWrite + Unpin>(
    s: &mut S,
    b: &[u8],
    t: &Timeouts,
    p: &mut Progress,
) -> Result<(), Fail> {
    match timeout_at(t.until(t.idle), s.write_all(b)).await {
        Ok(Ok(())) => {
            p.bytes_out += b.len() as u64;
            Ok(())
        }
        Ok(Err(_)) => Err(Fail::Client),
        Err(_) if t.deadline.is_some_and(|d| Instant::now() >= d) => Err(Fail::Timeout),
        Err(_) => Err(Fail::Client),
    }
}

/// Sends `req` to the upstream and streams the reply to the guest as it arrives, its head stamped
/// with the edge's request id `request` ([`HDR_RESPONSE_REQUEST`]; an upstream copy is dropped).
/// Returns whether the guest connection may carry another request.
#[allow(clippy::too_many_arguments)]
async fn exchange<S: AsyncWrite + Unpin>(
    upstream: &Upstream,
    req: &[u8],
    s: &mut S,
    client_close: bool,
    mut t: Timeouts,
    p: &mut Progress,
    request: &str,
) -> Result<bool, Fail> {
    let mut up = match connect_checked(&upstream.path, upstream.peer, t.until(t.idle)).await {
        Ok(u) => u,
        Err(AuthError::DeadlineElapsed) => return Err(Fail::Timeout),
        Err(_) => return Err(Fail::Connect),
    };
    match timeout_at(t.until(t.idle), up.write_all(req)).await {
        Ok(Ok(())) => {}
        Ok(Err(_)) => return Err(Fail::Upstream),
        Err(_) => return Err(Fail::Timeout),
    }
    let mut rbuf = Vec::with_capacity(4096);
    let far = Instant::now() + Duration::from_secs(365 * 24 * 3600);
    let head = loop {
        let n = match http::read_head(
            &mut up,
            &mut rbuf,
            MAX_UPSTREAM_HEAD,
            t.response_head_idle,
            t.deadline.unwrap_or(far),
        )
        .await
        {
            Ok(Some(n)) => n,
            Err(ReadErr::Timeout) => return Err(Fail::Timeout),
            _ => return Err(Fail::Upstream),
        };
        let h = http::parse_response(&rbuf[..n]).ok_or(Fail::Upstream)?;
        rbuf.drain(..n);
        match h.status {
            101 => return Err(Fail::Upstream),
            100..=199 => continue,
            _ => break h,
        }
    };
    let framing = head.framing().ok_or(Fail::Upstream)?;
    if head.is_event_stream() {
        t.deadline = None;
    }
    let close = client_close || framing == Framing::Close;
    let mut out = format!("HTTP/1.1 {} {}\r\n", head.status, head.reason).into_bytes();
    for (n, v) in &head.headers {
        if matches!(n.as_str(), "connection" | "keep-alive" | "proxy-connection" | "upgrade") ||
            n == HDR_RESPONSE_REQUEST
        {
            continue;
        }
        out.extend_from_slice(n.as_bytes());
        out.extend_from_slice(b": ");
        out.extend_from_slice(v);
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(format!("{HDR_RESPONSE_REQUEST}: {request}\r\n").as_bytes());
    if close {
        out.extend_from_slice(b"connection: close\r\n");
    }
    out.extend_from_slice(b"\r\n");
    p.status = head.status;
    p.started = true;
    let mut left = match framing {
        Framing::Empty => return to_client(s, &out, &t, p).await.map(|()| !close),
        Framing::Length(n) => Some(n),
        Framing::Chunked | Framing::Close => None,
    };
    // The head and whatever body came with it go out in one write.
    let first = left.map_or(rbuf.len(), |n| rbuf.len().min(n as usize));
    out.extend_from_slice(&rbuf[..first]);
    to_client(s, &out, &t, p).await?;
    if let Some(n) = left.as_mut() {
        *n -= first as u64;
    }
    let mut chunk = vec![0u8; COPY_BUF];
    while left != Some(0) {
        let want = left.map_or(COPY_BUF, |n| (n as usize).min(COPY_BUF));
        let k = match timeout_at(t.until(t.idle), up.read(&mut chunk[..want])).await {
            Ok(Ok(0)) if left.is_none() => break,
            Ok(Ok(0)) | Ok(Err(_)) => return Err(Fail::Upstream),
            Ok(Ok(k)) => k,
            Err(_) => return Err(Fail::Timeout),
        };
        to_client(s, &chunk[..k], &t, p).await?;
        if let Some(n) = left.as_mut() {
            *n -= k as u64;
        }
    }
    Ok(!close)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bucket() {
        let t0 = Instant::now();
        let mut b = Bucket { tokens: 2.0, last: t0 };
        assert!(b.take(1.0, 2, t0).is_ok());
        assert!(b.take(1.0, 2, t0).is_ok());
        let wait = b.take(1.0, 2, t0).unwrap_err();
        assert_eq!(wait, Duration::from_secs(1));
        assert!(b.take(1.0, 2, t0 + Duration::from_secs(1)).is_ok());
        // refill caps at burst
        let mut b = Bucket { tokens: 0.0, last: t0 };
        let later = t0 + Duration::from_secs(100);
        assert!(b.take(1.0, 2, later).is_ok());
        assert!(b.take(1.0, 2, later).is_ok());
        assert!(b.take(1.0, 2, later).is_err());
    }

    /// A refusal's `open` is the limit even if a slot came free between the failed acquire and
    /// the line: the semaphore would then say 7 of 8, the misleading reading the log rules out.
    #[test]
    fn a_refusal_reports_every_slot_taken() {
        let ag = Agent {
            name: "local/agent-8".into(),
            bucket: Mutex::new(Bucket { tokens: 1.0, last: Instant::now() }),
            conns: Arc::new(Semaphore::new(1)),
            waits: Arc::new(Semaphore::new(1)),
            counter: AtomicU64::new(0),
        };
        let line = refused(&ag, 8, 9, "agent-8-84".into());
        assert_eq!(
            (line.event, line.open, line.request.as_deref()),
            (ConnEvent::Refused, 8, Some("agent-8-84"))
        );
        assert_eq!(connection(&ag, 8, 9, ConnEvent::Open).open, 7, "an open reads the semaphore");
    }

    #[test]
    fn listener_dir_must_be_the_edges() {
        let dir =
            std::env::temp_dir().join(format!("openswarm-edge-dircheck-{}", std::process::id()));
        fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        let m = fs::symlink_metadata(&dir).unwrap();
        let me = m.uid();
        assert!(check_listener_dir(&dir, &m, me).is_ok());
        // The same 0700 directory, seen by an edge running as anyone else, is someone else's:
        // refused.
        let err = check_listener_dir(&dir, &m, me.wrapping_add(1)).unwrap_err();
        assert_eq!(
            err.to_string(),
            format!("{} is owned by uid {me}, not the edge (uid {})", dir.display(), me + 1)
        );
        fs::remove_dir(&dir).unwrap();
    }

    #[test]
    fn strips_identity_and_credentials() {
        let head = http::parse_request(
            b"POST /v1/messages HTTP/1.1\r\nHost: evil\r\nX-OpenSwarm-Agent: agent-1\r\nx-openswarm-tag: 00\r\n\
              Authorization: Bearer k\r\nX-Api-Key: k\r\napi-key: k\r\nContent-Length: 2\r\nx-keep: yes\r\n\r\n",
        )
        .unwrap();
        let out = String::from_utf8(upstream_request(&head, b"{}", "agent-2", "agent-2-1", b"s"))
            .unwrap();
        let lower = out.to_ascii_lowercase();
        assert!(
            !lower.contains("agent-1") && !lower.contains("bearer") && !lower.contains("api-key")
        );
        assert!(!lower.contains("evil"));
        assert!(out.contains("x-keep: yes\r\n"));
        assert!(out.contains("x-openswarm-agent: agent-2\r\nx-openswarm-request: agent-2-1\r\n"));
        assert!(out.contains(&format!(
            "x-openswarm-tag: {}\r\n",
            tag::sign(b"s", "agent-2", "agent-2-1")
        )));
        assert!(out.ends_with("\r\n\r\n{}"));
    }
}
