//! The routes (SPEC §3). The files a handler opens, and no others:
//!
//! - the runs directory's `host.json` (`/v1/host`), and its run directories' names;
//! - for `/v1/host`'s `archiveIdle` ([`archive_idle`]), each run's `archive/push.json`,
//!   `live/coverage.json` and a development run's `plan.json`;
//! - under `<runs>/<rid>/live/`, what the collector wrote: `row.json`, `cursor.json`,
//!   `stream.jsonl`, `snapshot.json`, `calls/<call>.json` and `calls/stopped.json`
//!   (`/calls/{call}`, [`calls`]), `state/snapshots.jsonl` and `state/state.jsonl` (`/state`,
//!   [`state`](crate::state)), `perf/samples.jsonl` and `perf/summary.json` (`/v1/perf/*`,
//!   [`perf`]);
//! - for a sealed run's bundle only, `<runs>/<rid>/manifest.json` (its record digest table) and
//!   `<runs>/<rid>/bodies.jsonl` when the manifest lists it (the bundle member
//!   `records/bodies.jsonl`, copied only when its bytes match the manifest's digest).

use std::{
    collections::{HashMap, VecDeque},
    fs::File,
    io::{self, Read as _},
    net::{IpAddr, SocketAddr},
    path::PathBuf,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex, MutexGuard,
    },
    time::{Duration, Instant, SystemTime},
};

use bytes::Bytes;
use http_body::Body as _;
use http_body_util::{BodyExt as _, Empty};
use hyper::{
    header::{
        HeaderValue, ACCEPT_RANGES, ALLOW, CONTENT_LENGTH, CONTENT_RANGE, ETAG, HOST,
        IF_NONE_MATCH, RANGE,
    },
    Method, Request, Response,
};
use openswarm_collector::{
    bundle as archive,
    collector::{COVERAGE, LIVE_DIR, ROW, SNAPSHOT},
    world_state::Missing,
};
use serde_json::{json, Map, Value};
use tokio::sync::watch;

use crate::{
    bundle::{self, BundleError, Tar},
    calls::{self, Found},
    files::{self, Version},
    http::{self, bytes_out, cache, json_out, problem, Out, Refusal},
    log::{kind_of, Log, LogError},
    perf, sse,
    state::{self as world_state, Found as StateFound},
    stream,
};

/// Bytes of an archived bundle streamed per push, and the most queued before the reader waits.
const BUNDLE_CHUNK: usize = 256 << 10;
const BUNDLE_QUEUE_MAX: usize = 4 << 20;

/// The events schema (SPEC §4).
pub const EVENTS_SCHEMA: &str = "openswarm.events/1";
/// The schema of `GET /v1/runs/{rid}/state` answers (orchestrator decision 6, shared with AR-16).
pub const STATE_SCHEMA: &str = "openswarm.state/1";
/// The most events one `/events` page carries.
pub const PAGE: u64 = 5_000;
/// The most connections served at once; more are closed at accept.
pub const MAX_CONNECTIONS: usize = 256;
const LAG_WINDOW: Duration = Duration::from_secs(60);
const LAG_SAMPLES: usize = 8_192;

/// The provider's settings.
#[derive(Clone, Debug)]
pub struct Config {
    /// The runs directory: one directory per run, each with the collector's `live/`.
    pub runs: PathBuf,
    /// How often a stream looks for new events; also its batch window (SPEC §4: 50 ms).
    pub poll: Duration,
    /// How often a watch re-reads the rows.
    pub watch_poll: Duration,
    /// The keep-alive comment's period.
    pub heartbeat: Duration,
    /// A stream client's queue, in events, before it gets a `gap`.
    pub queue_events: usize,
    /// A watch client's queue, in messages: while this many are not yet taken, changes are not
    /// queued and coalesce into the next row sent.
    pub watch_queue: usize,
    /// The `Host` values accepted (lower case, with the port), or `None` to accept any (a unix
    /// socket, which no browser can reach).
    pub allowed_hosts: Option<Vec<String>>,
}

impl Config {
    /// The SPEC's defaults for `runs`, accepting any `Host` until [`Config::bound_to`].
    pub fn new(runs: PathBuf) -> Config {
        Config {
            runs,
            poll: Duration::from_millis(50),
            watch_poll: Duration::from_millis(250),
            heartbeat: Duration::from_secs(15),
            queue_events: 4_096,
            watch_queue: 256,
            allowed_hosts: None,
        }
    }

    /// Accept only `Host` headers naming `addr` (and `localhost` on its port), against DNS
    /// rebinding (SPEC §7).
    pub fn bound_to(mut self, addr: SocketAddr) -> Config {
        let port = addr.port();
        let ip = match addr.ip() {
            IpAddr::V4(v4) => v4.to_string(),
            IpAddr::V6(v6) => format!("[{v6}]"),
        };
        self.allowed_hosts = Some(vec![format!("{ip}:{port}"), format!("localhost:{port}")]);
        self
    }
}

/// The provider: shared by every connection.
pub struct Provider {
    pub(crate) cfg: Config,
    started: Instant,
    logs: Mutex<HashMap<String, Arc<Mutex<Log>>>>,
    rows: Mutex<HashMap<String, (Version, Value)>>,
    pub(crate) watchers: AtomicUsize,
    lag: Mutex<VecDeque<(Instant, u64)>>,
    /// The last bundle built: `(rid, rev, bytes)`.
    bundle: Mutex<Option<(String, Value, Arc<Bytes>)>>,
    /// The sha256 of each run's archived bundle file, by directory: `(len, mtime, digest)`,
    /// recomputed when the file changes.
    bundle_files: Mutex<HashMap<String, (u64, SystemTime, String)>>,
    /// One lock per rid: concurrent requests for one bundle build it once.
    bundle_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// One bundle is built at a time, host-wide.
    bundle_permit: tokio::sync::Semaphore,
    /// Every run's performance samples, from its `live/perf/` (`/v1/perf/*`).
    pub(crate) perf: Mutex<perf::Cache>,
    /// One performance query at a time, host-wide.
    pub(crate) perf_permit: Arc<tokio::sync::Semaphore>,
    /// Bundles built, for tests.
    pub(crate) bundle_builds: AtomicUsize,
    pub(crate) shutdown: watch::Sender<bool>,
    /// A test hook a stream task runs between reading the row and refreshing the log.
    #[cfg(test)]
    pub(crate) between: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

/// Lock, recovering from a poisoned lock: every guarded value is a cache that stays valid.
pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Run blocking file work off the async workers.
pub(crate) async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> T + Send + 'static,
) -> Result<T, Refusal> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|_| Refusal::new(500, "internal", "a file read was cancelled"))
}

