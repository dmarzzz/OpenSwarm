//! The gateway's HTTP side: edge-tagged requests on a private unix socket (peer uid checked before
//! any byte is read), admission through the ledger, forwarding with streaming passthrough inside a
//! task the gateway owns, settlement, the report line per call written by the ledger, and an admin
//! socket for `/status` and `/stop-admission`.

use std::{
    convert::Infallible,
    ffi::OsStr,
    fs::File,
    io::Write as _,
    os::unix::fs::{FileTypeExt, PermissionsExt},
    path::Path,
    pin::Pin,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex,
    },
    task::{Context, Poll},
    time::{Duration, Instant},
};

use anyhow::{bail, Context as _};
use bytes::Bytes;
use http_body::{Body, Frame};
use http_body_util::{combinators::BoxBody, BodyExt, Full, Limited};
use hyper::{
    body::Incoming,
    header::{
        HeaderMap, HeaderName, HeaderValue, ACCEPT, AUTHORIZATION, CONTENT_LENGTH, CONTENT_TYPE,
    },
    service::service_fn,
    Method, Request, Response, StatusCode,
};
use hyper_rustls::{HttpsConnector, HttpsConnectorBuilder};
use hyper_util::{
    client::legacy::{connect::HttpConnector, Client},
    rt::{TokioExecutor, TokioIo, TokioTimer},
};
use openswarm_proto::Spend;
use openswarm_service_auth::{authorize, ExpectedPeer};
use serde_json::{json, Map, Value};
use tokio::{
    net::{UnixListener, UnixStream},
    sync::{broadcast, mpsc, oneshot, OwnedSemaphorePermit, Semaphore},
    task::JoinSet,
};

use crate::{
    bodies::{self, Reply, Tee},
    capture::{self, Capture, Outcome as CaptureOutcome, RefusalStage},
    config::{Config, Mode, Peers},
    journal::{LedgerError, Outcome, Summary},
    ledger::{self, now_ms, AdmitError, AdmitRequest, Admitted, Faults, Ledger, SettleRequest},
    mock, policy,
    safeopen::{self, DirRule, FileRule, Owner as FileOwner},
    usage::{prepare, Api, Scanner, Usage},
};

/// The in-flight log beside `spend.jsonl`: one `dispatched` line per real call, written right after
/// admission.
pub const CALLS: &str = "calls.jsonl";
/// Lines queued for the `calls.jsonl` writer thread; past this they are dropped and counted, never
/// waited for.
pub const CALLS_QUEUE: usize = 1024;

/// The largest request body accepted.
pub const MAX_BODY: usize = 4 << 20;
/// The largest error body read back from the upstream (it is buffered to redact the key).
const MAX_ERROR_BODY: usize = 1 << 20;
const HEADER_TIMEOUT: Duration = Duration::from_secs(30);
const BODY_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_ID: usize = 128;
/// How long `shutdown` and the finalizer wait for in-flight calls to settle before cancelling them.
const SHUTDOWN_WAIT: Duration = Duration::from_secs(60);
/// How long `shutdown` and the finalizer wait, before the seal, for the `calls.jsonl` and public
/// writer threads to write every line queued so far.
pub const CALLS_FLUSH_WAIT: Duration = Duration::from_secs(10);
/// After cancellation, how long the backstop settles get to land.
const CANCEL_WAIT: Duration = Duration::from_secs(5);
/// Admin connections at once: reserved capacity, so status and stop-admission answer under model
/// saturation.
const ADMIN_CONNECTIONS: usize = 8;

type BoxError = Box<dyn std::error::Error + Send + Sync>;
type Out = Response<BoxBody<Bytes, BoxError>>;
type Upstream = Client<HttpsConnector<HttpConnector>, Full<Bytes>>;

/// Who may connect to each socket.
#[derive(Debug, Clone, Copy)]
struct PeerPolicy {
    model: ExpectedPeer,
    coordinator: ExpectedPeer,
    witness: ExpectedPeer,
    dev: bool,
}

/// Where the serve loops take connections from. A plain [`UnixListener`] yields every accepted
/// stream; an adapter (the native entry wraps C10's guarded listener) may refuse a peer itself.
/// Either way the loop still takes its permit before the accept and runs its own peer check on
/// every stream it is handed.
pub trait Accept: Send + Sync + 'static {
    /// `Ok(Some)` an accepted stream, nothing read from it; `Ok(None)` the adapter refused the peer
    /// (dropped, nothing read or written); `Err` the accept itself failed.
    fn accept_stream(
        &self,
    ) -> impl std::future::Future<Output = std::io::Result<Option<UnixStream>>> + Send;
}

impl Accept for UnixListener {
    async fn accept_stream(&self) -> std::io::Result<Option<UnixStream>> {
        self.accept().await.map(|(s, _)| Some(s))
    }
}

/// One running gateway.
pub struct Gateway {
    cfg: Config,
    secret: Vec<u8>,
    ledger: Ledger,
    refused: Mutex<std::collections::BTreeMap<String, u64>>,
    refused_peers: AtomicU64,
    in_flight: AtomicU64,
    /// Test hook: drop the next admitted call unsettled, so the guard's backstop is exercised.
    abort_after_admit: AtomicBool,
    /// What the finalizer (after `/stop-admission`) produced: the sealed summary or the typed
    /// failure.
    finalized: Mutex<Option<Result<Summary, String>>>,
    /// How long a service shutdown waits for in-flight calls ([`SHUTDOWN_WAIT`] unless a test
    /// shortens it).
    shutdown_wait: Duration,
    /// How long the call logs get to flush before the seal ([`CALLS_FLUSH_WAIT`] unless a test
    /// shortens it).
    calls_flush_wait: Duration,
    /// Model connections, calls (a permit covers the buffered body through settlement), admin
    /// connections.
    conn_permits: Arc<Semaphore>,
    call_permits: Arc<Semaphore>,
    admin_permits: Arc<Semaphore>,
    /// Every call task, owned: drained at shutdown, cancelled past the deadline (the guard then
    /// settles).
    call_tasks: Mutex<JoinSet<()>>,
    client: Upstream,
    peers: PeerPolicy,
    run: String,
    /// `calls.jsonl`, when it opened: an observation only, never part of the ledger or a call's
    /// outcome.
    calls: Option<CallsLog>,
    /// The native host's `public/calls.jsonl` (LIVE_API N4), when the registration pre-created it:
    /// every `dispatched` line and, after its reply, every settled or refused call with its
    /// `phase`, through the same kind of bounded writer thread. An observation the collector
    /// reads; never the ledger, never waited on.
    public: Option<CallsLog>,
    capture: Option<Capture>,
}

/// The native host's pre-created public files a gateway appends to (LIVE_API N4); both `None` on
/// the development profile.
#[derive(Clone, Copy, Debug, Default)]
pub struct Public<'a> {
    /// `public/calls.jsonl`: every `dispatched` line and every settled or refused call.
    pub calls: Option<&'a Path>,
    /// `public/bodies.jsonl`: with `record_bodies`, a byte copy of `bodies.jsonl`, written by its
    /// writer thread ([`crate::ledger::Config::public_bodies`]). Ignored with `record_bodies` off.
    pub bodies: Option<&'a Path>,
}

impl Gateway {
    /// Open a gateway for the run in `dir`: the ledger (lock, journal, report, recovery) and the
    /// upstream client. Call inside a Tokio runtime (the development peer policy needs one).
    pub fn open(
        cfg: Config,
        secret: Vec<u8>,
        dir: &Path,
        run: &str,
        faults: Faults,
    ) -> anyhow::Result<Arc<Gateway>> {
        Self::open_publishing(cfg, secret, dir, run, faults, Public::default())
    }

    /// [`Gateway::open`], also publishing to the native host's `public/` files ([`Public`],
    /// LIVE_API N4): regular files registration pre-created, owned by this uid, opened for
    /// append. A file that cannot be opened is logged and the gateway runs without it (the
    /// ledger and `bodies.jsonl` are the record; the projections are for the collector).
    pub fn open_publishing(
        cfg: Config,
        secret: Vec<u8>,
        dir: &Path,
        run: &str,
        faults: Faults,
        public: Public<'_>,
    ) -> anyhow::Result<Arc<Gateway>> {
        Self::open_publishing_with_capture(cfg, secret, dir, run, faults, public, None)
    }