/// A run as one request sees it.
pub(crate) struct View {
    /// The run directory's name under `runs`: every path the view reads goes through it.
    pub dir: String,
    /// The run's rid, as its row states it (the directory's name when the row names none).
    pub rid: String,
    pub row: Value,
    pub head: u64,
    pub sealed: bool,
}

/// Whether a row's state is final (`sealed` or `failed`): a final row never changes again.
pub fn is_final(row: &Value) -> bool {
    matches!(row["state"].as_str(), Some("sealed" | "failed"))
}

fn log_error(e: LogError) -> Refusal {
    match e {
        LogError::Io(e) => Refusal::new(500, "unreadable", format!("the built log: {}", e.kind())),
        LogError::Corrupt(why) => Refusal::new(500, "corrupt", why),
    }
}

impl Provider {
    /// A provider for `cfg`.
    pub fn new(cfg: Config) -> Arc<Provider> {
        Arc::new(Provider {
            cfg,
            started: Instant::now(),
            logs: Mutex::default(),
            rows: Mutex::default(),
            watchers: AtomicUsize::new(0),
            lag: Mutex::default(),
            bundle: Mutex::default(),
            bundle_files: Mutex::default(),
            bundle_locks: Mutex::default(),
            bundle_permit: tokio::sync::Semaphore::new(1),
            bundle_builds: AtomicUsize::new(0),
            perf: Mutex::default(),
            perf_permit: Arc::new(tokio::sync::Semaphore::new(1)),
            shutdown: watch::channel(false).0,
            #[cfg(test)]
            between: Mutex::default(),
        })
    }

    /// End every open stream and watch.
    pub fn stop(&self) {
        self.shutdown.send_replace(true);
    }

    /// The index of `rid`'s log (shared by every request for that run).
    pub(crate) fn log(&self, rid: &str) -> Arc<Mutex<Log>> {
        lock(&self.logs)
            .entry(rid.to_string())
            .or_insert_with(|| Arc::new(Mutex::new(Log::new(&self.cfg.runs, rid))))
            .clone()
    }

    /// `rid`'s row, re-read only when `row.json` was replaced.
    pub(crate) fn row(&self, rid: &str) -> io::Result<Option<Value>> {
        let rel = [rid, LIVE_DIR, ROW];
        let Some(ver) = files::stat_version(&self.cfg.runs, &rel)? else {
            lock(&self.rows).remove(rid);
            return Ok(None);
        };
        if let Some((v, row)) = lock(&self.rows).get(rid) &&
            *v == ver
        {
            return Ok(Some(row.clone()));
        }
        let Some((row, ver)) = files::read_json::<Value>(&self.cfg.runs, &rel)? else {
            return Ok(None);
        };
        lock(&self.rows).insert(rid.to_string(), (ver, row.clone()));
        Ok(Some(row))
    }

    /// Every run's row, by rid.
    pub(crate) fn rows(&self) -> Vec<(String, Value)> {
        let Ok(rids) = files::list_runs(&self.cfg.runs) else { return Vec::new() };
        rids.into_iter().filter_map(|rid| Some((rid.clone(), self.row(&rid).ok()??))).collect()
    }

    /// The run directory that answers for `rid`: the directory named `rid` when there is one
    /// (a run collected before rids were minted, whose rid is its name, or a reader naming the
    /// directory); else the one directory whose row carries that rid (a ULID the orchestrator
    /// minted, or `imp-<digest>` for an imported run). A sibling whose row cannot be read is
    /// skipped here, never a reason to refuse another run; the resolved directory's own row is
    /// read again by [`Provider::view`], which reports it. Two directories carrying the same rid
    /// are a 409: neither is chosen silently.
    pub(crate) fn dir_of(&self, rid: &str) -> Result<Option<String>, Refusal> {
        if !files::valid_rid(rid) {
            return Ok(None);
        }
        let dirs = files::list_runs(&self.cfg.runs).map_err(|e| {
            Refusal::new(500, "unreadable", format!("the runs directory: {}", e.kind()))
        })?;
        if dirs.iter().any(|d| d == rid) {
            return Ok(Some(rid.to_string()));
        }
        let matching: Vec<&String> = dirs
            .iter()
            .filter(|d| matches!(self.row(d), Ok(Some(row)) if row["rid"].as_str() == Some(rid)))
            .collect();
        match matching.as_slice() {
            [] => Ok(None),
            [one] => Ok(Some((*one).clone())),
            many => Err(Refusal::new(
                409,
                "ambiguous-rid",
                format!(
                    "{} run directories carry rid {rid}: {}",
                    many.len(),
                    many.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", ")
                ),
            )),
        }
    }

    /// The row and the refreshed head of `rid`, or the reply that says why not.
    pub(crate) fn view(&self, rid: &str) -> Result<View, Refusal> {
        let Some(dir) = self.dir_of(rid)? else {
            return Err(Refusal::new(404, "not-found", "no such run"));
        };
        let row = match self.row(&dir) {
            Ok(Some(r)) => r,
            Ok(None) => return Err(Refusal::new(404, "not-found", "no such run")),
            Err(e) => {
                return Err(Refusal::new(500, "unreadable", format!("the run row: {}", e.kind())));
            }
        };
        let head = lock(&self.log(&dir)).refresh().map_err(log_error)?;
        let rid = row["rid"].as_str().unwrap_or(&dir).to_string();
        Ok(View { dir, rid, sealed: is_final(&row), row, head })
    }

    /// Record one delivery's lag (now − its batch's `appendedAt`, ms).
    pub(crate) fn record_lag(&self, lag_ms: u64) {
        let mut l = lock(&self.lag);
        if l.len() == LAG_SAMPLES {
            l.pop_front();
        }
        l.push_back((Instant::now(), lag_ms));
    }

    /// The p50 and p95 of the lags recorded in the last minute; `None` when there were none.
    fn lag_quantiles(&self) -> Option<(u64, u64)> {
        let mut l = lock(&self.lag);
        while l.front().is_some_and(|(at, _)| at.elapsed() > LAG_WINDOW) {
            l.pop_front();
        }
        let mut v: Vec<u64> = l.iter().map(|(_, ms)| *ms).collect();
        if v.is_empty() {
            return None;
        }
        v.sort_unstable();
        let q = |pct: usize| v[(v.len() * pct).div_ceil(100).saturating_sub(1)];
        Some((q(50), q(95)))
    }

    /// Serve one request. Only `GET` and `HEAD`; a `Host` that does not name this provider is
    /// refused first.
    pub async fn handle<B>(self: &Arc<Self>, req: Request<B>) -> Out {
        if let Some(allowed) = &self.cfg.allowed_hosts {
            let host = req.headers().get(HOST).and_then(|v| v.to_str().ok());
            if !host.is_some_and(|h| allowed.iter().any(|a| a.eq_ignore_ascii_case(h))) {
                return problem(400, "bad-host", "the Host header does not name this provider");
            }
        }
        let is_head = req.method() == Method::HEAD;
        if !is_head && req.method() != Method::GET {
            let mut r = problem(405, "method-not-allowed", "the live API is read-only");
            r.headers_mut().insert(ALLOW, HeaderValue::from_static("GET, HEAD"));
            return r;
        }
        let out = self.route(&req).await;
        if is_head {
            without_body(out)
        } else {
            out
        }
    }

    async fn route<B>(self: &Arc<Self>, req: &Request<B>) -> Out {
        let q = http::query(req.uri().query());
        let parts: Vec<&str> = req.uri().path().split('/').skip(1).collect();
        let header = |name| req.headers().get(name).and_then(|v: &HeaderValue| v.to_str().ok());
        match parts.as_slice() {
            ["v1", "host"] => self.host().await,
            ["v1", "watch"] => stream::watch(self.clone(), states(http::get(&q, "state"))),
            ["v1", "runs", rid] => self.run(rid, &q).await,
            ["v1", "runs", rid, "plan"] => self.plan(rid).await,
            ["v1", "runs", rid, "events"] => self.events(rid, &q).await,
            ["v1", "runs", rid, "stream"] => {
                let last = header("last-event-id").and_then(|v| v.trim().parse::<u64>().ok());
                let snap = matches!(http::get(&q, "snapshot"), Some("1" | "true"));
                stream::stream(self.clone(), rid.to_string(), last, snap).await
            }
            ["v1", "runs", rid, "calls", call] => self.call_body(rid, call).await,
            ["v1", "runs", rid, "state"] => self.world_state(rid, http::get(&q, "at")).await,
            ["v1", "perf", which] => perf::route(self, which, &q).await,
            ["v1", "runs", rid, "bundle"] => {
                let range = header(RANGE.as_str()).map(String::from);
                let inm = header(IF_NONE_MATCH.as_str()).map(String::from);
                self.bundle(rid, range, inm).await
            }
            _ => problem(404, "not-found", "no such route"),
        }
    }

    async fn host(self: &Arc<Self>) -> Out {
        let p = self.clone();
        let Ok((file, runs, idle)) = blocking(move || {
            let file = files::read_json::<Value>(&p.cfg.runs, &["host.json"]).ok().flatten();
            (file.map(|(v, _)| v), p.rows().len(), archive_idle(&p.cfg.runs))
        })
        .await
        else {
            return problem(500, "internal", "host.json could not be read");
        };
        let file = file.unwrap_or(Value::Null);
        let mut o = Map::new();
        for k in ["hostId", "name"] {
            if let Some(s) = file[k].as_str().filter(|s| plain(s)) {
                o.insert(k.into(), s.into());
            }
        }
        o.insert("version".into(), env!("CARGO_PKG_VERSION").into());
        o.insert("hostNow".into(), openswarm_collector::collector::now_ms().into());
        match &file["profile"] {
            Value::String(s) if plain(s) => {
                o.insert("profile".into(), s.clone().into());
            }
            Value::Object(m) => {
                let m: Map<String, Value> = m
                    .iter()
                    .filter(|(k, v)| plain(k) && (v.is_boolean() || v.as_str().is_some_and(plain)))
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect();
                o.insert("profile".into(), Value::Object(m));
            }
            _ => {}
        }
        // operator statements, passed through only in their exact shape: never inferred
        if let Some(b) = file["securityAccepted"].as_bool() {
            o.insert("securityAccepted".into(), b.into());
        }
        if let Some(a) = file["sandbox"].as_array() &&
            a.iter().all(|v| v.as_str().is_some_and(plain))
        {
            o.insert("sandbox".into(), Value::Array(a.clone()));
        }
        o.insert("liveDefault".into(), file["liveDefault"].as_bool().unwrap_or(true).into());
        o.insert("runs".into(), runs.into());
        o.insert("archiveIdle".into(), idle.into());
        let mut svc = Map::new();
        svc.insert("uptimeMs".into(), (self.started.elapsed().as_millis() as u64).into());
        svc.insert("watchers".into(), self.watchers.load(Ordering::Relaxed).into());
        // always present: null when nothing was delivered live in the last minute
        let lag = self.lag_quantiles();
        svc.insert("lagP50Ms".into(), lag.map_or(Value::Null, |l| l.0.into()));
        svc.insert("lagP95Ms".into(), lag.map_or(Value::Null, |l| l.1.into()));
        o.insert("service".into(), Value::Object(svc));
        let mut r = json_out(200, &Value::Object(o));
        r.headers_mut().insert(hyper::header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        r
    }

    async fn run(self: &Arc<Self>, rid: &str, q: &[(String, String)]) -> Out {
        let head_at = match http::get(q, "head").map(str::parse::<u64>) {
            None => None,
            Some(Ok(n)) => Some(n),
            Some(Err(_)) => return problem(400, "bad-query", "head must be a seq"),
        };
        let (p, rid) = (self.clone(), rid.to_string());
        let r = blocking(move || -> Result<Out, Refusal> {
            let v = p.view(&rid)?;
            let snapshot = if let Some(n) = head_at {
                if n == 0 || n > v.head {
                    return Err(Refusal::new(
                        400,
                        "bad-query",
                        format!("head must be between 1 and {}", v.head),
                    ));
                }
                Some(lock(&p.log(&v.dir)).snapshot_at(n).map_err(log_error)?)
            } else if v.row["live"] == false && !v.sealed {
                None
            } else if v.sealed {
                Some(sealed_snapshot(&p, &v.dir, v.head)?)
            } else {
                files::read_json::<Value>(&p.cfg.runs, &[&v.dir, LIVE_DIR, SNAPSHOT])
                    .map_err(|e| {
                        Refusal::new(500, "unreadable", format!("the snapshot: {}", e.kind()))
                    })?
                    .map(|(s, _)| s)
            };
            let mut body = v.row.clone();
            if let (Some(o), Some(s)) = (body.as_object_mut(), snapshot) {
                o.insert("snapshot".into(), s);
            }
            Ok(cache(json_out(200, &body), v.sealed))
        })
        .await;
        r.and_then(|r| r).unwrap_or_else(Refusal::out)
    }

    async fn plan(self: &Arc<Self>, rid: &str) -> Out {
        let (p, rid) = (self.clone(), rid.to_string());
        let r = blocking(move || -> Result<Out, Refusal> {
            let v = p.view(&rid)?;
            match plan_of(&p, &v.dir, v.head)? {
                Some(plan) => Ok(cache(json_out(200, &plan), v.sealed)),
                None => Err(Refusal::new(404, "no-plan", "the run has no run.plan event yet")),
            }
        })
        .await;
        r.and_then(|r| r).unwrap_or_else(Refusal::out)
    }

    async fn events(self: &Arc<Self>, rid: &str, q: &[(String, String)]) -> Out {
        let since = match http::get(q, "since").map(str::parse::<u64>) {
            None => 0,
            Some(Ok(n)) => n,
            Some(Err(_)) => return problem(400, "bad-query", "since must be a seq"),
        };
        let limit = match http::get(q, "limit").map(str::parse::<u64>) {
            None => PAGE,
            Some(Ok(n)) if n >= 1 => n.min(PAGE),
            Some(_) => return problem(400, "bad-query", "limit must be a positive count"),
        };
        let (p, rid) = (self.clone(), rid.to_string());
        let r = blocking(move || -> Result<Out, Refusal> {
            let v = p.view(&rid)?;
            let lines = lock(&p.log(&v.dir))
                .read(since.saturating_add(1), since.saturating_add(limit))
                .map_err(|e| log_error(e.into()))?;
            let first = json!({"schema": EVENTS_SCHEMA, "rid": v.rid, "head": v.head});
            let mut body = serde_json::to_vec(&first).unwrap_or_default();
            body.push(b'\n');
            body.extend_from_slice(&lines);
            let mut r = bytes_out(200, "application/x-ndjson", body.into());
            let h = r.headers_mut();
            h.insert("x-schema", HeaderValue::from_static(EVENTS_SCHEMA));
            h.insert("x-head", HeaderValue::from(v.head));
            Ok(cache(r, v.sealed))
        })
        .await;
        r.and_then(|r| r).unwrap_or_else(Refusal::out)
    }

    /// One call's `bodies.jsonl` line (SPEC §9.2), as the collector wrote it to
    /// `live/calls/<call>.json`: 200 with the line; 404 `{"error": "not recorded"}` when the run
    /// has no `live/calls/` (its plan does not say `recordBodies: true`, or it sealed without
    /// recording any), with `why: "stopped: <reason>"` when recording stopped before the call; 404
    /// `{"error": "not yet"}` when there is no file for that call yet; 400 for a call that is not
    /// a canonical number.
    async fn call_body(self: &Arc<Self>, rid: &str, call: &str) -> Out {
        let Some(call) = calls::parse_call(call) else {
            return problem(
                400,
                "bad-call",
                "the call must be a decimal number, no sign or leading zero",
            );
        };
        let (p, rid) = (self.clone(), rid.to_string());
        let r = blocking(move || -> Result<Out, Refusal> {
            let v = p.view(&rid)?;
            let found = calls::get(&p.cfg.runs, &v.dir, call).map_err(|e| {
                Refusal::new(500, "unreadable", format!("the call bodies: {}", e.kind()))
            })?;
            match found {
                Found::NotRecorded => Ok(not_found("not recorded", None)),
                Found::NotYet => Ok(not_found("not yet", None)),
                Found::Stopped(why) => {
                    Ok(not_found("not recorded", Some(&format!("stopped: {why}"))))
                }
                Found::Line(b) => Ok(cache(bytes_out(200, "application/json", b.into()), v.sealed)),
            }
        })
        .await;
        r.and_then(|r| r).unwrap_or_else(Refusal::out)
    }

    /// The world's state at move `at` (the newest when absent), rebuilt from the collector's
    /// `live/state/`: 200 with exactly `{schema: "openswarm.state/1", rid, n, g, t, digest,
    /// state}` (`n` the move the answer resolved to, `g` and `t` the last line applied's, `digest`
    /// `sha256:` over the canonical JSON of the `state` returned; the archiver's AR-16 answer
    /// has the same shape); 404 with `error` `not recorded` (no `live/state/`), `not yet` (no
    /// snapshot at or before the move) or `gap` (a skipped diff between the snapshot and the
    /// move, `why` its reason); 507 when the move is too far past its snapshot to rebuild within
    /// [`world_state::MAX_READ`]; 400 for a move that is not a canonical number.
    async fn world_state(self: &Arc<Self>, rid: &str, at: Option<&str>) -> Out {
        let at = match at.map(world_state::parse_at) {
            None => None,
            Some(Some(n)) => Some(n),
            Some(None) => {
                return problem(
                    400,
                    "bad-at",
                    "at must be a decimal number, no sign or leading zero",
                )
            }
        };
        let (p, rid) = (self.clone(), rid.to_string());
        let r = blocking(move || -> Result<Out, Refusal> {
            let v = p.view(&rid)?;
            let found = world_state::get(&p.cfg.runs, &v.dir, at).map_err(|e| {
                Refusal::new(500, "unreadable", format!("the world state: {}", e.kind()))
            })?;
            Ok(match found {
                StateFound::NotRecorded => state_missing("not recorded", None),
                StateFound::Missing(Missing::NotYet) => state_missing("not yet", None),
                StateFound::Missing(Missing::Gap(why)) => state_missing("gap", Some(&why)),
                StateFound::Missing(Missing::TooFar) => problem(
                    507,
                    "too-far",
                    "the move is too far past its snapshot to rebuild; ask for one nearer a snapshot",
                ),
                StateFound::State(r) => {
                    let body = json!({
                        "schema": STATE_SCHEMA, "rid": v.rid, "n": r.n, "g": r.g, "t": r.t,
                        "digest": r.digest, "state": r.state,
                    });
                    // a live run's newest state changes; a sealed run's, or a move's, never
                    cache(json_out(200, &body), v.sealed)
                }
            })
        })
        .await;
        r.and_then(|r| r).unwrap_or_else(Refusal::out)
    }

    /// The collector's archived bundle for run directory `dir`, when it wrote one: the open file,
    /// its length and `sha256:<hex>` over its bytes (computed once per file version).
    fn archived_bundle(&self, dir: &str) -> io::Result<Option<(File, u64, String)>> {
        let mut f = match files::open_under(&self.cfg.runs, &[dir, archive::DIR, archive::FILE]) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        let meta = f.metadata()?;
        if !meta.is_file() {
            return Ok(None);
        }
        let (len, mtime) = (meta.len(), meta.modified()?);
        if let Some((l, m, d)) = lock(&self.bundle_files).get(dir) &&
            (*l, *m) == (len, mtime)
        {
            return Ok(Some((f, len, d.clone())));
        }
        use sha2::Digest as _;
        let mut h = sha2::Sha256::new();
        let mut buf = vec![0u8; BUNDLE_CHUNK];
        loop {
            let n = f.read(&mut buf)?;
            if n == 0 {
                break;
            }
            h.update(&buf[..n]);
        }
        let digest = format!("sha256:{}", hex::encode(h.finalize()));
        lock(&self.bundle_files).insert(dir.to_string(), (len, mtime, digest.clone()));
        Ok(Some((f, len, digest)))
    }

    /// `GET /v1/runs/{rid}/bundle`: the collector's archived `bundle.tar.zst` when it exists
    /// (`ETag` its sha256, `Range` honoured, streamed from the file), else the in-memory ustar
    /// of the live data built here (archiving off), `ETag` the run's digest.
    async fn bundle(
        self: &Arc<Self>,
        rid: &str,
        range: Option<String>,
        if_none_match: Option<String>,
    ) -> Out {
        let (p, r) = (self.clone(), rid.to_string());
        let v = match blocking(move || p.view(&r)).await.and_then(|r| r) {
            Ok(v) => v,
            Err(e) => return e.out(),
        };
        if !v.sealed {
            return Refusal::new(409, "not-sealed", "a bundle exists once the run is sealed").out();
        }
        let (p, dir) = (self.clone(), v.dir.clone());
        match blocking(move || p.archived_bundle(&dir)).await {
            Ok(Ok(Some((file, len, sha)))) => {
                return bundle_file(file, len, &sha, &v.rid, range, if_none_match);
            }
            Ok(Ok(None)) => {}
            Ok(Err(e)) => {
                return Refusal::new(500, "unreadable", format!("the archive bundle: {}", e.kind()))
                    .out();
            }
            Err(e) => return e.out(),
        }
        let (b, row) = match self.bundle_bytes(rid).await {
            Ok(x) => x,
            Err(e) => return e.out(),
        };
        let etag = row["digest"].as_str().map(|d| format!("\"{d}\""));
        let len = b.len() as u64;
        if let (Some(e), Some(inm)) = (&etag, &if_none_match) &&
            inm.split(',').any(|t| t.trim() == e || t.trim() == "*")
        {
            let mut r = Response::new(Empty::new().map_err(|e| match e {}).boxed());
            *r.status_mut() = hyper::StatusCode::NOT_MODIFIED;
            r.headers_mut()
                .insert(ETAG, HeaderValue::from_str(e).unwrap_or(HeaderValue::from_static("")));
            return cache(r, true);
        }
        let mut r = match http::range(range.as_deref(), len) {
            http::Range::Whole => bytes_out(200, "application/x-tar", (*b).clone()),
            http::Range::Part(s, e) => {
                let mut r =
                    bytes_out(206, "application/x-tar", b.slice(s as usize..e as usize + 1));
                let cr = format!("bytes {s}-{e}/{len}");
                r.headers_mut().insert(
                    CONTENT_RANGE,
                    HeaderValue::from_str(&cr).unwrap_or(HeaderValue::from_static("")),
                );
                r
            }
            http::Range::Unsatisfiable => {
                let mut r =
                    problem(416, "range-not-satisfiable", "the range is outside the bundle");
                let cr = format!("bytes */{len}");
                r.headers_mut().insert(
                    CONTENT_RANGE,
                    HeaderValue::from_str(&cr).unwrap_or(HeaderValue::from_static("")),
                );
                return r;
            }
        };
        let h = r.headers_mut();
        h.insert(ACCEPT_RANGES, HeaderValue::from_static("bytes"));
        if let Some(e) = etag.and_then(|e| HeaderValue::from_str(&e).ok()) {
            h.insert(ETAG, e);
        }
        let name = row["rid"].as_str().unwrap_or(rid);
        if let Ok(cd) = HeaderValue::from_str(&format!("attachment; filename=\"{name}.tar\"")) {
            h.insert("content-disposition", cd);
        }
        cache(r, true)
    }

    fn cached_bundle(&self, rid: &str, rev: &Value) -> Option<Arc<Bytes>> {
        lock(&self.bundle)
            .as_ref()
            .filter(|(r, rv, _)| r == rid && rv == rev)
            .map(|(_, _, b)| b.clone())
    }

    /// A sealed run's bundle and row: the cached copy when it is this rev's, else built once
    /// (single-flight per rid, one build at a time host-wide).
    async fn bundle_bytes(self: &Arc<Self>, rid: &str) -> Result<(Arc<Bytes>, Value), Refusal> {
        let (p, r) = (self.clone(), rid.to_string());
        let v = blocking(move || p.view(&r)).await??;
        if !v.sealed {
            return Err(Refusal::new(409, "not-sealed", "a bundle exists once the run is sealed"));
        }
        let rev = v.row["rev"].clone();
        let dir = v.dir.clone();
        if let Some(b) = self.cached_bundle(&dir, &rev) {
            return Ok((b, v.row));
        }
        let flight = lock(&self.bundle_locks).entry(dir.clone()).or_default().clone();
        let _flight = flight.lock().await;
        if let Some(b) = self.cached_bundle(&dir, &rev) {
            return Ok((b, v.row));
        }
        let _permit = self
            .bundle_permit
            .acquire()
            .await
            .map_err(|_| Refusal::new(503, "stopping", "the provider is stopping"))?;
        let p = self.clone();
        let row = v.row.clone();
        let built = blocking(move || p.build_bundle(&v)).await?.map_err(|e| match e {
            BundleError::TooLarge => Refusal::new(501, "bundle-too-large", e.to_string()),
            BundleError::Io(e) => Refusal::new(500, "unreadable", format!("{}", e.kind())),
        })?;
        self.bundle_builds.fetch_add(1, Ordering::Relaxed);
        let b = Arc::new(Bytes::from(built));
        *lock(&self.bundle) = Some((dir, rev, b.clone()));
        Ok((b, row))
    }

    fn build_bundle(&self, v: &View) -> Result<Vec<u8>, BundleError> {
        let rid = v.dir.as_str();
        let mut tar = Tar::new(v.row["sealed"].as_u64().map_or(0, |ms| ms / 1000));
        match plan_of(self, rid, v.head).ok().flatten() {
            Some(plan) => tar.add("plan.json", &line(&plan))?,
            None => tar.missing("plan.json"),
        }
        let log = self.log(rid);
        let log = lock(&log);
        tar.add_with("stream.jsonl", log.len_of(1, v.head), |buf| log.read_into(1, v.head, buf))?;
        tar.add("row.json", &line(&v.row))?;
        drop(log);
        match sealed_snapshot(self, rid, v.head) {
            Ok(s) => tar.add("snapshot.json", &line(&s))?,
            Err(_) => tar.missing("snapshot.json"),
        }
        let manifest = files::read_json::<Value>(&self.cfg.runs, &[rid, "manifest.json"])
            .ok()
            .flatten()
            .map_or(Value::Null, |(m, _)| m);
        // The one producer record a bundle carries: the call bodies, when the manifest lists them
        // (SPEC §9.2). Copied only when its bytes are the ones the manifest digested.
        if let Some(sha) = manifest["files"][calls::BODIES].as_str() {
            let name = format!("records/{}", calls::BODIES);
            match bodies_member(&mut tar, &self.cfg.runs, rid, &name, sha) {
                Err(BundleError::TooLarge) => return Err(BundleError::TooLarge),
                Err(BundleError::Io(_)) => tar.missing(&name),
                Ok(()) => {}
            }
        }
        let mut head = Map::new();
        head.insert("rid".into(), v.rid.clone().into());
        head.insert("digest".into(), v.row["digest"].clone());
        tar.finish(head, bundle::record_table(&manifest))
    }
}