    /// [`Gateway::open_publishing`] with optional bounded typed Echo capture. The caller owns its
    /// off-executor receiver and loss reconciliation. This enables no new archive/config format;
    /// public call publication retains its existing independent behavior.
    pub fn open_publishing_with_capture(
        cfg: Config,
        secret: Vec<u8>,
        dir: &Path,
        run: &str,
        faults: Faults,
        public: Public<'_>,
        capture: Option<Capture>,
    ) -> anyhow::Result<Arc<Gateway>> {
        if secret.is_empty() {
            bail!("the edge secret is empty");
        }
        let peers = match cfg.peers {
            Peers::Dev => {
                let me = ExpectedPeer::development_current().context("development peer policy")?;
                PeerPolicy { model: me, coordinator: me, witness: me, dev: true }
            }
            Peers::Native { edge_uid, coordinator_uid, witness_uid } => PeerPolicy {
                model: ExpectedPeer::native_service(edge_uid).context("native edge peer")?,
                coordinator: ExpectedPeer::native_service(coordinator_uid)
                    .context("native coordinator peer")?,
                witness: ExpectedPeer::native_service(witness_uid)
                    .context("native witness peer")?,
                dev: false,
            },
        };
        let lcfg = ledger::Config {
            run: run.to_string(),
            policy: cfg.policy(),
            secrets: cfg.secrets.name().to_string(),
            limits: cfg.ledger.clone(),
            record_bodies: cfg.record_bodies,
            public_bodies: public.bodies.map(Path::to_path_buf),
        };
        let shutdown_wait = faults.shutdown_wait.unwrap_or(SHUTDOWN_WAIT);
        let calls_flush_wait = faults.calls_flush_wait.unwrap_or(CALLS_FLUSH_WAIT);
        let opened = Ledger::open(dir, lcfg, faults)?;
        if opened.backfilled > 0 || !opened.recovered.is_empty() {
            tracing::warn!(
                backfilled = opened.backfilled,
                recovered = opened.recovered.len(),
                "ledger reopened: open calls marked uncertain and the run blocked; report lines backfilled"
            );
        }
        let mut http = HttpConnector::new();
        http.enforce_http(false);
        http.set_nodelay(true);
        http.set_connect_timeout(Some(Duration::from_secs_f64(cfg.connect_timeout_s)));
        let https = HttpsConnectorBuilder::new()
            .with_provider_and_webpki_roots(rustls::crypto::ring::default_provider())
            .context("TLS config")?
            .https_or_http()
            .enable_http1()
            .wrap_connector(http);
        // No pooled-connection retry: one durable dispatch is sent at most once.
        let client = Client::builder(TokioExecutor::new())
            .pool_idle_timeout(Duration::from_secs(90))
            .pool_max_idle_per_host(256)
            .retry_canceled_requests(false)
            .build(https);
        let calls_log = match open_calls(dir)
            .and_then(|f| CallsLog::start(f).map_err(|e| e.to_string()))
        {
            Ok(log) => Some(log),
            Err(why) => {
                let path = dir.join(CALLS);
                tracing::warn!(path = %path.display(), why = %why, "calls.jsonl not opened: no dispatched lines");
                None
            }
        };
        let public_log = public.calls.and_then(|path| {
            match open_public(path).and_then(|f| CallsLog::start(f).map_err(|e| e.to_string())) {
                Ok(log) => Some(log),
                Err(why) => {
                    tracing::warn!(path = %path.display(), why = %why, "public calls not opened: nothing is published");
                    None
                }
            }
        });
        let (connections, calls) = (cfg.limits.connections, cfg.limits.calls);
        Ok(Arc::new(Gateway {
            cfg,
            secret,
            ledger: opened.ledger,
            refused: Mutex::default(),
            refused_peers: AtomicU64::new(0),
            in_flight: AtomicU64::new(0),
            abort_after_admit: AtomicBool::new(false),
            finalized: Mutex::new(None),
            shutdown_wait,
            calls_flush_wait,
            conn_permits: Arc::new(Semaphore::new(connections)),
            call_permits: Arc::new(Semaphore::new(calls)),
            admin_permits: Arc::new(Semaphore::new(ADMIN_CONNECTIONS)),
            call_tasks: Mutex::new(JoinSet::new()),
            client,
            peers,
            run: run.to_string(),
            calls: calls_log,
            public: public_log,
            capture,
        }))
    }

    /// Every line written to `spend.jsonl`, as it is written.
    pub fn subscribe(&self) -> broadcast::Receiver<Spend> {
        self.ledger.subscribe()
    }

    pub fn ledger(&self) -> &Ledger {
        &self.ledger
    }

    /// Test hook: the next admitted call's task ends right after admission, dropping the call
    /// unsettled.
    pub fn test_abort_after_admit(&self) {
        self.abort_after_admit.store(true, Ordering::SeqCst);
    }

    /// Test hook: cancel every call task now (as the drain deadline would); their guards settle
    /// through the backstop.
    pub fn test_abort_calls(&self) {
        self.call_tasks.lock().unwrap_or_else(|e| e.into_inner()).abort_all();
    }

    /// Free permits: (model connections, calls, admin connections).
    pub fn permits(&self) -> (usize, usize, usize) {
        (
            self.conn_permits.available_permits(),
            self.call_permits.available_permits(),
            self.admin_permits.available_permits(),
        )
    }

    /// Call tasks still owned (finished ones are reaped on the next spawn).
    pub fn call_tasks(&self) -> usize {
        self.call_tasks.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    /// Per-agent totals plus the ledger's state (`/status`, and `/spend` in development).
    pub fn totals(&self) -> Value {
        let mut t = self.ledger.totals();
        let refused = self.refused.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if let Some(agents) = t.get_mut("agents").and_then(Value::as_object_mut) {
            for (a, n) in &refused {
                match agents.get_mut(a) {
                    Some(Value::Object(o)) => {
                        o.insert("refused".into(), json!(n));
                    }
                    _ => {
                        agents.insert(a.clone(), json!({"calls": 0, "open": 0, "refused": n, "input_tokens": 0, "output_tokens": 0, "cached_tokens": 0}));
                    }
                }
            }
        }
        let s = self.ledger.summary();
        t["ledger"] = json!({
            "state": self.state(&s),
            "failure": self.ledger.failure(),
            "run": self.run,
            "last_seq": s.last_seq,
            "blocked": s.blocked,
            "sealed": s.sealed,
            "admission": if self.ledger.admission_stopped() { "stopped" } else { "open" },
            "finalized": self.finalized.lock().unwrap_or_else(|e| e.into_inner()).as_ref().map(|r| match r {
                Ok(_) => "sealed".to_string(),
                Err(e) => format!("failed: {e}"),
            }),
        });
        t["refused_peers"] = json!(self.refused_peers.load(Ordering::SeqCst));
        t["refused_after_seal"] = json!(self.ledger.refused_after_seal());
        t["in_flight"] = json!(self.in_flight.load(Ordering::SeqCst));
        let (c, k, a) = self.permits();
        if let Some(c) = &self.calls {
            t["calls_log"] = json!({
                "dropped": c.dropped.load(Ordering::SeqCst),
                "failed": c.failed.load(Ordering::SeqCst),
            });
        }
        if self.ledger.records_bodies() {
            t["bodies"] = json!({"stopped": self.ledger.bodies_stopped()});
        }
        t["permits"] =
            json!({"connections": c, "calls": k, "admin": a, "call_tasks": self.call_tasks()});
        t
    }

    fn state(&self, s: &Summary) -> &'static str {
        if self.ledger.failure().is_some() {
            "failed"
        } else if s.sealed {
            "sealed"
        } else if self.ledger.admission_stopped() {
            "stopped"
        } else if s.blocked {
            "blocked"
        } else {
            "serving"
        }
    }

    /// The admin `/status` body: `summary` is the 8-field `LedgerSummary` the completion check
    /// reads, `detail` the full `Summary` (`ledger::verify`'s struct, `ledger-detail.json`),
    /// `totals` the live books.
    pub fn status(&self) -> Value {
        let s = self.ledger.summary();
        json!({"summary": s.wire(), "detail": s, "totals": self.totals()})
    }

    /// Stop admitting, let in-flight calls settle (bounded), seal the journal (the durable closure,
    /// with the report reconciled), close it. The sealed summary, or the typed failure: a run
    /// without a seal has no closure.
    pub async fn shutdown(&self) -> Result<Summary, LedgerError> {
        self.ledger.stop_admission();
        let drained = self.drain(self.shutdown_wait).await;
        // Every call line queued by the drained calls is written before the seal, so the sealed
        // run's `calls.jsonl` is not missing its last lines; past the deadline the shutdown fails.
        let flushed = self.flush_calls(self.calls_flush_wait).await;
        // Sealed either way: the evidence of a cancelled drain (backstop settles, blocks) belongs
        // on disk too.
        let sealed = self.ledger.seal().await;
        // Closed either way: a failed drain, flush or seal is reported, and the lock is released
        // for the next owner.
        self.ledger.close().await;
        drained?;
        flushed?;
        let s = sealed?;
        tracing::info!(
            complete = s.complete,
            reconciled = s.reconciled,
            sealed = s.sealed,
            "ledger sealed"
        );
        Ok(s)
    }