/// `/calls/{call}`'s 404: a problem (SPEC §3.6) whose `error` is `not recorded` or `not yet`,
/// with `why` when recording stopped. Never cached: the answer may change while the run is live.
fn not_found(error: &str, why: Option<&str>) -> Out {
    let code = error.replace(' ', "-");
    let detail = match why {
        Some(w) => format!("this call's bodies were not recorded ({w})"),
        None if error == "not yet" => "no line for this call in the run's call bodies yet".into(),
        None => "this run does not record call bodies".into(),
    };
    let mut v = json!({
        "type": format!("urn:openswarm:live:{code}"),
        "title": code,
        "status": 404,
        "detail": detail,
        "error": error,
    });
    if let Some(w) = why {
        v["why"] = w.into();
    }
    let mut body = serde_json::to_vec(&v).unwrap_or_default();
    body.push(b'\n');
    let mut r = bytes_out(404, "application/problem+json", body.into());
    r.headers_mut().insert(hyper::header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    r
}

/// `/state`'s 404: a problem whose `error` is `not recorded`, `not yet` or `gap` (with `why`).
/// Never cached: the answer may change while the run is live.
fn state_missing(error: &str, why: Option<&str>) -> Out {
    let code = error.replace(' ', "-");
    let detail = match error {
        "not recorded" => "this run records no world state",
        "not yet" => "no snapshot of the world state at or before this move yet",
        _ => "a line between the snapshot and this move was not recorded; a later snapshot starts the record again",
    };
    let mut v = json!({
        "type": format!("urn:openswarm:live:{code}"),
        "title": code,
        "status": 404,
        "detail": detail,
        "error": error,
    });
    if let Some(w) = why {
        v["why"] = w.into();
    }
    let mut body = serde_json::to_vec(&v).unwrap_or_default();
    body.push(b'\n');
    let mut r = bytes_out(404, "application/problem+json", body.into());
    r.headers_mut().insert(hyper::header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    r
}

/// Add `<rid>/bodies.jsonl` to `tar` as `name`, refusing bytes whose sha256 is not `sha`.
fn bodies_member(
    tar: &mut Tar,
    runs: &std::path::Path,
    rid: &str,
    name: &str,
    sha: &str,
) -> Result<(), BundleError> {
    use sha2::Digest as _;
    use std::os::unix::fs::FileExt as _;
    let f = files::open_under(runs, &[rid, calls::BODIES])?;
    let size = f.metadata()?.len();
    tar.add_with(name, size, |buf| {
        f.read_exact_at(buf, 0)?;
        let got = format!("sha256:{}", hex::encode(sha2::Sha256::digest(&*buf)));
        if got != sha {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "not the manifest's bytes"));
        }
        Ok(())
    })
}

/// `v` as one JSON line.
fn line(v: &Value) -> Vec<u8> {
    let mut b = serde_json::to_vec(v).unwrap_or_default();
    b.push(b'\n');
    b
}

/// A sealed run's snapshot at `head`: the collector's `snapshot.json` when it is at exactly that
/// head, else reduced from the log.
pub(crate) fn sealed_snapshot(p: &Provider, rid: &str, head: u64) -> Result<Value, Refusal> {
    if let Ok(Some((s, _))) = files::read_json::<Value>(&p.cfg.runs, &[rid, LIVE_DIR, SNAPSHOT]) &&
        s["head"].as_u64() == Some(head)
    {
        return Ok(s);
    }
    lock(&p.log(rid)).snapshot_at(head).map_err(log_error)
}

/// The plan as written (SPEC §3 `/plan`): the snapshot's `plan`, else the `run.plan` event's
/// body with the collector's `x_` prefixes (envelope-colliding keys) taken off.
fn plan_of(p: &Provider, rid: &str, head: u64) -> Result<Option<Value>, Refusal> {
    if let Ok(Some((s, _))) = files::read_json::<Value>(&p.cfg.runs, &[rid, LIVE_DIR, SNAPSHOT]) &&
        s["plan"].is_object()
    {
        return Ok(Some(s["plan"].clone()));
    }
    let body = plan_body(&lock(&p.log(rid)), head)?;
    Ok(body.map(|b| match b {
        Value::Object(m) => Value::Object(
            m.into_iter()
                .map(|(k, v)| match k.strip_prefix("x_") {
                    Some(e) if ["seq", "kind", "rid", "host", "t"].contains(&e) => {
                        (e.to_string(), v)
                    }
                    _ => (k, v),
                })
                .collect(),
        ),
        other => other,
    }))
}