    /// Wait for the in-flight calls; past the deadline cancel them (their guards settle at the
    /// reservation through the backstop), wait briefly for those settles, and report the
    /// cancellation as a typed error.
    async fn drain(&self, within: Duration) -> Result<(), LedgerError> {
        if self.wait_in_flight(within).await {
            return Ok(());
        }
        let in_flight = self.in_flight.load(Ordering::SeqCst);
        tracing::error!(in_flight, "drain deadline: cancelling the in-flight calls");
        self.test_abort_calls();
        if self.wait_in_flight(CANCEL_WAIT).await {
            tracing::warn!("cancelled calls settled through the backstop");
        }
        Err(LedgerError::Drain { in_flight })
    }

    /// Wait until the `calls.jsonl` and public writer threads have written every line queued so
    /// far: a flush marker queued behind those lines is acknowledged in order. Never blocks an
    /// executor thread (a full queue is retried); past `within`, or with a writer gone, the typed
    /// [`LedgerError::CallsFlush`] names the log.
    async fn flush_calls(&self, within: Duration) -> Result<(), LedgerError> {
        use std::sync::mpsc::{TryRecvError, TrySendError};
        let deadline = tokio::time::Instant::now() + within;
        let mut acks = Vec::new();
        for (log, name) in [(&self.calls, CALLS), (&self.public, "public calls")] {
            let Some(log) = log else { continue };
            let (ack, done) = std::sync::mpsc::sync_channel(1);
            let mut msg = CallsMsg::Flush(ack);
            loop {
                match log.tx.try_send(msg) {
                    Ok(()) => break,
                    Err(TrySendError::Full(m)) if tokio::time::Instant::now() < deadline => {
                        msg = m;
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                    Err(_) => return Err(LedgerError::CallsFlush { log: name }),
                }
            }
            acks.push((done, name));
        }
        for (done, name) in acks {
            loop {
                match done.try_recv() {
                    Ok(()) => break,
                    Err(TryRecvError::Empty) if tokio::time::Instant::now() < deadline => {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                    Err(_) => {
                        tracing::error!(log = name, "call lines not flushed before the seal");
                        return Err(LedgerError::CallsFlush { log: name });
                    }
                }
            }
        }
        Ok(())
    }

    async fn wait_in_flight(&self, within: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + within;
        while self.in_flight.load(Ordering::SeqCst) > 0 {
            if tokio::time::Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        true
    }

    /// After `/stop-admission`: wait for the in-flight calls, then seal; the result shows in
    /// `/status`. The wait is as long as a call may run here (`timeout_s`, then `drain_s` once
    /// its client is gone): the coordinator stops admission at the world's close while agents
    /// still hold calls, and stops the guests only later, which bounds every remaining call by
    /// the drain. A fixed minute gave up on a long call and never sealed (mapw8, mapw10).
    async fn finalize(self: Arc<Self>) {
        let call_bound = Duration::from_secs_f64(self.cfg.timeout_s + self.cfg.drain_s);
        let r = match self.drain(call_bound.max(self.shutdown_wait)).await {
            Ok(()) => {
                let flushed = self.flush_calls(self.calls_flush_wait).await;
                let sealed = self.ledger.seal().await;
                flushed.and(sealed)
            }
            Err(e) => Err(e),
        };
        match &r {
            Ok(s) => tracing::info!(complete = s.complete, "finalized after stop-admission"),
            Err(e) => tracing::error!(error = %e, "finalization failed after stop-admission"),
        }
        *self.finalized.lock().unwrap_or_else(|e| e.into_inner()) =
            Some(r.map_err(|e| e.to_string()));
    }

    /// Serve model connections from `listener` until the task is dropped. A connection permit is
    /// taken before each accept (past the limit, connections wait in the kernel backlog, not in
    /// memory), the peer's kernel uid is checked before any byte is read (a refused peer is
    /// dropped without a response and counted), and every connection task is owned by this
    /// future: dropping it cancels them all.
    pub async fn serve<L: Accept>(self: Arc<Self>, listener: L) {
        let mut conns: JoinSet<()> = JoinSet::new();
        loop {
            while conns.try_join_next().is_some() {}
            let permit = match self.conn_permits.clone().acquire_owned().await {
                Ok(p) => p,
                Err(_) => return,
            };
            let stream = match listener.accept_stream().await {
                Ok(Some(s)) => s,
                Ok(None) => {
                    // the adapter refused the peer before any byte was read; the permit goes back
                    // on drop
                    self.refused_peers.fetch_add(1, Ordering::SeqCst);
                    continue;
                }
                Err(e) => {
                    tracing::warn!(error = %e, "accept failed");
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    continue;
                }
            };
            if let Err(e) = authorize(&stream, self.peers.model) {
                self.refused_peers.fetch_add(1, Ordering::SeqCst);
                tracing::warn!(error = %e, "model socket: peer refused");
                drop(stream);
                continue;
            }
            let gw = self.clone();
            conns.spawn(async move {
                let _permit = permit;
                let svc = service_fn(move |req| {
                    let gw = gw.clone();
                    async move { Ok::<_, Infallible>(gw.handle(req).await) }
                });
                let conn = hyper::server::conn::http1::Builder::new()
                    .timer(TokioTimer::new())
                    .header_read_timeout(HEADER_TIMEOUT)
                    .max_buf_size(64 * 1024)
                    .serve_connection(TokioIo::new(stream), svc);
                if let Err(e) = conn.await {
                    tracing::debug!(error = %e, "connection ended");
                }
            });
        }
    }

    /// Serve the admin socket: the coordinator's and the Witness's uids only; `GET /status`,
    /// `POST /stop-admission`. Its connection permits are its own, so it answers under model
    /// saturation.
    pub async fn serve_admin<L: Accept>(self: Arc<Self>, listener: L) {
        let mut conns: JoinSet<()> = JoinSet::new();
        loop {
            while conns.try_join_next().is_some() {}
            let permit = match self.admin_permits.clone().acquire_owned().await {
                Ok(p) => p,
                Err(_) => return,
            };
            let stream = match listener.accept_stream().await {
                Ok(Some(s)) => s,
                Ok(None) => {
                    // the adapter refused the peer before any byte was read; the permit goes back
                    // on drop
                    self.refused_peers.fetch_add(1, Ordering::SeqCst);
                    continue;
                }
                Err(e) => {
                    tracing::warn!(error = %e, "admin accept failed");
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    continue;
                }
            };
            let ok = authorize(&stream, self.peers.coordinator).is_ok() ||
                authorize(&stream, self.peers.witness).is_ok();
            if !ok {
                self.refused_peers.fetch_add(1, Ordering::SeqCst);
                tracing::warn!("admin socket: peer refused");
                drop(stream);
                continue;
            }
            let gw = self.clone();
            conns.spawn(async move {
                let _permit = permit;
                let svc = service_fn(move |req| {
                    let gw = gw.clone();
                    async move { Ok::<_, Infallible>(gw.handle_admin(req).await) }
                });
                let conn = hyper::server::conn::http1::Builder::new()
                    .timer(TokioTimer::new())
                    .header_read_timeout(HEADER_TIMEOUT)
                    .max_buf_size(64 * 1024)
                    .serve_connection(TokioIo::new(stream), svc);
                if let Err(e) = conn.await {
                    tracing::debug!(error = %e, "admin connection ended");
                }
            });
        }
    }

    async fn handle_admin(self: &Arc<Self>, req: Request<Incoming>) -> Out {
        match (req.method(), req.uri().path()) {
            (&Method::GET, "/status") => json_response(StatusCode::OK, &self.status()),
            (&Method::POST, "/stop-admission") => {
                let first = !self.ledger.admission_stopped();
                self.ledger.stop_admission();
                if first {
                    tracing::warn!("admission stopped by the admin socket; sealing once in-flight calls settle");
                    tokio::spawn(self.clone().finalize());
                }
                let s = self.ledger.summary();
                json_response(
                    StatusCode::OK,
                    &json!({"admission": "stopped", "summary": s.wire(), "detail": s, "finalizing": !s.sealed}),
                )
            }
            _ => error(
                StatusCode::NOT_FOUND,
                "not_found",
                "the admin socket serves GET /status and POST /stop-admission",
            ),
        }
    }

    async fn handle(self: &Arc<Self>, req: Request<Incoming>) -> Out {
        let t0 = Instant::now();
        let at_ms = now_ms();
        let path = req.uri().path().to_string();
        let Some((agent, request)) = identify(&self.secret, req.headers()) else {
            // Nothing a guest claimed is recorded: the caller is unknown.
            self.book_refused(at_ms, "", "", &path, "", 401, t0);
            return error(StatusCode::UNAUTHORIZED, "unauthorized", "missing or invalid edge tag");
        };
        let api = match path.as_str() {
            "/v1/responses" => Some(Api::Responses),
            "/v1/chat/completions" => Some(Api::Chat),
            "/v1/messages" => Some(Api::Messages),
            _ => None,
        };
        let served = |api: Api| match self.cfg.mode {
            Mode::Mock | Mode::Upstream => true,
            Mode::Openai => api != Api::Messages,
            Mode::Anthropic => api == Api::Messages,
        };
        match (req.method(), path.as_str(), api) {
            (&Method::GET, "/v1/models", _) => {
                let data: Vec<_> = self
                    .cfg
                    .models
                    .iter()
                    .map(|m| json!({"id": m, "object": "model", "owned_by": "openswarm"}))
                    .collect();
                json_response(StatusCode::OK, &json!({"object": "list", "data": data}))
            }
            // Development only: in the native profile spend and status live on the admin socket.
            (&Method::GET, "/spend", _) if self.peers.dev => {
                json_response(StatusCode::OK, &self.totals())
            }
            (&Method::POST, _, Some(api)) if served(api) => {
                self.model_call(api, req, agent, request, at_ms, t0).await
            }
            _ => error(StatusCode::NOT_FOUND, "not_found", "no such route"),
        }
    }

    async fn model_call(
        self: &Arc<Self>,
        api: Api,
        req: Request<Incoming>,
        agent: String,
        request: String,
        at_ms: i64,
        t0: Instant,
    ) -> Out {
        let route = api.path();
        let mut capture = self.capture.as_ref().and_then(|c| c.begin(&agent, &request, api));
        let refuse = |capture: &mut Option<capture::Guard>,
                      stage: RefusalStage,
                      status: StatusCode,
                      code: &str,
                      msg: &str,
                      model: &str| {
            if let Some(c) = capture {
                c.refused(stage, status.as_u16());
            }
            // The message names fields and rules, never request values, so it is safe to log.
            tracing::info!(agent = %agent, request = %request, status = status.as_u16(), code, why = msg, "refused");
            self.note_refused(&agent);
            self.book_refused(at_ms, &agent, &request, route, model, status.as_u16(), t0);
            error(status, code, msg)
        };
        let too_big = req
            .headers()
            .get(CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<u64>().ok())
            .is_some_and(|n| n > MAX_BODY as u64);
        if too_big {
            return refuse(
                &mut capture,
                RefusalStage::Body,
                StatusCode::PAYLOAD_TOO_LARGE,
                "body_too_large",
                "the body is larger than 4 MiB",
                "",
            );
        }
        // A call permit covers the buffered body through settlement; none free is a refusal, never
        // a queue.
        let Ok(permit) = self.call_permits.clone().try_acquire_owned() else {
            return refuse(
                &mut capture,
                RefusalStage::Capacity,
                StatusCode::SERVICE_UNAVAILABLE,
                "busy",
                "too many calls in flight",
                "",
            );
        };
        let headers = req.headers().clone();
        let raw = match tokio::time::timeout(
            BODY_TIMEOUT,
            Limited::new(req.into_body(), MAX_BODY).collect(),
        )
        .await
        {
            Ok(Ok(b)) => b.to_bytes(),
            Ok(Err(e)) if e.is::<http_body_util::LengthLimitError>() => {
                return refuse(
                    &mut capture,
                    RefusalStage::Body,
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "body_too_large",
                    "the body is larger than 4 MiB",
                    "",
                );
            }
            _ => {
                return refuse(
                    &mut capture,
                    RefusalStage::Body,
                    StatusCode::BAD_REQUEST,
                    "bad_body",
                    "the body could not be read",
                    "",
                )
            }
        };
        let mut r = match prepare(api, &raw, self.cfg.agent.max_output_tokens) {
            Ok(r) => r,
            Err(why) => {
                return refuse(
                    &mut capture,
                    RefusalStage::Prepare,
                    StatusCode::BAD_REQUEST,
                    "bad_request",
                    why,
                    "",
                )
            }
        };
        if !self.cfg.model_allowed(&r.model) {
            return refuse(
                &mut capture,
                RefusalStage::Model,
                StatusCode::FORBIDDEN,
                "model_not_allowed",
                "the model is not on the allowlist",
                &r.model,
            );
        }
        if let Err(why) = policy::check(api, &mut r.body) {
            return refuse(
                &mut capture,
                RefusalStage::Policy,
                StatusCode::BAD_REQUEST,
                "not_allowed",
                &why,
                &r.model,
            );
        }
        if let Some(c) = &mut capture {
            c.compare(&r.body);
        }
        let body: Bytes = serde_json::to_vec(&r.body).expect("a JSON map serializes").into();
        // The reserved input is a ceiling: every byte of the encoded body, the provider's framing,
        // and a configured ceiling per media part (or no media at all).
        let media = media_parts(api, &r.body);
        let media_tokens = match (media, self.cfg.agent.media_ceiling_tokens) {
            (0, _) => 0,
            (n, Some(ceiling)) => n.saturating_mul(ceiling),
            (_, None) => {
                return refuse(
                    &mut capture,
                    RefusalStage::Media,
                    StatusCode::BAD_REQUEST,
                    "unbounded_input",
                    "media input has no configured token ceiling (agent.media_ceiling_tokens)",
                    &r.model,
                );
            }
        };
        let est_in = (body.len() as u64)
            .saturating_add(self.cfg.agent.request_overhead_tokens)
            .saturating_add(media_tokens);
        let (head_tx, head_rx) = oneshot::channel::<Out>();
        let params = CallParams {
            at_ms,
            t0,
            agent: agent.clone(),
            request: request.clone(),
            api,
            model: r.model.clone(),
            est_in,
            max_out: r.max_out,
            tokens: est_in.saturating_add(r.max_out),
            stream: r.stream,
        };
        let gw = self.clone();
        // The call runs in a task the gateway owns: a guest hang-up cannot cancel admission,
        // forwarding or settlement. The handler only waits for the response head.
        {
            let mut tasks = self.call_tasks.lock().unwrap_or_else(|e| e.into_inner());
            while tasks.try_join_next().is_some() {}
            tasks.spawn(async move {
                gw.call_task(params, headers, body, r.body, head_tx, permit, capture).await
            });
        }
        match head_rx.await {
            Ok(out) => out,
            Err(_) => error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal",
                "the call ended without a reply",
            ),
        }
    }

    // The optional capture guard must travel with the owned call task and its cancellation;
    // retaining the existing transport/admission arguments keeps their ownership explicit.
    #[allow(clippy::too_many_arguments)]
    async fn call_task(
        self: Arc<Self>,
        p: CallParams,
        guest: HeaderMap,
        body: Bytes,
        parsed: Map<String, Value>,
        head: oneshot::Sender<Out>,
        permit: OwnedSemaphorePermit,
        mut capture: Option<capture::Guard>,
    ) {
        let _permit = permit;
        self.in_flight.fetch_add(1, Ordering::SeqCst);
        let _count = InFlight(&self.in_flight);
        let mock = self.cfg.mode == Mode::Mock;
        let mock_reply = mock.then(|| {
            let turn = mock::turn(&self.cfg.script, p.api, &parsed);
            mock::render(&self.cfg.script, p.api, p.stream, &p.model, &p.request, body.len(), &turn)
        });
        let req = AdmitRequest {
            agent: p.agent.clone(),
            request: p.request.clone(),
            route: p.api.path().into(),
            model: p.model.clone(),
            tokens: p.tokens,
            est_in: p.est_in,
            max_out: p.max_out,
            mock: mock_reply.as_ref().map(|r| (r.usage.input, r.usage.output)),
        };
        let admitted = match self.ledger.admit(req).await {
            Ok(a) => a,
            Err(AdmitError::Refused(why)) => {
                if let Some(c) = &mut capture {
                    c.refused(RefusalStage::Admission, 429);
                }
                self.note_refused(&p.agent);
                self.book_refused(p.at_ms, &p.agent, &p.request, p.api.path(), &p.model, 429, p.t0);
                send_head(
                    head,
                    error(
                        StatusCode::TOO_MANY_REQUESTS,
                        why.code(),
                        "refused by the gateway's limits",
                    ),
                );
                return;
            }
            Err(AdmitError::Ledger(e)) => {
                tracing::warn!(agent = %p.agent, request = %p.request, error = %e, "admission refused by the ledger");
                let status =
                    StatusCode::from_u16(e.status()).unwrap_or(StatusCode::SERVICE_UNAVAILABLE);
                if let Some(c) = &mut capture {
                    c.refused(RefusalStage::Admission, status.as_u16());
                }
                self.note_refused(&p.agent);
                self.book_refused(
                    p.at_ms,
                    &p.agent,
                    &p.request,
                    p.api.path(),
                    &p.model,
                    status.as_u16(),
                    p.t0,
                );
                send_head(head, error(status, e.code(), &e.to_string()));
                return;
            }
        };
        if let Some(c) = &mut capture {
            c.admitted(admitted.call);
        }
        if let Some(reply) = mock_reply {
            if let Some(c) = &mut capture {
                c.ended(CaptureOutcome::Mock, 200);
                c.settled(true);
            }
            // Reserved and settled in one durable batch; the ledger wrote the report line.
            self.log_call(&p, admitted.call, Outcome::Mock, reply.usage, 200, None);
            let recorded = self.ledger.records_bodies().then(|| {
                let mut tee = Tee::new();
                tee.feed(&reply.body);
                Reply { tee, sse: reply.content_type.starts_with("text/event-stream") }
            });
            let mut resp = Response::new(full(reply.body));
            resp.headers_mut().insert(CONTENT_TYPE, HeaderValue::from_static(reply.content_type));
            send_head(head, resp);
            // After the guest has its reply: the record never delays it.
            if let Some(r) = recorded {
                self.record_body(&p, admitted.call, admitted.at_ms, &body, Some(&r), 200).await;
            }
            return;
        }
        // Reserved and dispatched durably; the upstream request is not sent yet. A mock call never
        // gets here.
        self.log_dispatched(&p, &admitted);
        let call = CallGuard {
            ledger: self.ledger.clone(),
            call: admitted.call,
            at_ms: admitted.at_ms,
            est_in: p.est_in,
            max_out: p.max_out,
            t0: p.t0,
            settled: false,
        };
        if self.abort_after_admit.swap(false, Ordering::SeqCst) {
            tracing::warn!(call = call.call, "test hook: dropping the call unsettled");
            send_head(head, error(StatusCode::INTERNAL_SERVER_ERROR, "internal", "test hook"));
            return;
        }
        self.forward(p, call, &guest, body, head, capture).await;
    }

    async fn forward(
        self: &Arc<Self>,
        p: CallParams,
        mut call: CallGuard,
        guest: &HeaderMap,
        body: Bytes,
        head: oneshot::Sender<Out>,
        mut capture: Option<capture::Guard>,
    ) {
        let uri = format!("{}{}", self.cfg.upstream, p.api.path());
        // The record keeps the exact bytes sent (a reference-counted handle, not a copy); the key
        // is only a header.
        let sent = body.clone();
        let mut req = Request::post(uri)
            .header(CONTENT_TYPE, "application/json")
            .header(ACCEPT, if p.stream { "text/event-stream" } else { "application/json" })
            .body(Full::new(body))
            .expect("a valid request");
        let h = req.headers_mut();
        if let Some(key) = &self.cfg.key {
            let (name, value) = match self.cfg.mode {
                Mode::Anthropic => (HeaderName::from_static("x-api-key"), key.expose().to_string()),
                _ => (AUTHORIZATION, format!("Bearer {}", key.expose())),
            };
            if let Ok(mut v) = HeaderValue::from_str(&value) {
                v.set_sensitive(true);
                h.insert(name, v);
            }
        }
        if p.api == Api::Messages {
            // The only guest headers that pass: Anthropic's version and beta flags, when they are
            // plain tokens.
            let version = guest.get("anthropic-version").filter(|v| plain(v)).cloned();
            h.insert(
                "anthropic-version",
                version.unwrap_or(HeaderValue::from_static("2023-06-01")),
            );
            if let Some(b) = guest.get("anthropic-beta").filter(|v| plain(v) && betas_allowed(v)) {
                h.insert("anthropic-beta", b.clone());
            }
        }
        let timeout = Duration::from_secs_f64(self.cfg.timeout_s);
        let hard = tokio::time::Instant::now() + timeout;
        // From here the dispatch is durable: no outcome is free, a connect error included.
        let resp = match tokio::time::timeout_at(hard, self.client.request(req)).await {
            Err(_) => {
                if let Some(c) = &mut capture {
                    c.ended(CaptureOutcome::HeadTimeout, 504);
                }
                let settled = self.settle(&p, &mut call, 504, None, None).await;
                if let Some(c) = &mut capture {
                    c.settled(settled);
                }
                send_head(
                    head,
                    error(
                        StatusCode::GATEWAY_TIMEOUT,
                        "upstream_timeout",
                        "the upstream did not answer in time",
                    ),
                );
                self.record_settled(settled, &p, &call, 504, &sent, None).await;
                return;
            }
            Ok(Err(e)) => {
                if let Some(c) = &mut capture {
                    c.ended(
                        if e.is_connect() {
                            CaptureOutcome::ConnectFailure
                        } else {
                            CaptureOutcome::HeadFailure
                        },
                        502,
                    );
                }
                let (code, msg) = if e.is_connect() {
                    tracing::warn!(error = %e, "upstream connect failed (usage unknown: the dispatch is durable)");
                    ("upstream_unreachable", "the upstream could not be reached")
                } else {
                    tracing::warn!(error = %e, "upstream request failed");
                    ("upstream_failed", "the upstream request failed")
                };
                let settled = self.settle(&p, &mut call, 502, None, None).await;
                if let Some(c) = &mut capture {
                    c.settled(settled);
                }
                send_head(head, error(StatusCode::BAD_GATEWAY, code, msg));
                self.record_settled(settled, &p, &call, 502, &sent, None).await;
                return;
            }
            Ok(Ok(r)) => r,
        };
        let (parts, upstream_body) = resp.into_parts();
        let status = parts.status;
        self.ledger.response(call.call, status.as_u16());
        let sse = parts
            .headers
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.starts_with("text/event-stream"));
        if let Some(c) = &mut capture {
            c.head(status.as_u16(), sse);
        }
        let mut out = Response::builder().status(status);
        for name in [
            CONTENT_TYPE,
            HeaderName::from_static("x-request-id"),
            HeaderName::from_static("request-id"),
            HeaderName::from_static("retry-after"),
        ] {
            if let Some(v) = parts.headers.get(&name) {
                out = out.header(name, v.clone());
            }
        }
        let mut scanner = Scanner::new(p.api, sse);
        if !status.is_success() {
            // Error bodies are small: read them whole, find any usage, and redact the key before
            // the guest sees it.
            let read = tokio::time::timeout_at(
                hard,
                Limited::new(upstream_body, MAX_ERROR_BODY).collect(),
            )
            .await;
            let (bytes, read_whole) = match read {
                Ok(Ok(b)) => {
                    let bytes = b.to_bytes();
                    if let Some(c) = &mut capture {
                        c.feed(&bytes);
                        c.response_end(true);
                    }
                    (bytes, true)
                }
                _ => {
                    if let Some(c) = &mut capture {
                        c.response_end(false);
                    }
                    let unreadable =
                        b"{\"error\":{\"message\":\"upstream error body unreadable\"}}";
                    (Bytes::from_static(unreadable), false)
                }
            };
            scanner.feed(&bytes);
            let ending = scanner.ending();
            // The provider's answer is a refusal or a failure. Read whole, it is an upstream
            // error (the body's type, else the status); unreadable, what it said is unknown and
            // the call keeps its reservation.
            // Streamed output before the failure keeps the reservation: it may have been billed.
            let failure = (read_whole && !ending.output)
                .then(|| ending.failure.unwrap_or_else(|| format!("http_{}", status.as_u16())));
            let usage = ending.usage;
            let reply = self.ledger.records_bodies().then(|| {
                let mut tee = Tee::new();
                tee.feed(&bytes);
                Reply { tee, sse }
            });
            let settled = self.settle(&p, &mut call, status.as_u16(), usage, failure).await;
            if let Some(c) = &mut capture {
                c.settled(settled);
            }
            let bytes = match &self.cfg.key {
                Some(k) => redact(bytes, k.expose()),
                None => bytes,
            };
            send_head(head, out.body(full(bytes)).expect("valid response"));
            self.record_settled(settled, &p, &call, status.as_u16(), &sent, reply.as_ref()).await;
            return;
        }
        let (tx, rx) = mpsc::channel(32);
        let drain = Duration::from_secs_f64(self.cfg.drain_s);
        send_head(head, out.body(BoxBody::new(ChanBody(rx))).expect("valid response"));
        let mut tee = self.ledger.records_bodies().then(Tee::new);
        let complete =
            pump(upstream_body, tx, &mut scanner, tee.as_mut(), hard, drain, capture.as_mut())
                .await;
        if let Some(c) = &mut capture {
            c.response_end(complete);
        }
        let reply = tee.map(|tee| Reply { tee, sse });
        // A success status: only a stream's own failure event (`response.failed`, `error`) before
        // any output makes it an upstream error. A stream cut short without one, or one that
        // forwarded output first (possibly billed), keeps its reservation.
        let ending = scanner.ending();
        let failure = if sse && !ending.output { ending.failure } else { None };
        let settled = self.settle(&p, &mut call, status.as_u16(), ending.usage, failure).await;
        if let Some(c) = &mut capture {
            c.settled(settled);
        }
        self.record_settled(settled, &p, &call, status.as_u16(), &sent, reply.as_ref()).await;
    }

    /// Settle the call durably: at its usage when known and not zero; else, when the provider
    /// answered with a failure (`failure`, its error type), as an upstream error at zero tokens,
    /// the reservation released; else at its reservation (which blocks the run). Whether the
    /// settle was journaled: only then does the call get its bodies line
    /// ([`Gateway::record_settled`]).
    async fn settle(
        &self,
        p: &CallParams,
        call: &mut CallGuard,
        status: u16,
        usage: Option<Usage>,
        failure: Option<String>,
    ) -> bool {
        let (outcome, usage, error) = match (usage, failure) {
            (Some(u), _) if u.input > 0 || u.output > 0 => (Outcome::Usage, u, None),
            (_, Some(e)) => (Outcome::UpstreamError, Usage::default(), Some(self.safe_error(e))),
            _ => (
                Outcome::Reservation,
                Usage { input: p.est_in, output: p.max_out, cached: 0 },
                None,
            ),
        };
        let req = SettleRequest {
            call: call.call,
            outcome,
            input: usage.input,
            output: usage.output,
            cached: usage.cached,
            status,
            ms: p.t0.elapsed().as_millis() as u64,
            error: error.clone(),
        };
        match self.ledger.settle(req).await {
            Ok(()) => {
                call.settled = true;
                self.log_call(p, call.call, outcome, usage, status, error);
                true
            }
            Err(e) => {
                // The call stays open on disk; the next owner marks it uncertain. The guard must
                // not retry.
                call.settled = true;
                tracing::error!(call = call.call, error = %e, "settlement not journaled");
                false
            }
        }
    }

    /// An upstream error type as the record keeps it: already a short token
    /// ([`crate::usage::error_type`] or `http_<status>`), and never one that carries the key.
    fn safe_error(&self, e: String) -> String {
        let leaks = self.cfg.key.as_ref().is_some_and(|k| e.contains(k.expose()));
        if leaks || !crate::journal::valid_error_type(&e) {
            "unnamed".into()
        } else {
            e
        }
    }

    /// The bodies line of a call that `settle` journaled, after the guest has its reply (`reply`
    /// `None`: no body came back).
    async fn record_settled(
        &self,
        settled: bool,
        p: &CallParams,
        call: &CallGuard,
        status: u16,
        sent: &[u8],
        reply: Option<&Reply>,
    ) {
        if settled {
            self.record_body(p, call.call, call.at_ms, sent, reply, status).await;
        }
    }

    /// One `bodies.jsonl` line for a settled call, encoded (and the key redacted) here, written by
    /// the ledger's bodies writer. A problem there stops recording bodies, never the call or
    /// the ledger.
    async fn record_body(
        &self,
        p: &CallParams,
        call: u64,
        at_ms: i64,
        sent: &[u8],
        reply: Option<&Reply>,
        status: u16,
    ) {
        if !self.ledger.records_bodies() {
            return;
        }
        let entry = bodies::Entry {
            call,
            request: &p.request,
            agent: &p.agent,
            model: &p.model,
            route: p.api.path(),
            t: at_ms,
            request_body: sent,
            reply,
            status,
        };
        let line = entry.encode(self.cfg.key.as_ref().map(|k| k.expose()));
        self.ledger.record_body(line).await;
    }

    fn note_refused(&self, agent: &str) {
        if !agent.is_empty() {
            *self
                .refused
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .entry(agent.to_string())
                .or_default() += 1;
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn book_refused(
        &self,
        at_ms: i64,
        agent: &str,
        request: &str,
        route: &str,
        model: &str,
        status: u16,
        t0: Instant,
    ) {
        let s = Spend {
            at_ms,
            agent: agent.into(),
            request: request.into(),
            route: route.into(),
            model: model.into(),
            status,
            input_tokens: 0,
            output_tokens: 0,
            cached_tokens: 0,
            basis: "refused".into(),
            ms: t0.elapsed().as_millis() as u64,
            call: None,
            ns: openswarm_proto::agent_namespace(agent).map(str::to_string),
            error: None,
        };
        tracing::info!(agent = %s.agent, request = %s.request, route = %s.route, model = %s.model, status = s.status,
            basis = %s.basis, ms = s.ms, "call");
        self.publish_spend(&s, "refused");
        self.ledger.report(s);
    }

    /// One `public/calls.jsonl` line for a call's end (N4): the `spend.jsonl` line with its
    /// `phase`, encoded here and handed to the writer thread without waiting.
    fn publish_spend(&self, s: &Spend, phase: &str) {
        let Some(log) = &self.public else { return };
        let mut line = serde_json::to_value(s).unwrap_or(Value::Null);
        line["phase"] = json!(phase);
        let mut text = serde_json::to_vec(&line).expect("a JSON value serializes");
        text.push(b'\n');
        log.send(text);
    }

    /// One `dispatched` line for `calls.jsonl`: encoded here, handed to the writer thread without
    /// waiting. A full queue drops the line (counted); nothing here fails or delays the call.
    fn log_dispatched(&self, p: &CallParams, admitted: &Admitted) {
        let Some(log) = &self.calls else { return };
        let mut line = json!({
            // The ledger's admission time, as spend.jsonl's `at_ms` is: the two files join on `call` and `at_ms`.
            "at_ms": admitted.at_ms,
            "t": now_ms(),
            "agent": p.agent,
            "request": p.request,
            "call": admitted.call,
            "model": p.model,
            "phase": "dispatched",
            "est_in": p.est_in,
            "est_out": p.max_out,
        });
        // the agent's box as its own field, absent (never null) for an agent without one, as
        // `Spend.ns` is
        if let Some(ns) = openswarm_proto::agent_namespace(&p.agent) {
            line["ns"] = json!(ns);
        }
        let mut text = serde_json::to_vec(&line).expect("a JSON value serializes");
        text.push(b'\n');
        if let Some(public) = &self.public {
            public.send(text.clone());
        }
        log.send(text);
    }

    /// Test hook: hold the `calls.jsonl` writer thread until the returned sender is dropped, so
    /// a test reaches the flush deadline. `None` without the log.
    pub fn test_stall_calls(&self) -> Option<std::sync::mpsc::SyncSender<()>> {
        let log = self.calls.as_ref()?;
        let (hold, held) = std::sync::mpsc::sync_channel(0);
        log.tx.send(CallsMsg::Stall(held)).ok()?;
        Some(hold)
    }

    /// Test hook: wait (bounded) until every `calls.jsonl` and public line queued so far is
    /// written.
    pub fn test_flush_calls(&self) {
        for log in [&self.calls, &self.public].into_iter().flatten() {
            let (ack, done) = std::sync::mpsc::sync_channel(1);
            if log.tx.send(CallsMsg::Flush(ack)).is_ok() {
                let _ = done.recv_timeout(Duration::from_secs(10));
            }
        }
    }

    fn log_call(
        &self,
        p: &CallParams,
        call: u64,
        outcome: Outcome,
        usage: Usage,
        status: u16,
        error: Option<String>,
    ) {
        let ms = p.t0.elapsed().as_millis() as u64;
        tracing::info!(agent = %p.agent, request = %p.request, route = %p.api.path(), model = %p.model, status, call,
            basis = outcome.name(), input = usage.input, output = usage.output, ms, error = error.as_deref().unwrap_or(""), "call");
        // the settled call's projection: the spend line's fields (the journal writes the record)
        if self.public.is_some() {
            let s = Spend {
                at_ms: p.at_ms,
                agent: p.agent.clone(),
                request: p.request.clone(),
                route: p.api.path().to_string(),
                model: p.model.clone(),
                status,
                input_tokens: usage.input,
                output_tokens: usage.output,
                cached_tokens: usage.cached,
                basis: outcome.name().to_string(),
                ms,
                call: Some(call),
                ns: openswarm_proto::agent_namespace(&p.agent).map(str::to_string),
                error,
            };
            self.publish_spend(&s, "settled");
        }
    }
}

enum CallsMsg {
    Line(Vec<u8>),
    Flush(std::sync::mpsc::SyncSender<()>),
    /// Test hook: the writer waits until the sender is dropped.
    Stall(std::sync::mpsc::Receiver<()>),
}

/// The `calls.jsonl` writer: a bounded queue to one OS thread that owns the file and does the
/// blocking writes (write_all + flush, never synced), so a stalled disk never holds an executor
/// thread. The thread ends when the gateway drops the sender; lines still queued at a process death
/// are lost (the ledger still has the call).
struct CallsLog {
    tx: std::sync::mpsc::SyncSender<CallsMsg>,
    /// Lines dropped because the queue was full; the first drop is logged, the rest only counted.
    dropped: AtomicU64,
    /// Lines the writer failed to write; the first failure is logged, the rest only counted.
    failed: Arc<AtomicU64>,
}

impl CallsLog {
    fn start(mut f: File) -> std::io::Result<CallsLog> {
        let (tx, rx) = std::sync::mpsc::sync_channel::<CallsMsg>(CALLS_QUEUE);
        let failed = Arc::new(AtomicU64::new(0));
        let failures = failed.clone();
        std::thread::Builder::new().name("calls-jsonl".into()).spawn(move || {
            for m in rx {
                match m {
                    CallsMsg::Line(text) => {
                        if let Err(e) = f.write_all(&text).and_then(|_| f.flush())
                            && failures.fetch_add(1, Ordering::SeqCst) == 0
                        {
                            tracing::warn!(error = %e, "calls.jsonl line not written; later failures are only counted");
                        }
                    }
                    CallsMsg::Flush(ack) => {
                        let _ = ack.send(());
                    }
                    CallsMsg::Stall(held) => {
                        let _ = held.recv();
                    }
                }
            }
        })?;
        Ok(CallsLog { tx, dropped: AtomicU64::new(0), failed })
    }

    fn send(&self, text: Vec<u8>) {
        if self.tx.try_send(CallsMsg::Line(text)).is_err() &&
            self.dropped.fetch_add(1, Ordering::SeqCst) == 0
        {
            tracing::warn!("calls.jsonl queue full or closed: dispatched lines dropped; later drops are only counted");
        }
    }
}

/// Open `calls.jsonl` in the run directory (already checked by the ledger): append-only, created
/// `0600`, never followed, a regular file with one link owned by the gateway.
fn open_calls(dir: &Path) -> Result<File, String> {
    let me = crate::sys::euid();
    let dirfd =
        safeopen::walk(dir, DirRule { owner: FileOwner::RootOrUid(me), allow_sticky: true })
            .map_err(|u| u.why)?;
    let f = safeopen::open_in(
        &dirfd,
        OsStr::new(CALLS),
        libc::O_WRONLY | libc::O_APPEND | libc::O_CREAT,
        0o600,
    )
    .map_err(|e| e.to_string())?;
    let rule = FileRule {
        owner: FileOwner::Uid(me),
        gid: None,
        exact_mode: None,
        no_group_other: false,
        max_size: u64::MAX,
    };
    safeopen::check_file(&f, &dir.join(CALLS), rule).map_err(|u| u.why)?;
    Ok(f)
}

/// Open one of the native host's pre-created public files (`public/calls.jsonl`,
/// `public/bodies.jsonl`) for append: a regular file owned by this uid with one link, never
/// followed, never created here (the set of public files is fixed by registration).
pub(crate) fn open_public(path: &Path) -> Result<File, String> {
    open_public_with(path, libc::O_WRONLY | libc::O_APPEND)
}

/// [`open_public`] with the access `flags` (`O_RDWR | O_APPEND` for the bodies copy, which is
/// compared against the private file at open).
pub(crate) fn open_public_with(path: &Path, flags: libc::c_int) -> Result<File, String> {
    let me = crate::sys::euid();
    let dir = path.parent().ok_or_else(|| "no parent directory".to_string())?;
    let name = path.file_name().ok_or_else(|| "no file name".to_string())?;
    let dirfd =
        safeopen::walk(dir, DirRule { owner: FileOwner::RootOrUid(me), allow_sticky: true })
            .map_err(|u| u.why)?;
    let f = safeopen::open_in(&dirfd, name, flags, 0).map_err(|e| e.to_string())?;
    let rule = FileRule {
        owner: FileOwner::Uid(me),
        gid: None,
        exact_mode: None,
        no_group_other: false,
        max_size: u64::MAX,
    };
    safeopen::check_file(&f, path, rule).map_err(|u| u.why)?;
    Ok(f)
}

fn send_head(head: oneshot::Sender<Out>, out: Out) {
    if head.send(out).is_err() {
        tracing::debug!("the guest left before the response head; the call still settles");
    }
}

struct InFlight<'a>(&'a AtomicU64);

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// What a call needs after admission.
struct CallParams {
    at_ms: i64,
    t0: Instant,
    agent: String,
    request: String,
    api: Api,
    model: String,
    est_in: u64,
    max_out: u64,
    tokens: u64,
    stream: bool,
}

/// An admitted call. Dropped unsettled, it settles itself at its reservation through the ledger's
/// backstop.
struct CallGuard {
    ledger: Ledger,
    call: u64,
    /// The admission time, the bodies line's `t`.
    at_ms: i64,
    est_in: u64,
    max_out: u64,
    t0: Instant,
    settled: bool,
}

impl Drop for CallGuard {
    fn drop(&mut self) {
        if !self.settled {
            self.ledger.settle_backstop(SettleRequest {
                call: self.call,
                outcome: Outcome::Reservation,
                input: self.est_in,
                output: self.max_out,
                cached: 0,
                status: 0,
                ms: self.t0.elapsed().as_millis() as u64,
                error: None,
            });
        }
    }
}

/// How many media parts (images, files, audio, documents) a request carries: each needs a
/// configured ceiling.
pub fn media_parts(api: Api, body: &Map<String, Value>) -> u64 {
    let kinds: &[&str] = match api {
        Api::Responses => &["input_image", "input_file", "input_audio"],
        Api::Chat => &["image_url", "input_audio", "file"],
        Api::Messages => &["image", "document"],
    };
    let items = match api {
        Api::Responses => body.get("input"),
        _ => body.get("messages"),
    };
    let mut n = 0u64;
    let mut count = |v: &Value| {
        if let Some(parts) = v.get("content").and_then(Value::as_array) {
            for p in parts {
                if p.get("type").and_then(Value::as_str).is_some_and(|t| kinds.contains(&t)) {
                    n += 1;
                }
            }
        }
    };
    if let Some(Value::Array(items)) = items {
        for item in items {
            count(item);
        }
    }
    if api == Api::Messages &&
        let Some(Value::Array(parts)) = body.get("system")
    {
        for p in parts {
            if p.get("type").and_then(Value::as_str).is_some_and(|t| kinds.contains(&t)) {
                n += 1;
            }
        }
    }
    n
}

/// Copy the upstream's body to the guest as it arrives, scanning it for usage (and teeing its first
/// bytes into `tee`, when bodies are recorded). When the guest hangs up, keep reading
/// (for at most `drain`) so the usage still arrives. A stream that broke may still have carried its
/// final usage before it broke; the scanner knows.
async fn pump(
    mut body: Incoming,
    tx: mpsc::Sender<Result<Bytes, BoxError>>,
    scanner: &mut Scanner,
    mut tee: Option<&mut Tee>,
    hard: tokio::time::Instant,
    drain: Duration,
    mut capture: Option<&mut capture::Guard>,
) -> bool {
    let mut deadline = hard;
    let mut gone = false;
    let mut broken = false;
    loop {
        tokio::select! {
            biased;
            _ = tx.closed(), if !gone => {
                gone = true;
                deadline = deadline.min(tokio::time::Instant::now() + drain);
            }
            frame = tokio::time::timeout_at(deadline, body.frame()) => match frame {
                Err(_) | Ok(Some(Err(_))) => {
                    broken = true;
                    break;
                }
                Ok(None) => break,
                Ok(Some(Ok(frame))) => {
                    let Ok(data) = frame.into_data() else { continue };
                    scanner.feed(&data);
                    if let Some(c) = capture.as_deref_mut() { c.feed(&data); }
                    // A bounded copy as the bytes pass; the guest's send below never waits on it.
                    if let Some(t) = tee.as_deref_mut() {
                        t.feed(&data);
                    }
                    if !gone {
                        match tokio::time::timeout_at(deadline, tx.send(Ok(data))).await {
                            Ok(Ok(())) => {}
                            _ => {
                                gone = true;
                                deadline = deadline.min(tokio::time::Instant::now() + drain);
                            }
                        }
                    }
                }
            }
        }
    }
    if broken && !gone {
        // Abort the guest's response so it sees a broken stream, not a clean end.
        let _ = tx.try_send(Err("upstream stream broke".into()));
    }
    !broken
}

/// A response body fed by the pump.
struct ChanBody(mpsc::Receiver<Result<Bytes, BoxError>>);

impl Body for ChanBody {
    type Data = Bytes;
    type Error = BoxError;
    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, BoxError>>> {
        self.0.poll_recv(cx).map(|o| o.map(|r| r.map(Frame::data)))
    }
}

fn full(b: Bytes) -> BoxBody<Bytes, BoxError> {
    BoxBody::new(Full::new(b).map_err(|never: Infallible| match never {}))
}

fn json_response(status: StatusCode, v: &serde_json::Value) -> Out {
    let mut r = Response::new(full(Bytes::from(v.to_string())));
    *r.status_mut() = status;
    r.headers_mut().insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    r
}

fn error(status: StatusCode, code: &str, message: &str) -> Out {
    json_response(
        status,
        &json!({"error": {"type": "openswarm_gateway", "code": code, "message": message}}),
    )
}

/// The (agent, request) a valid edge tag vouches for. Ids are short and of a plain alphabet;
/// anything else fails.
fn identify(secret: &[u8], h: &HeaderMap) -> Option<(String, String)> {
    let get = |name: &str| {
        let v = h.get(name)?.to_str().ok()?;
        (!v.is_empty() && v.len() <= MAX_ID).then_some(v)
    };
    let id_ok = |s: &str| s.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-:/".contains(&b));
    let agent = get("x-openswarm-agent").filter(|a| id_ok(a))?;
    let request = get("x-openswarm-request").filter(|r| id_ok(r))?;
    let tag = get("x-openswarm-tag").filter(|t| t.len() == 64)?;
    openswarm_proto::tag::verify(secret, agent, request, tag)
        .then(|| (agent.to_string(), request.to_string()))
}

fn plain(v: &HeaderValue) -> bool {
    v.len() <= 256 && v.as_bytes().iter().all(|b| b.is_ascii_alphanumeric() || b"-_.,".contains(b))
}

/// Anthropic beta flags that change only how a reply is produced or streamed; any other flag
/// (files, MCP, web fetch, code execution, larger contexts) drops the whole header.
const ALLOWED_BETAS: &[&str] =
    &["interleaved-thinking-", "fine-grained-tool-streaming-", "token-efficient-tools-"];

fn betas_allowed(v: &HeaderValue) -> bool {
    v.to_str()
        .is_ok_and(|s| s.split(',').all(|b| ALLOWED_BETAS.iter().any(|p| b.trim().starts_with(p))))
}

pub(crate) fn redact(b: Bytes, key: &str) -> Bytes {
    let k = key.as_bytes();
    if k.is_empty() {
        return b;
    }
    let finder = memchr::memmem::Finder::new(k);
    let mut matches = finder.find_iter(&b);
    let Some(first) = matches.next() else { return b };
    let mut out = Vec::with_capacity(b.len());
    let mut copied = 0;
    // Match the existing left-to-right, non-overlapping byte replacement, including
    // invalid UTF-8. Unmatched spans are copied whole; replacement text is never rescanned.
    for at in std::iter::once(first).chain(matches) {
        out.extend_from_slice(&b[copied..at]);
        out.extend_from_slice(b"[redacted]");
        copied = at + k.len();
    }
    out.extend_from_slice(&b[copied..]);
    out.into()
}

/// Bind a private socket: a stale socket at the path is replaced, anything else there is an error.
/// Mode 0600.
pub fn bind(path: &Path) -> anyhow::Result<UnixListener> {
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        if !meta.file_type().is_socket() {
            bail!("{} exists and is not a socket", path.display());
        }
        std::fs::remove_file(path).context("remove stale socket")?;
    }
    let l = UnixListener::bind(path).with_context(|| format!("bind {}", path.display()))?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
        .context("chmod socket")?;
    Ok(l)
}

/// Read the edge secret under the development policy (`openswarm_proto::tag::read_secret`'s
/// contract: ≥ 16 bytes).
pub fn read_secret(path: &Path) -> anyhow::Result<Vec<u8>> {
    crate::secrets::read_secret(path, crate::secrets::SecretsPolicy::Dev, 4096, 16)
        .map_err(anyhow::Error::msg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redact_replaces_every_occurrence() {
        assert_eq!(
            redact(Bytes::from_static(b"a KEY b KEY"), "KEY"),
            Bytes::from_static(b"a [redacted] b [redacted]")
        );
        assert_eq!(redact(Bytes::from_static(b"clean"), "KEY"), Bytes::from_static(b"clean"));
    }

    // Pinned scalar behavior from main 60b3f13, retained as an independent byte oracle.
    fn scalar_redact(b: Bytes, key: &str) -> Bytes {
        let k = key.as_bytes();
        if k.is_empty() || !b.windows(k.len()).any(|w| w == k) {
            return b;
        }
        let mut out = Vec::with_capacity(b.len());
        let mut i = 0;
        while i < b.len() {
            if b[i..].starts_with(k) {
                out.extend_from_slice(b"[redacted]");
                i += k.len();
            } else {
                out.push(b[i]);
                i += 1;
            }
        }
        out.into()
    }

    #[test]
    fn byte_search_preserves_scalar_redaction() {
        for key in ["", "a", "aa", "aba", "[redacted]", "redacted", "é", "😀", "longer-than-body"]
        {
            for payload in [
                b"".as_slice(),
                b"ababa",
                b"aaaaaa",
                b"[redacted][redacted]",
                b"\xff\x00a\xfe",
                "éé😀é".as_bytes(),
            ] {
                let input = Bytes::copy_from_slice(payload);
                assert_eq!(redact(input.clone(), key), scalar_redact(input, key));
            }
        }
        // Fixed seeds cover binary payloads, misses, adjacent matches and overlapping prefixes.
        for seed in 1_u64..=256 {
            let mut state = seed;
            let mut next = || {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state as u8
            };
            let key: String =
                (0..1 + seed as usize % 64).map(|_| char::from(b'a' + next() % 4)).collect();
            let mut payload: Vec<u8> = (0..512).map(|_| next()).collect();
            for at in [0, 129, 129 + key.len(), 512 - key.len()] {
                payload[at..at + key.len()].copy_from_slice(key.as_bytes());
            }
            let input = Bytes::from(payload);
            assert_eq!(redact(input.clone(), &key), scalar_redact(input, &key), "seed {seed}");
        }
        let key = format!("{}b", "a".repeat(4095));
        let input = Bytes::from(format!("{}{}{}", "a".repeat(8192), key, key));
        assert_eq!(redact(input.clone(), &key), scalar_redact(input, &key));
    }

    #[test]
    fn byte_search_keeps_unmodified_storage() {
        let input = Bytes::from(vec![b'x'; 8192]);
        for key in ["", "absent"] {
            let output = redact(input.clone(), key);
            assert_eq!(output, input);
            assert_eq!(output.as_ptr(), input.as_ptr());
        }
    }

    #[test]
    #[ignore = "local search microprofile; component and native acceptance remain separate"]
    fn redact_search_profile() {
        let key = "sk-synthetic-search-profile-0123456789";
        for bytes in [4096, 262144] {
            for present in [false, true] {
                let mut payload = vec![b'x'; bytes];
                if present {
                    let at = bytes / 2;
                    payload[at..at + key.len()].copy_from_slice(key.as_bytes());
                }
                let input = Bytes::from(payload);
                assert_eq!(redact(input.clone(), key), scalar_redact(input.clone(), key));
                for (name, f) in [
                    ("scalar", scalar_redact as fn(Bytes, &str) -> Bytes),
                    ("search", redact as fn(Bytes, &str) -> Bytes),
                    ("search", redact as fn(Bytes, &str) -> Bytes),
                    ("scalar", scalar_redact as fn(Bytes, &str) -> Bytes),
                ] {
                    for _ in 0..16 {
                        std::hint::black_box(f(std::hint::black_box(input.clone()), key));
                    }
                    let started = std::time::Instant::now();
                    for _ in 0..256 {
                        std::hint::black_box(f(std::hint::black_box(input.clone()), key));
                    }
                    println!(
                        "{}",
                        serde_json::json!({"method":name,"bytes":bytes,"present":present,"iterations":256,"ns":started.elapsed().as_nanos()})
                    );
                }
            }
        }
    }

    #[test]
    fn identify_checks_tag_and_alphabet() {
        let mut h = HeaderMap::new();
        let tag = openswarm_proto::tag::sign(b"s", "local/agent-1", "r-1");
        h.insert("x-openswarm-agent", HeaderValue::from_static("local/agent-1"));
        h.insert("x-openswarm-request", HeaderValue::from_static("r-1"));
        h.insert("x-openswarm-tag", HeaderValue::from_str(&tag).unwrap());
        assert_eq!(identify(b"s", &h), Some(("local/agent-1".into(), "r-1".into())));
        assert_eq!(identify(b"t", &h), None);
        h.insert("x-openswarm-agent", HeaderValue::from_static("local/agent 1"));
        assert_eq!(identify(b"s", &h), None);
    }

    #[test]
    fn media_parts_are_counted_per_format() {
        let body = |v: Value| v.as_object().unwrap().clone();
        let r = body(
            json!({"input": [{"role": "user", "content": [{"type": "input_text", "text": "x"},
            {"type": "input_image", "image_url": "data:image/png;base64,AA"}]}]}),
        );
        assert_eq!(media_parts(Api::Responses, &r), 1);
        let c = body(
            json!({"messages": [{"role": "user", "content": [{"type": "image_url", "image_url": {"url": "data:x"}},
            {"type": "file", "file": {}}]}]}),
        );
        assert_eq!(media_parts(Api::Chat, &c), 2);
        let m = body(
            json!({"system": [{"type": "document", "source": {}}], "messages": [{"role": "user", "content": "hi"}]}),
        );
        assert_eq!(media_parts(Api::Messages, &m), 1);
        assert_eq!(media_parts(Api::Responses, &body(json!({"input": "plain"}))), 0);
    }
}