/// The `run.plan` event's body (its kind's fields, without the envelope), from the first lines.
fn plan_body(log: &Log, head: u64) -> Result<Option<Value>, Refusal> {
    let raw = log.read(1, head.min(64)).map_err(|e| log_error(e.into()))?;
    for line in raw.split(|&b| b == b'\n').filter(|l| !l.is_empty()) {
        if kind_of(line).as_deref() == Some("run.plan") {
            let e = serde_json::from_slice::<Value>(line)
                .ok()
                .and_then(|v| openswarm_collector::event::Event::from_json(&v));
            return Ok(e.map(|e| Value::Object(e.data)));
        }
    }
    Ok(None)
}

/// The `state=` filter: empty means every state.
fn states(q: Option<&str>) -> Vec<String> {
    q.unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect()
}

/// `/v1/host`'s `archiveIdle` (#8 A13, LIVE_API §3.1): whether no archive work is pending for any
/// run under `runs` this provider can read. Each run must archive nothing or have its upload
/// confirmed (`run_archive_settled`); a run directory it cannot read (another native run's,
/// owned by that run's group) is not counted. An unreadable runs directory is not idle.
pub fn archive_idle(runs: &std::path::Path) -> bool {
    let Ok(dirs) = files::list_runs(runs) else { return false };
    dirs.iter().all(|d| run_archive_settled(runs, d) != Some(false))
}

/// Whether `dir`'s archive work is done: `Some(true)` when its push was confirmed (`push.json`'s
/// `notice` 202 or 409) or it archives nothing (`coverage.json` says `archive.state: "off"`, or a
/// development plan has no enabled `archive` block, or there is no plan at all); `Some(false)`
/// while it is packed (`written`, or `failed`) and its upload is pending or failed, while a
/// development plan with archiving on has no confirmed push, and for a native run (its plan is
/// under `public/`, which the provider never reads) until its collector or push says otherwise;
/// `None` when the provider may not read the run.
fn run_archive_settled(runs: &std::path::Path, dir: &str) -> Option<bool> {
    let denied = |e: &io::Error| e.kind() == io::ErrorKind::PermissionDenied;
    match files::read_json::<Value>(runs, &[dir, archive::DIR, archive::PUSH]) {
        Ok(Some((v, _))) if matches!(v["notice"].as_u64(), Some(202 | 409)) => return Some(true),
        Err(e) if denied(&e) => return None,
        _ => {}
    }
    // the collector's account: off, or packed (or tried) and so waiting for its upload
    match files::read_json::<Value>(runs, &[dir, LIVE_DIR, COVERAGE]) {
        Ok(Some((v, _))) => match v["archive"]["state"].as_str() {
            Some("off") => return Some(true),
            Some("written" | "failed") => return Some(false),
            _ => {}
        },
        Err(e) if denied(&e) => return None,
        _ => {}
    }
    // a development run's plan, at its root, says whether it archives
    match files::read_json::<Value>(runs, &[dir, "plan.json"]) {
        Ok(Some((p, _))) => return Some(p["archive"]["enabled"] != true),
        Err(e) if denied(&e) => return None,
        Err(_) => return Some(false),
        Ok(None) => {}
    }
    if files::is_dir_under(runs, &[dir, "public"]).unwrap_or(false) {
        // a native run: pending while its live/ is this provider's to read
        let live = files::checked_path(runs, &[dir, LIVE_DIR]).ok()?;
        return std::fs::read_dir(live).ok().map(|_| false);
    }
    Some(true)
}

/// Whether an operator-given value is plain text: short, no path, no address.
fn plain(s: &str) -> bool {
    !s.is_empty() &&
        s.len() <= 64 &&
        s.bytes().all(|b| b.is_ascii_alphanumeric() || b" ._-".contains(&b)) &&
        s.parse::<IpAddr>().is_err()
}

/// Serve an archived bundle file of `len` bytes whose sha256 is `sha`: `304` on a matching
/// `If-None-Match`, else `200` or a `206` slice, streamed in [`BUNDLE_CHUNK`] pieces with at most
/// [`BUNDLE_QUEUE_MAX`] bytes queued ahead of the connection. `Content-Length` is set, so a `HEAD`
/// carries it too.
fn bundle_file(
    file: File,
    len: u64,
    sha: &str,
    rid: &str,
    range: Option<String>,
    if_none_match: Option<String>,
) -> Out {
    let etag = format!("\"{sha}\"");
    if let Some(inm) = &if_none_match &&
        inm.split(',').any(|t| t.trim() == etag || t.trim() == "*")
    {
        let mut r = Response::new(Empty::new().map_err(|e| match e {}).boxed());
        *r.status_mut() = hyper::StatusCode::NOT_MODIFIED;
        r.headers_mut()
            .insert(ETAG, HeaderValue::from_str(&etag).unwrap_or(HeaderValue::from_static("")));
        return cache(r, true);
    }
    let (status, start, end) = match http::range(range.as_deref(), len) {
        http::Range::Whole => (200, 0, len.saturating_sub(1)),
        http::Range::Part(s, e) => (206, s, e),
        http::Range::Unsatisfiable => {
            let mut r = problem(416, "range-not-satisfiable", "the range is outside the bundle");
            let cr = format!("bytes */{len}");
            r.headers_mut().insert(
                CONTENT_RANGE,
                HeaderValue::from_str(&cr).unwrap_or(HeaderValue::from_static("")),
            );
            return r;
        }
    };
    let count = if len == 0 { 0 } else { end - start + 1 };
    let (q, body) = sse::queue();
    tokio::task::spawn_blocking(move || {
        use std::os::unix::fs::FileExt as _;
        let mut at = start;
        let mut left = count;
        let mut buf = vec![0u8; BUNDLE_CHUNK];
        while left > 0 && !q.is_closed() {
            let want = buf.len().min(left as usize);
            let n = match file.read_at(&mut buf[..want], at) {
                Ok(0) | Err(_) => break,
                Ok(n) => n,
            };
            if q.push(Bytes::copy_from_slice(&buf[..n]), n).is_err() {
                break;
            }
            at += n as u64;
            left -= n as u64;
            while q.queued() > BUNDLE_QUEUE_MAX && !q.is_closed() {
                std::thread::sleep(Duration::from_millis(2));
            }
        }
    });
    let mut r = Response::new(body.boxed());
    *r.status_mut() = hyper::StatusCode::from_u16(status).unwrap_or(hyper::StatusCode::OK);
    let h = r.headers_mut();
    h.insert(hyper::header::CONTENT_TYPE, HeaderValue::from_static("application/zstd"));
    h.insert(CONTENT_LENGTH, HeaderValue::from(count));
    h.insert(ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    if status == 206 {
        let cr = format!("bytes {start}-{end}/{len}");
        h.insert(CONTENT_RANGE, HeaderValue::from_str(&cr).unwrap_or(HeaderValue::from_static("")));
    }
    if let Ok(e) = HeaderValue::from_str(&etag) {
        h.insert(ETAG, e);
    }
    if let Ok(cd) = HeaderValue::from_str(&format!("attachment; filename=\"{rid}.tar.zst\"")) {
        h.insert("content-disposition", cd);
    }
    cache(r, true)
}

/// The same reply without its body, for `HEAD`: the length a `GET` would send is kept.
fn without_body(out: Out) -> Out {
    let (mut parts, body) = out.into_parts();
    if let Some(n) = body.size_hint().exact() &&
        !parts.headers.contains_key(CONTENT_LENGTH)
    {
        parts.headers.insert(CONTENT_LENGTH, HeaderValue::from(n));
    }
    drop(body);
    Response::from_parts(parts, Empty::new().map_err(|e| match e {}).boxed())
}
