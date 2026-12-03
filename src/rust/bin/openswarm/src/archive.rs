//! The controller's and the host's side of the archive contract, `openswarm.archive/1`
//! (`src/docs/specs/ARCHIVE_CONTRACT.md`, ADR-0006, #8 A3): register a host, ask for an upload
//! grant, announce a run (planned, then sealed), push its bundle, and ask the teardown gate.
//!
//! Nothing here runs on a producer's path: a development run registers, asks its grant and sends
//! the planned notice in the background right after the plan, and pushes after the seal. A failed
//! call is reported and retried ([`Archive::backoff`]); it never fails a run. The token comes from
//! the environment variable the spec names and is never written to a record, a plan or a log:
//! [`Archive`] has no `Debug` that could show it.

use std::{
    fs::File,
    io::{self, Read as _},
    path::{Path, PathBuf},
    pin::Pin,
    task::{Context, Poll},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{anyhow, bail, Context as _, Result};
use bytes::Bytes;
use http_body::Frame;
use http_body_util::{combinators::BoxBody, BodyExt as _, Full, Limited};
use hyper::{Method, Request};
use hyper_rustls::{HttpsConnector, HttpsConnectorBuilder};
use hyper_util::{
    client::legacy::{connect::HttpConnector, Client},
    rt::TokioExecutor,
};
use openswarm_collector::bundle;
use openswarm_proto::spec::SwarmSpec;
use serde_json::{json, Value};
use sha2::{Digest as _, Sha256};
use tokio::sync::mpsc;

/// The target name of a development run on this machine.
pub const DEV_TARGET: &str = "dev";
/// `<run>/archive/push.json`, the push receipt (ARCHIVE_CONTRACT.md §5.3).
pub const PUSH_JSON: &str = bundle::PUSH;
/// A JSON request gives up after this.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// A PUT attempt gives up after this.
pub const PUT_TIMEOUT: Duration = Duration::from_secs(600);
/// Attempts per operation: backoff 1, 2, 4, 8, 16 times [`Archive::backoff`].
pub const ATTEMPTS: u32 = 5;
/// The single-PUT limit of S3-compatible stores; a larger bundle is `too-large` in this version.
pub const MAX_PUT: u64 = 5 << 30;
/// The largest reply body read; a longer one is an error, never buffered whole.
pub const MAX_REPLY: usize = 1 << 20;
/// How long a background announcement may still run at the seal; then it is aborted.
const ANNOUNCE_WAIT: Duration = Duration::from_secs(30);
/// Bytes per streamed PUT chunk.
const CHUNK: usize = 256 << 10;

/// What the spec and the command line decided for this run.
pub enum Policy {
    /// No `[archive]` block, or `enabled = false`: nothing runs, nothing is sent.
    Off,
    /// `enabled = true` but `--no-archive`: announced with `archive: false`, never pushed.
    OptedOut(Archive),
    /// Archiving on.
    On(Archive),
}

impl std::fmt::Debug for Policy {
    /// The variant only: the client holds the token.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Policy::Off => "Policy::Off",
            Policy::OptedOut(_) => "Policy::OptedOut",
            Policy::On(_) => "Policy::On",
        })
    }
}

impl Policy {
    /// The client, when any request may be made.
    pub fn client(&self) -> Option<&Archive> {
        match self {
            Policy::Off => None,
            Policy::OptedOut(a) | Policy::On(a) => Some(a),
        }
    }

    /// Whether the bundle is written and pushed.
    pub fn archives(&self) -> bool {
        matches!(self, Policy::On(_))
    }

    /// The plan's `archive` block (LIVE_API §5.3): absent when there is no `[archive]` at all, so
    /// a plan written without the block reads exactly as before.
    pub fn plan_block(&self) -> Option<Value> {
        match self {
            Policy::Off => None,
            Policy::OptedOut(a) => Some(json!({"enabled": false, "url": a.url})),
            Policy::On(a) => Some(json!({"enabled": true, "bodies": a.bodies, "url": a.url})),
        }
    }
}

/// The archive service as the spec names it, with the token from the environment.
#[derive(Clone)]
pub struct Archive {
    pub url: String,
    token: String,
    pub bodies: bool,
    /// The first retry's wait; doubled four times. Tests shorten it.
    pub backoff: Duration,
    /// One JSON request's whole deadline, headers and body ([`REQUEST_TIMEOUT`]). Tests shorten
    /// it.
    pub request_timeout: Duration,
    client: Client<HttpsConnector<HttpConnector>, BoxBody<Bytes, io::Error>>,
}

impl Archive {
    /// The policy for `spec`: `Off` without an enabled block; otherwise the token named by
    /// `token_env` must be set, else a refusal before anything is planned (the way a missing
    /// provider key refuses). `no_archive` opts this run out.
    pub fn policy(spec: &SwarmSpec, no_archive: bool) -> Result<Policy> {
        Archive::policy_with(spec, no_archive, |var| std::env::var(var).ok())
    }

    /// [`Archive::policy`] with `lookup` in place of the process environment.
    pub fn policy_with(
        spec: &SwarmSpec,
        no_archive: bool,
        lookup: impl Fn(&str) -> Option<String>,
    ) -> Result<Policy> {
        let a = &spec.archive;
        if !a.enabled {
            return Ok(Policy::Off);
        }
        let url = a.url.clone().ok_or_else(|| anyhow!("archive.url is required"))?;
        let token = lookup(&a.token_env).filter(|t| !t.trim().is_empty()).ok_or_else(|| {
            anyhow!(
                "[archive] enabled = true but {} is not set: export the controller token in that \
                     variable, set archive.enabled = false, or pass --no-archive",
                a.token_env
            )
        })?;
        let client = Archive::new(url, token.trim().to_string(), a.bodies)?;
        Ok(if no_archive { Policy::OptedOut(client) } else { Policy::On(client) })
    }

    /// A client for `url` with `token` (empty on a host, which holds only a grant).
    pub fn new(url: String, token: String, bodies: bool) -> Result<Archive> {
        let mut http = HttpConnector::new();
        http.enforce_http(false);
        http.set_connect_timeout(Some(Duration::from_secs(10)));
        let https = HttpsConnectorBuilder::new()
            .with_provider_and_webpki_roots(rustls::crypto::ring::default_provider())
            .context("TLS config")?
            .https_or_http()
            .enable_http1()
            .wrap_connector(http);
        let client = Client::builder(TokioExecutor::new())
            .pool_idle_timeout(Duration::from_secs(30))
            .build(https);
        Ok(Archive {
            url: url.trim_end_matches('/').to_string(),
            token,
            bodies,
            backoff: Duration::from_secs(1),
            request_timeout: REQUEST_TIMEOUT,
            client,
        })
    }

    fn bearer(&self) -> String {
        format!("Bearer {}", self.token)
    }

    /// One request; `(status, headers, body)`. `timeout` bounds the whole exchange, the reply
    /// body included, and a body over [`MAX_REPLY`] bytes is an error: a server that sends its
    /// headers and then stalls or streams without end cannot hold the caller (#8 6229154631). A
    /// transport failure, a timeout or an oversized reply is an error.
    async fn once(
        &self,
        method: Method,
        url: &str,
        headers: &[(String, String)],
        body: BoxBody<Bytes, io::Error>,
        timeout: Duration,
    ) -> Result<(u16, hyper::HeaderMap, Vec<u8>)> {
        let mut b = Request::builder().method(method).uri(url);
        for (k, v) in headers {
            b = b.header(k.as_str(), v.as_str());
        }
        let req = b.body(body).context("build the request")?;
        let exchange = async {
            let resp = self
                .client
                .request(req)
                .await
                .with_context(|| format!("{}: transport", redact_url(url)))?;
            let status = resp.status().as_u16();
            let (parts, body) = resp.into_parts();
            let bytes = Limited::new(body, MAX_REPLY)
                .collect()
                .await
                .map_err(|e| anyhow!("{}: read the reply: {e}", redact_url(url)))?
                .to_bytes()
                .to_vec();
            Ok((status, parts.headers, bytes))
        };
        tokio::time::timeout(timeout, exchange).await.map_err(|_| {
            anyhow!("{}: timed out after {}s", redact_url(url), timeout.as_secs_f64())
        })?
    }

    /// A JSON request with the controller token, retried [`ATTEMPTS`] times on a transport
    /// failure or a 5xx with the doubling backoff; a 4xx is returned at once. `(status, body)`.
    pub async fn json(&self, method: Method, url: &str, body: &Value) -> Result<(u16, Value)> {
        let headers = [
            ("authorization".to_string(), self.bearer()),
            ("content-type".to_string(), "application/json".to_string()),
            ("accept".to_string(), "application/json".to_string()),
        ];
        self.json_with(method, url, &headers, body).await
    }

    async fn json_with(
        &self,
        method: Method,
        url: &str,
        headers: &[(String, String)],
        body: &Value,
    ) -> Result<(u16, Value)> {
        let bytes = serde_json::to_vec(body)?;
        let mut last = None;
        for attempt in 0..ATTEMPTS {
            if attempt > 0 {
                tokio::time::sleep(self.backoff * (1 << (attempt - 1))).await;
            }
            let b = Full::new(Bytes::from(bytes.clone())).map_err(io::Error::other).boxed();
            match self.once(method.clone(), url, headers, b, self.request_timeout).await {
                Ok((status, _, reply)) if status < 500 => {
                    let v = serde_json::from_slice(&reply).unwrap_or(Value::Null);
                    return Ok((status, v));
                }
                Ok((status, _, _)) => last = Some(anyhow!("{}: HTTP {status}", redact_url(url))),
                Err(e) => last = Some(e),
            }
        }
        Err(last.unwrap_or_else(|| anyhow!("no attempt")))
    }

    /// 5.1: register a host. Returns the status (201 new, 200 known).
    pub async fn register(&self, host: &HostKey, details: &Value) -> Result<u16> {
        let mut body = json!({"target": host.target, "lease": host.lease});
        if let Some(o) = details.as_object() {
            for (k, v) in o {
                body[k] = v.clone();
            }
        }
        let (status, _) = self.json(Method::POST, &format!("{}/hosts", self.url), &body).await?;
        if !(200..300).contains(&status) {
            bail!("register {}: HTTP {status}", host.key());
        }
        Ok(status)
    }

    /// 5.2: an upload grant for `rid` on `host`, wanted until `expires_at` (RFC 3339).
    pub async fn grant(&self, host: &HostKey, rid: &str, expires_at: &str) -> Result<Value> {
        let body = json!({"target": host.target, "lease": host.lease, "rid": rid, "expires_at": expires_at});
        let (status, v) = self.json(Method::POST, &format!("{}/uploads", self.url), &body).await?;
        if status != 201 {
            bail!("grant for {rid}: HTTP {status} {}", v["detail"].as_str().unwrap_or(""));
        }
        if v["url"].as_str().is_none() || v["notice"]["url"].as_str().is_none() {
            bail!("grant for {rid}: the reply names no upload or notice URL");
        }
        Ok(v)
    }

    /// 5.3: the planned notice. `archive: false` announces an opted-out run. 202 expected.
    pub async fn planned(&self, mut notice: Value, archive: bool) -> Result<u16> {
        notice["state"] = "planned".into();
        if !archive {
            notice["archive"] = false.into();
        }
        let (status, _) = self.json(Method::POST, &format!("{}/runs", self.url), &notice).await?;
        if status != 202 {
            bail!("planned notice: HTTP {status}");
        }
        Ok(status)
    }

    /// 5.1: retire `host` (`PATCH {url}/hosts/{target}/{lease}` with `state: gone`), only after
    /// OpenSwarm's own readback said it is gone. 200 expected; repeating it is harmless.
    pub async fn retire(&self, host: &HostKey) -> Result<()> {
        let url = format!("{}/hosts/{}/{}", self.url, host.target, host.lease);
        let (status, _) = self.json(Method::PATCH, &url, &json!({"state": "gone"})).await?;
        if status != 200 {
            bail!("retire {}: HTTP {status}", host.key());
        }
        Ok(())
    }

    /// 5.4: the gate's answer for `host`: `{secured, missing, ok, ...}`.
    pub async fn has(&self, host: &HostKey) -> Result<Value> {
        let url = format!("{}/archive/has?target={}&lease={}", self.url, host.target, host.lease);
        let (status, v) = self.json(Method::GET, &url, &Value::Null).await?;
        if status != 200 {
            bail!("gate: HTTP {status}");
        }
        Ok(v)
    }
}

/// The pair that names a host (ARCHIVE_CONTRACT.md §2).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostKey {
    pub target: String,
    pub lease: String,
}

impl HostKey {
    /// `<target>/<lease>`.
    pub fn key(&self) -> String {
        format!("{}/{}", self.target, self.lease)
    }

    /// A development run on this machine: target `dev`, lease the machine's name lowercased to
    /// `[a-z0-9.-]`, at most 63 bytes; `local` when it has no usable name.
    pub fn dev() -> HostKey {
        let raw = hostname();
        let mut lease: String = raw
            .to_ascii_lowercase()
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() || c == '.' || c == '-' { c } else { '-' })
            .collect();
        lease.truncate(63);
        let lease = lease.trim_matches(['-', '.']).to_string();
        HostKey {
            target: DEV_TARGET.into(),
            lease: if lease.is_empty() { "local".into() } else { lease },
        }
    }
}

/// This machine's name as `uname -n` prints it; empty when it has none.
pub fn hostname() -> String {
    std::process::Command::new("uname")
        .arg("-n")
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default()
}

/// A development run's SSH address for registration (ARCHIVE_CONTRACT.md §5.1): this machine's
/// name and port 22, which the archiver's pull fallback tunnels to; `None` without a name.
pub fn dev_address() -> Option<Value> {
    let host = hostname();
    (!host.is_empty()).then(|| json!({"host": host, "port": 22}))
}

/// The planned notice's `duration_secs` (§5.3): the world's `duration_s` rounded up to whole
/// seconds; `None` for a value that is not finite and non-negative.
pub fn duration_secs(duration_s: f64) -> Option<u64> {
    // validation bounds duration_s to (0, 86 400], so the cast never truncates a valid spec
    (duration_s.is_finite() && duration_s >= 0.0).then(|| duration_s.ceil() as u64)
}

/// `unix_s` as RFC 3339 UTC, second precision.
pub fn rfc3339(unix_s: u64) -> String {
    let (d, s) = (unix_s / 86_400, unix_s % 86_400);
    let (y, m, day) = openswarm_record::civil(d as i64);
    format!("{y:04}-{m:02}-{day:02}T{:02}:{:02}:{:02}Z", s / 3600, s / 60 % 60, s % 60)
}

/// The wall clock, unix seconds.
pub fn now_s() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// `sha256:<hex>` of the spec's bytes as written in the record.
pub fn spec_digest(spec_text: &str) -> String {
    format!("sha256:{}", hex::encode(Sha256::digest(spec_text.as_bytes())))
}

/// A URL with its query string cut off, for messages: a presigned URL's query is a credential.
fn redact_url(url: &str) -> &str {
    url.split('?').next().unwrap_or(url)
}

/// A request body streamed from a channel: the bundle file is read in [`CHUNK`]s on a blocking
/// thread and never held whole.
struct ChannelBody {
    rx: mpsc::Receiver<io::Result<Bytes>>,
}

impl http_body::Body for ChannelBody {
    type Data = Bytes;
    type Error = io::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, io::Error>>> {
        match self.rx.poll_recv(cx) {
            Poll::Ready(Some(Ok(b))) => Poll::Ready(Some(Ok(Frame::data(b)))),
            Poll::Ready(Some(Err(e))) => Poll::Ready(Some(Err(e))),
            Poll::Ready(None) => Poll::Ready(None),
            Poll::Pending => Poll::Pending,
        }
    }
}

/// Stream `path` as a body of exactly `size` bytes.
fn file_body(path: &Path, size: u64) -> BoxBody<Bytes, io::Error> {
    let (tx, rx) = mpsc::channel::<io::Result<Bytes>>(8);
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let send = |tx: &mpsc::Sender<io::Result<Bytes>>, item| tx.blocking_send(item).is_ok();
        let mut f = match File::open(&path) {
            Ok(f) => f,
            Err(e) => {
                send(&tx, Err(e));
                return;
            }
        };
        let mut left = size;
        let mut buf = vec![0u8; CHUNK];
        while left > 0 {
            let want = buf.len().min(left as usize);
            match f.read(&mut buf[..want]) {
                Ok(0) => {
                    send(
                        &tx,
                        Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "bundle shorter than stated",
                        )),
                    );
                    return;
                }
                Ok(n) => {
                    left -= n as u64;
                    if !send(&tx, Ok(Bytes::copy_from_slice(&buf[..n]))) {
                        return;
                    }
                }
                Err(e) => {
                    send(&tx, Err(e));
                    return;
                }
            }
        }
    });
    ChannelBody { rx }.boxed()
}

/// `sha256:<hex>` and the size of a file, streamed.
pub fn digest_file(path: &Path) -> io::Result<(String, u64)> {
    let mut f = File::open(path)?;
    let mut h = Sha256::new();
    let mut n = 0u64;
    let mut buf = vec![0u8; CHUNK];
    loop {
        let k = f.read(&mut buf)?;
        if k == 0 {
            break;
        }
        h.update(&buf[..k]);
        n += k as u64;
    }
    Ok((format!("sha256:{}", hex::encode(h.finalize())), n))
}

/// The push receipt, `<run>/archive/push.json` (ARCHIVE_CONTRACT.md §5.3): one shape for the
/// development run's push and the host's.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pushed {
    pub path: PathBuf,
    pub receipt: Value,
    /// Whether the notice was accepted (202) or already held (409).
    pub ok: bool,
}

/// 5.3: push `run`'s bundle with `grant` (the reply of §5.2) and send the sealed notice with the
/// grant's credential. Writes `push.json` whatever happens, with `notice` 202, 409 or
/// `"failed: <why>"`, and returns it. Fails only when nothing could be written.
pub async fn push(
    archive: &Archive,
    run: &Path,
    grant: &Value,
    rid: &str,
    source_name: &str,
    host: &HostKey,
    sealed_at: Option<&str>,
) -> Result<Pushed> {
    push_with(archive, run, grant, rid, source_name, host, sealed_at, &Value::Null).await
}

/// [`push`] with the backfill's `backfill: {source, host}` added to the sealed notice (§5.3,
/// additive) when `extra` has it. No other field of `extra` is sent, so nothing here can
/// overwrite a field the notice already carries.
#[allow(clippy::too_many_arguments)]
pub async fn push_with(
    archive: &Archive,
    run: &Path,
    grant: &Value,
    rid: &str,
    source_name: &str,
    host: &HostKey,
    sealed_at: Option<&str>,
    extra: &Value,
) -> Result<Pushed> {
    let bundle_path = bundle::path(run);
    let object_key = grant["store"]["key"].as_str().unwrap_or_default().to_string();
    let mut receipt = json!({
        "schema": "openswarm.archive-push/1",
        "rid": rid,
        "object_key": object_key,
        "size": null,
        "digest": null,
        "etag": null,
        "pushed_at": null,
        "notice": null,
    });
    let outcome = push_inner(
        archive,
        &bundle_path,
        grant,
        rid,
        source_name,
        host,
        sealed_at,
        extra,
        &mut receipt,
    )
    .await;
    let notice_ok = matches!(receipt["notice"].as_u64(), Some(202 | 409));
    if let Err(e) = outcome &&
        receipt["notice"].is_null()
    {
        receipt["notice"] = format!("failed: {e:#}").into();
    }
    let dir = run.join(bundle::DIR);
    std::fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
    let path = dir.join(PUSH_JSON);
    let tmp = dir.join(format!(".{PUSH_JSON}.{}.tmp", std::process::id()));
    let mut bytes = serde_json::to_vec_pretty(&receipt)?;
    bytes.push(b'\n');
    std::fs::write(&tmp, bytes)
        .and_then(|()| std::fs::rename(&tmp, &path))
        .with_context(|| format!("write {}", path.display()))?;
    Ok(Pushed { path, receipt, ok: notice_ok })
}

#[allow(clippy::too_many_arguments)]
async fn push_inner(
    archive: &Archive,
    bundle_path: &Path,
    grant: &Value,
    rid: &str,
    source_name: &str,
    host: &HostKey,
    sealed_at: Option<&str>,
    extra: &Value,
    receipt: &mut Value,
) -> Result<()> {
    if !bundle_path.is_file() {
        // the collector's own account of it, from live/coverage.json (`archive`), so a bundle
        // that was never written says why in the receipt and the state record
        let run = bundle_path.parent().and_then(Path::parent).unwrap_or(bundle_path);
        let coverage = openswarm_collector::source::read_json(
            &run.join(openswarm_collector::collector::LIVE_DIR)
                .join(openswarm_collector::collector::COVERAGE),
        );
        let outcome = coverage.as_ref().map(|c| c["archive"].clone()).unwrap_or(Value::Null);
        receipt["collector"] = outcome.clone();
        match (outcome["state"].as_str(), outcome["error"].as_str()) {
            (Some("failed"), Some(why)) => {
                bail!("no bundle at {}: collector: {why}", bundle_path.display())
            }
            (Some(state), _) => {
                bail!("no bundle at {}: collector archive state {state}", bundle_path.display())
            }
            _ => bail!("no bundle at {} and no coverage.json saying why", bundle_path.display()),
        }
    }
    let (digest, size) = digest_file(bundle_path).context("digest the bundle")?;
    receipt["size"] = size.into();
    receipt["digest"] = digest.clone().into();
    if size > MAX_PUT {
        bail!("too-large: {size} bytes is over the single-PUT limit of {MAX_PUT}");
    }
    let url = grant["url"].as_str().ok_or_else(|| anyhow!("the grant names no upload URL"))?;
    let method: Method = grant["method"].as_str().unwrap_or("PUT").parse().unwrap_or(Method::PUT);
    let mut headers: Vec<(String, String)> = grant["headers"]
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(k, v)| v.as_str().map(|v| (k.clone(), v.to_string())))
        .collect();
    headers.push(("content-length".into(), size.to_string()));
    let mut etag = None;
    let mut last = None;
    for attempt in 0..ATTEMPTS {
        if attempt > 0 {
            tokio::time::sleep(archive.backoff * (1 << (attempt - 1))).await;
        }
        let body = file_body(bundle_path, size);
        match archive.once(method.clone(), url, &headers, body, PUT_TIMEOUT).await {
            Ok((status, h, _)) if status == 200 || status == 201 => {
                etag = h.get(hyper::header::ETAG).and_then(|v| v.to_str().ok()).map(String::from);
                last = None;
                break;
            }
            Ok((status, _, _)) if (400..500).contains(&status) => {
                bail!("PUT: HTTP {status} (an expired grant is 401 or 403)");
            }
            Ok((status, _, _)) => last = Some(anyhow!("PUT: HTTP {status}")),
            Err(e) => last = Some(e),
        }
    }
    if let Some(e) = last {
        return Err(e);
    }
    receipt["etag"] = etag.into();
    receipt["pushed_at"] = rfc3339(now_s()).into();
    // the sealed notice, with the grant's own credential
    let notice_url =
        grant["notice"]["url"].as_str().ok_or_else(|| anyhow!("the grant names no notice URL"))?;
    let mut notice_headers: Vec<(String, String)> = grant["notice"]["headers"]
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(k, v)| v.as_str().map(|v| (k.clone(), v.to_string())))
        .collect();
    notice_headers.push(("content-type".into(), "application/json".into()));
    let mut body = json!({
        "rid": rid,
        "source_name": source_name,
        "target": host.target,
        "lease": host.lease,
        "state": "sealed",
        "digest": digest,
        "size": size,
        "object_key": receipt["object_key"],
        "sealed_at": sealed_at,
    });
    if let Some(b) = extra.get("backfill") {
        body["backfill"] = b.clone();
    }
    // a partial bundle says so (§5.3, additive, #8 A13), from the bundle's own table: the service
    // labels the run and keeps it out of its seal-to-secured lag
    if let Ok(table) = bundle::read_table(bundle_path) {
        let label = bundle::Label::of_table(&table);
        if label.partial {
            body["partial"] = true.into();
            body["failure_kind"] = label.failure.map(|f| f.kind).into();
        }
    }
    let (status, reply) =
        archive.json_with(Method::POST, notice_url, &notice_headers, &body).await?;
    match status {
        202 | 409 => {
            receipt["notice"] = status.into();
            if status == 409 &&
                let Some(stored) = reply["digest"].as_str() &&
                stored != digest
            {
                receipt["notice"] = format!("failed: 409, the service holds {stored}").into();
                bail!("the service already holds {rid} under {stored}");
            }
            Ok(())
        }
        _ => {
            receipt["notice"] = format!("failed: notice HTTP {status}").into();
            bail!("notice: HTTP {status} {}", reply["detail"].as_str().unwrap_or(""))
        }
    }
}

/// `openswarm archive has --url URL --target T --lease L`: the gate's answer (§5.4), as JSON, with
/// the controller token from `token_env`. Exit 0 when `ok`, 1 otherwise.
pub async fn has_cli(url: &str, target: &str, lease: &str, token_env: &str) -> Result<i32> {
    let token = std::env::var(token_env)
        .ok()
        .filter(|t| !t.trim().is_empty())
        .ok_or_else(|| anyhow!("{token_env} is not set"))?;
    let a = Archive::new(url.to_string(), token.trim().to_string(), true)?;
    let v = a.has(&HostKey { target: target.into(), lease: lease.into() }).await?;
    println!("{v}");
    Ok(if v["ok"] == true { 0 } else { 1 })
}

/// What a development run started in the background at its plan (§5.1 to §5.3): the host's
/// registration, the planned notice and, when archiving, the grant.
pub struct Announced {
    tasks: Vec<tokio::task::JoinHandle<()>>,
    grant: Option<tokio::task::JoinHandle<Result<Value>>>,
}

impl Announced {
    /// Wait for the background calls to end (bounded), for a run that opted out.
    pub async fn finish(mut self) {
        for t in self.tasks.drain(..) {
            bounded(t).await;
        }
        if let Some(g) = self.grant.take() {
            bounded(g).await;
        }
    }
}

/// Wait at most [`ANNOUNCE_WAIT`] for a background call; one still running then is aborted, so no
/// announcement outlives the run that owns it. `None` when it did not finish.
async fn bounded<T>(mut task: tokio::task::JoinHandle<T>) -> Option<T> {
    match tokio::time::timeout(ANNOUNCE_WAIT, &mut task).await {
        Ok(r) => r.ok(),
        Err(_) => {
            task.abort();
            None
        }
    }
}

/// Register this machine, announce the run as planned (with `archive: false` when it opted out)
/// and, when `archives`, ask the grant: every call retried, none awaited here.
pub fn announce(
    a: Archive,
    host: &HostKey,
    rid: &str,
    source_name: &str,
    spec: &SwarmSpec,
    spec_text: &str,
    archives: bool,
) -> Announced {
    let now = rfc3339(now_s());
    let controller = host.lease.clone();
    let mut details = json!({"region": null, "size": null, "kit": null, "controller": controller, "started_at": now});
    if let Some(address) = dev_address() {
        details["address"] = address;
    }
    let (a1, h1) = (a.clone(), host.clone());
    let register = tokio::spawn(async move {
        if let Err(e) = a1.register(&h1, &details).await {
            eprintln!("openswarm run: archive: register {}: {e:#} (the run goes on)", h1.key());
        }
    });
    let mut notice = json!({
        "rid": rid,
        "source_name": source_name,
        "target": host.target,
        "lease": host.lease,
        "world": spec.world.name,
        "agents": spec.agents.count,
        "spec_digest": spec_digest(spec_text),
    });
    if let Some(secs) = duration_secs(spec.world.duration_s) {
        notice["duration_secs"] = secs.into();
    }
    let a2 = a.clone();
    let planned = tokio::spawn(async move {
        if let Err(e) = a2.planned(notice, archives).await {
            eprintln!("openswarm run: archive: planned notice: {e:#} (the run goes on)");
        }
    });
    let grant = archives.then(|| {
        let (a3, h3, r3) = (a.clone(), host.clone(), rid.to_string());
        // no lease TTL on a development run: the plan time plus 24 h (§5.2)
        let expires = rfc3339(now_s() + 24 * 3600);
        tokio::spawn(async move { a3.grant(&h3, &r3, &expires).await })
    });
    Announced { tasks: vec![register, planned], grant }
}

/// How long to wait for another collector (one already following the run) to write the bundle.
const BUNDLE_WAIT: Duration = Duration::from_secs(120);

/// After the seal of a development run with archiving on: the bundle (this process runs the
/// collector once; when another collector holds `live/`, it waits for that one's bundle), then
/// the push and the sealed notice. Every outcome is printed; nothing here changes the run's
/// result.
pub async fn after_seal(
    a: &Archive,
    host: &HostKey,
    run: &Path,
    rid: &str,
    source_name: &str,
    mut announced: Announced,
) {
    for t in announced.tasks.drain(..) {
        bounded(t).await;
    }
    let grant = match announced.grant.take() {
        Some(g) => bounded(g).await.and_then(Result::ok),
        None => None,
    };
    // asked again at the seal when the first ask failed (§5.2)
    let grant = match grant {
        Some(g) => g,
        None => match a.grant(host, rid, &rfc3339(now_s() + 24 * 3600)).await {
            Ok(g) => g,
            Err(e) => {
                eprintln!("openswarm run: archive: no grant: {e:#}; the bundle stays on this machine and the gate reports it");
                return;
            }
        },
    };
    let bundle_path = bundle::path(run);
    if !bundle_path.is_file() {
        // the run has ended, sealed or not: one pass, and a run whose seal step never wrote its
        // manifest is packed partial (#8 A13)
        let r = run.to_path_buf();
        let built = tokio::task::spawn_blocking(move || {
            openswarm_collector::finish(&r, None, openswarm_collector::Archive::Plan)
        })
        .await;
        match built {
            Ok(Ok(ran)) if ran.bundle.is_some() => {}
            Ok(Err(openswarm_collector::Error::Locked(_))) => {
                // another collector follows this run and bundles at its seal
                let until = std::time::Instant::now() + BUNDLE_WAIT;
                while !bundle_path.is_file() && std::time::Instant::now() < until {
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
            }
            Ok(Ok(_)) => eprintln!("openswarm run: archive: the collector wrote no bundle"),
            Ok(Err(e)) => eprintln!("openswarm run: archive: collector: {e}"),
            Err(e) => eprintln!("openswarm run: archive: collector task: {e}"),
        }
    }
    let sealed_at = bundle_time(run);
    match push(a, run, &grant, rid, source_name, host, sealed_at.as_deref()).await {
        Ok(p) => eprintln!(
            "openswarm run: archive: {} ({} bytes, {}) notice {}",
            p.receipt["object_key"].as_str().unwrap_or(""),
            p.receipt["size"],
            p.receipt["digest"].as_str().unwrap_or("no digest"),
            p.receipt["notice"]
        ),
        Err(e) => eprintln!("openswarm run: archive: push: {e:#}"),
    }
}

/// The sealed notice's `sealed_at` (§5.3): the run's seal time from its row, or, for a run that
/// never sealed and was packed partial (#8 A13), the pack time the collector recorded in
/// `live/coverage.json` (`archive.at`), the instant every bundle member's mtime carries.
pub(crate) fn bundle_time(run: &Path) -> Option<String> {
    let live = run.join(openswarm_collector::collector::LIVE_DIR);
    let read = |f: &str| openswarm_collector::source::read_json(&live.join(f));
    read(openswarm_collector::collector::ROW)
        .and_then(|r| r["sealed"].as_i64())
        .or_else(|| read(openswarm_collector::collector::COVERAGE)?["archive"]["at"].as_i64())
        .map(|ms| rfc3339((ms / 1000).max(0) as u64))
}

/// `openswarm archive push RUN --grant FILE`: the host side of §5.3. Exit 0 when the notice was
/// accepted or already held, 1 otherwise; `push.json` is printed either way when written.
pub async fn push_cli(run: &Path, grant_file: &Path) -> Result<i32> {
    let text = std::fs::read_to_string(grant_file)
        .with_context(|| format!("read {}", grant_file.display()))?;
    let g: Value = serde_json::from_str(&text).context("the grant file is not JSON")?;
    let rid = g["rid"].as_str().ok_or_else(|| anyhow!("the grant file names no rid"))?;
    let host = HostKey {
        target: g["target"].as_str().unwrap_or(DEV_TARGET).to_string(),
        lease: g["lease"].as_str().unwrap_or("local").to_string(),
    };
    let source_name = g["sourceName"]
        .as_str()
        .map(String::from)
        .or_else(|| run.file_name().map(|n| n.to_string_lossy().into_owned()))
        .unwrap_or_default();
    let grant = if g["grant"].is_object() { g["grant"].clone() } else { g.clone() };
    // the host holds no controller token: the grant's own credential is all the push needs
    let a = Archive::new(
        grant["notice"]["url"].as_str().unwrap_or("http://127.0.0.1").to_string(),
        String::new(),
        true,
    )?;
    let sealed_at = bundle_time(run);
    let p = push(&a, run, &grant, rid, &source_name, &host, sealed_at.as_deref()).await?;
    println!("{}", p.receipt);
    Ok(if p.ok { 0 } else { 1 })
}

#[cfg(test)]
pub(crate) mod tests {
    use std::{
        io::{BufRead as _, BufReader},
        process::{Child, Command, Stdio},
    };

    use super::*;

    /// `tests/archive_stub.py` on a free loopback port, with its own state directory, killed on
    /// drop.
    pub(crate) struct Stub {
        child: Child,
        url: String,
        pub(crate) dir: PathBuf,
    }

    impl Stub {
        pub(crate) fn start(name: &str) -> Stub {
            let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").join("../..");
            let script =
                repo.join("tests/archive_stub.py").canonicalize().expect("tests/archive_stub.py");
            let dir =
                std::env::temp_dir().join(format!("osw-archive-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let mut child = Command::new("python3")
                .arg("-I")
                .arg(&script)
                .args([
                    "--state",
                    dir.to_str().unwrap(),
                    "--token",
                    "test-controller-token",
                    "--port",
                    "0",
                ])
                .stdout(Stdio::piped())
                .stderr(Stdio::inherit())
                .spawn()
                .expect("python3 tests/archive_stub.py");
            let mut line = String::new();
            BufReader::new(child.stdout.take().unwrap()).read_line(&mut line).unwrap();
            let v: Value = serde_json::from_str(&line).expect("the stub's ready line");
            Stub { child, url: v["url"].as_str().unwrap().to_string(), dir }
        }

        pub(crate) fn client(&self) -> Archive {
            let mut a =
                Archive::new(self.url.clone(), "test-controller-token".into(), true).unwrap();
            a.backoff = Duration::from_millis(5);
            a
        }

        pub(crate) async fn admin(&self, path: &str, body: Option<Value>) -> Value {
            let a = self.client();
            let base = self.url.trim_end_matches("/v1").to_string();
            let (method, b) = match body {
                Some(b) => (
                    Method::POST,
                    Full::new(Bytes::from(b.to_string())).map_err(io::Error::other).boxed(),
                ),
                None => (Method::GET, Full::new(Bytes::new()).map_err(io::Error::other).boxed()),
            };
            let (_, _, bytes) =
                a.once(method, &format!("{base}{path}"), &[], b, REQUEST_TIMEOUT).await.unwrap();
            serde_json::from_slice(&bytes).unwrap()
        }
    }

    impl Drop for Stub {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    const BASE: &str = "name = \"m\"\n[world]\nname = \"market\"\n[agents]\ncount = 2\nclient = \"scripted\"\n[sandbox]\nkind = \"process\"\nreason = \"test\"\n";

    #[test]
    fn the_policy_follows_the_spec_the_flag_and_the_environment() {
        let var = "OSW_TEST_ARCHIVE_TOKEN";
        let unset = |_: &str| None;
        let set = |v: &str| (v == var).then(|| "  tok  ".to_string());
        let off = SwarmSpec::from_toml(BASE).unwrap();
        assert!(matches!(Archive::policy_with(&off, false, unset).unwrap(), Policy::Off));
        assert!(Archive::policy(&off, false).unwrap().plan_block().is_none(), "no block, no key");
        let on = SwarmSpec::from_toml(&format!(
            "{BASE}[archive]\nenabled = true\nurl = \"http://127.0.0.1:1/v1\"\ntoken_env = \"{var}\"\nbodies = false\n"
        ))
        .unwrap();
        let e = Archive::policy_with(&on, false, unset).unwrap_err().to_string();
        assert!(e.contains(var) && e.contains("--no-archive"), "{e}");
        let p = Archive::policy_with(&on, false, set).unwrap();
        assert!(p.archives() && p.client().is_some());
        assert_eq!(
            p.plan_block().unwrap(),
            json!({"enabled": true, "bodies": false, "url": "http://127.0.0.1:1/v1"})
        );
        let p = Archive::policy_with(&on, true, set).unwrap();
        assert!(!p.archives() && matches!(p, Policy::OptedOut(_)));
        assert_eq!(
            p.plan_block().unwrap(),
            json!({"enabled": false, "url": "http://127.0.0.1:1/v1"})
        );
        let disabled =
            SwarmSpec::from_toml(&format!("{BASE}[archive]\nenabled = false\n")).unwrap();
        assert!(matches!(Archive::policy(&disabled, false).unwrap(), Policy::Off));
        assert_eq!(rfc3339(1_792_161_000), "2026-10-16T14:30:00Z");
        let h = HostKey::dev();
        assert_eq!(h.target, "dev");
        assert!(
            !h.lease.is_empty() &&
                h.lease.bytes().all(|b| b.is_ascii_lowercase() ||
                    b.is_ascii_digit() ||
                    b == b'.' ||
                    b == b'-'),
            "{}",
            h.lease
        );
    }

    /// §5.1 `address` and §5.3 `duration_secs`, the archiver's pull fallback inputs: a development
    /// run's announcement registers this machine's name on port 22 and announces the world's
    /// duration rounded up; the stub keeps both.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_announcement_carries_the_address_and_the_duration() {
        assert_eq!(
            [90.0, 0.25, f64::NAN, -1.0].map(duration_secs),
            [Some(90), Some(1), None, None]
        );
        let stub = Stub::start("announce");
        let host = HostKey { target: "dev".into(), lease: "announce-host".into() };
        let spec = SwarmSpec::from_toml(
            &BASE.replace("name = \"market\"\n", "name = \"market\"\nduration_s = 59.5\n"),
        )
        .unwrap();
        let rid = "01M52HXAJ0BRMJXDQH542GA5Z9";
        announce(stub.client(), &host, rid, "r1017-090000", &spec, BASE, false).finish().await;
        let state = stub.admin("/admin/state", None).await;
        assert_eq!(state["runs"][rid]["duration_secs"], 60, "{state}");
        assert_eq!(state["runs"][rid]["archive"], false);
        let address = &state["hosts"]["dev/announce-host"]["address"];
        assert_eq!(Some(address.clone()), dev_address(), "{state}");
        assert_eq!(address["port"], 22);
    }

    /// ARCHIVE_CONTRACT.md §5.1 to §5.4 against the stub, with a real bundle: register (201, then
    /// 200), the planned notice (202), the grant (201, a notice credential that is not the
    /// controller's token), the push (PUT, then the sealed notice 202), the gate (ok, the rid
    /// secured), a second push (409, still a success), and the host-side `archive push` verb.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_dev_run_registers_pushes_notifies_and_passes_the_gate() {
        let stub = Stub::start("flow");
        let a = stub.client();
        let host = HostKey { target: "dev".into(), lease: "test-host".into() };
        assert_eq!(
            a.register(&host, &json!({"controller": "dev-mac", "started_at": rfc3339(now_s())}))
                .await
                .unwrap(),
            201
        );
        assert_eq!(a.register(&host, &json!({})).await.unwrap(), 200);
        // a sealed run with its bundle, from the collector's fixture
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../crates/openswarm-collector/tests/fixtures/nanocodex-5-60s");
        let run = stub.dir.join("runs").join("nanocodex-5-60s");
        std::fs::create_dir_all(&run).unwrap();
        for e in std::fs::read_dir(&fixture).unwrap() {
            let e = e.unwrap();
            std::fs::copy(e.path(), run.join(e.file_name())).unwrap();
        }
        let ran = openswarm_collector::run(
            &run,
            None,
            true,
            Duration::from_secs(5),
            openswarm_collector::Archive::On(Default::default()),
        )
        .unwrap();
        let bundle_file = ran.bundle.expect("a bundle");
        let rid = openswarm_collector::source::read_json(&run.join("live/row.json")).unwrap()
            ["rid"]
            .as_str()
            .unwrap()
            .to_string();
        let notice = json!({"rid": rid, "source_name": "nanocodex-5-60s", "target": "dev", "lease": "test-host", "world": "commons", "agents": 5, "spec_digest": spec_digest("x")});
        assert_eq!(a.planned(notice.clone(), true).await.unwrap(), 202);
        assert_eq!(a.planned(notice, true).await.unwrap(), 202, "a repeat is 202");
        let gate = a.has(&host).await.unwrap();
        assert_eq!(
            (gate["ok"].as_bool(), gate["missing"].as_array().map(Vec::len)),
            (Some(false), Some(1))
        );
        let grant = a.grant(&host, &rid, &rfc3339(now_s() + 3600)).await.unwrap();
        assert_eq!(grant["method"], "PUT");
        assert_eq!(grant["store"]["key"], format!("inbox/dev/test-host/{rid}.tar.zst"));
        let cred = grant["notice"]["headers"]["authorization"].as_str().unwrap();
        assert!(cred.starts_with("Bearer ") && !cred.contains("test-controller-token"));
        let (digest, size) = digest_file(&bundle_file).unwrap();
        let pushed =
            push(&a, &run, &grant, &rid, "nanocodex-5-60s", &host, Some("2026-10-16T15:12:40Z"))
                .await
                .unwrap();
        assert!(pushed.ok, "{}", pushed.receipt);
        assert_eq!(pushed.receipt["notice"], 202);
        assert_eq!(
            (pushed.receipt["digest"].as_str(), pushed.receipt["size"].as_u64()),
            (Some(digest.as_str()), Some(size))
        );
        assert!(
            pushed.receipt["etag"].as_str().is_some() &&
                pushed.receipt["pushed_at"].as_str().is_some()
        );
        assert_eq!(pushed.path, run.join("archive").join(PUSH_JSON));
        let on_disk: Value = serde_json::from_slice(&std::fs::read(&pushed.path).unwrap()).unwrap();
        assert_eq!(on_disk, pushed.receipt);
        let gate = a.has(&host).await.unwrap();
        assert_eq!(gate["ok"], true);
        assert_eq!(gate["secured"], json!([rid]));
        // again: the service already holds it, which is not a failure
        let again = push(&a, &run, &grant, &rid, "nanocodex-5-60s", &host, None).await.unwrap();
        assert!(again.ok && again.receipt["notice"] == 409, "{}", again.receipt);
        // the host side: a grant file, no controller token
        let grant_file = stub.dir.join("archive.json");
        std::fs::write(&grant_file, json!({"schema": "openswarm.archive-grant/1", "rid": rid, "sourceName": "nanocodex-5-60s", "target": "dev", "lease": "test-host", "grant": grant}).to_string()).unwrap();
        assert_eq!(push_cli(&run, &grant_file).await.unwrap(), 0);
        // what the stub saw: every route of the contract, nothing else
        let seen = stub.admin("/admin/requests", None).await;
        let paths: Vec<String> = seen["requests"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| format!("{} {}", r["method"].as_str().unwrap(), r["path"].as_str().unwrap()))
            .collect();
        for want in ["POST /v1/hosts", "POST /v1/runs", "POST /v1/uploads", "GET /v1/archive/has"] {
            assert!(paths.iter().any(|p| p == want), "{want} in {paths:?}");
        }
        assert!(paths.iter().any(|p| p.starts_with("PUT /blob/inbox/dev/test-host/")), "{paths:?}");
    }

    /// #8 A13 against the stub: a run killed mid-play (no manifest, no replay, no final state)
    /// that was planned with archiving on is packed at its end (`collector --final`), labelled
    /// `partial` (`unsealed`); the host-side `archive push` PUTs it and posts the sealed notice,
    /// with the pack time as `sealed_at`; the gate then lists the rid as secured. The host's
    /// `archiveIdle` is false from the plan until the upload is confirmed, then true.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_run_killed_mid_play_is_pushed_as_a_partial_bundle() {
        let stub = Stub::start("partial");
        let a = stub.client();
        let host = HostKey { target: "dev".into(), lease: "partial-host".into() };
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../crates/openswarm-collector/tests/fixtures/nanocodex-5-60s");
        let runs = stub.dir.join("runs");
        let run = runs.join("nanocodex-5-60s");
        std::fs::create_dir_all(&run).unwrap();
        for e in std::fs::read_dir(&fixture).unwrap() {
            let e = e.unwrap();
            std::fs::copy(e.path(), run.join(e.file_name())).unwrap();
        }
        // killed mid-play: the seal step never ran
        for f in ["manifest.json", "replay.json", "final.json"] {
            std::fs::remove_file(run.join(f)).unwrap();
        }
        // the run's plan with `[archive]` on, as `openswarm run` writes it (the fixture predates
        // plan.json: its synthesized plan, plus the block)
        let mut plan =
            openswarm_collector::plan::read(&run, openswarm_collector::source::Layout::Dev)
                .unwrap()
                .v;
        plan["archive"] = json!({"enabled": true, "bodies": true});
        plan["rid"] = "01M52HXAJ0BRMJXDQH542GA5Y7".into();
        std::fs::write(run.join("plan.json"), plan.to_string()).unwrap();
        assert!(!openswarm_provider::archive_idle(&runs), "planned with archiving on");
        // the plan turns archiving on, as on a host
        let ran =
            openswarm_collector::finish(&run, None, openswarm_collector::Archive::Plan).unwrap();
        assert_eq!(ran.end, None, "never sealed");
        let bundle_file = ran.bundle.expect("a partial bundle");
        let table: Value = {
            let tar = bundle::read_tar(&bundle_file).unwrap();
            let members = openswarm_collector::tar::untar(&tar).unwrap();
            let (_, b) = members.iter().find(|(n, _)| n == bundle::TABLE).unwrap();
            serde_json::from_slice(b).unwrap()
        };
        assert_eq!(
            (&table["partial"], &table["failure"]["kind"]),
            (&json!(true), &json!("unsealed"))
        );
        let rid = table["rid"].as_str().unwrap().to_string();
        assert_eq!(rid, "01M52HXAJ0BRMJXDQH542GA5Y7", "the plan's minted rid");
        assert!(!openswarm_provider::archive_idle(&runs), "packed, not pushed");
        let notice = json!({"rid": rid, "source_name": "nanocodex-5-60s", "target": "dev", "lease": "partial-host", "world": "commons", "agents": 5, "spec_digest": spec_digest("x")});
        assert_eq!(a.planned(notice, true).await.unwrap(), 202);
        let grant = a.grant(&host, &rid, &rfc3339(now_s() + 3600)).await.unwrap();
        let grant_file = stub.dir.join("archive.json");
        std::fs::write(&grant_file, json!({"schema": "openswarm.archive-grant/1", "rid": rid, "sourceName": "nanocodex-5-60s", "target": "dev", "lease": "partial-host", "grant": grant}).to_string()).unwrap();
        assert_eq!(push_cli(&run, &grant_file).await.unwrap(), 0);
        let receipt: Value =
            serde_json::from_slice(&std::fs::read(run.join("archive").join(PUSH_JSON)).unwrap())
                .unwrap();
        assert_eq!(receipt["notice"], 202, "{receipt}");
        assert_eq!(receipt["digest"], digest_file(&bundle_file).unwrap().0);
        let state = stub.admin("/admin/state", None).await;
        let at_s = table["failure"]["atMs"].as_u64().unwrap() / 1000;
        assert_eq!(state["runs"][&rid]["sealed_at"], rfc3339(at_s), "the pack time: {state}");
        assert_eq!(
            (&state["runs"][&rid]["partial"], &state["runs"][&rid]["failure_kind"]),
            (&json!(true), &json!("unsealed")),
            "the sealed notice labels a partial bundle: {state}"
        );
        let gate = a.has(&host).await.unwrap();
        assert_eq!((&gate["ok"], &gate["secured"]), (&json!(true), &json!([rid])), "{gate}");
        assert!(openswarm_provider::archive_idle(&runs), "the upload is confirmed");
    }

    /// With the service unreachable, a notice fails after the retries and push.json says so; a
    /// grant that expired makes the PUT a 401, reported as failed and never retried as a 5xx.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_failed_push_is_written_down_and_never_panics() {
        let stub = Stub::start("down");
        let a = stub.client();
        let host = HostKey { target: "dev".into(), lease: "down-host".into() };
        let run = stub.dir.join("runs").join("r");
        std::fs::create_dir_all(run.join("archive")).unwrap();
        let grant =
            a.grant(&host, "01M52HXAJ0BRMJXDQH542GA5Y2", &rfc3339(now_s() + 3600)).await.unwrap();
        // no bundle yet: failed, with the reason
        let p =
            push(&a, &run, &grant, "01M52HXAJ0BRMJXDQH542GA5Y2", "r", &host, None).await.unwrap();
        assert!(
            !p.ok && p.receipt["notice"].as_str().unwrap().starts_with("failed: no bundle"),
            "{}",
            p.receipt
        );
        std::fs::write(run.join("archive/bundle.tar.zst"), b"not really zstd but bytes").unwrap();
        // the API down: the PUT still lands in the store, the notice fails after its retries
        stub.admin("/admin/api", Some(json!({"up": false}))).await;
        let p =
            push(&a, &run, &grant, "01M52HXAJ0BRMJXDQH542GA5Y2", "r", &host, None).await.unwrap();
        assert!(
            !p.ok && p.receipt["notice"].as_str().unwrap().starts_with("failed:"),
            "{}",
            p.receipt
        );
        assert!(p.receipt["etag"].as_str().is_some(), "the PUT itself succeeded: {}", p.receipt);
        assert!(a.has(&host).await.is_err(), "unreachable");
        stub.admin("/admin/api", Some(json!({"up": true}))).await;
        let p =
            push(&a, &run, &grant, "01M52HXAJ0BRMJXDQH542GA5Y2", "r", &host, None).await.unwrap();
        assert!(p.ok, "{}", p.receipt);
    }

    /// An owned server that answers every connection with 200 headers and `body`, then holds
    /// the connection open without sending the rest (a stalled body when `length` exceeds it).
    /// Aborting the returned task drops every connection.
    async fn stalling_server(
        length: usize,
        body: Vec<u8>,
    ) -> (String, tokio::task::JoinHandle<()>) {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        // one task per connection, each answering one request (`connection: close`, so a client
        // that read a whole body never sends a second request on it)
        let server = tokio::spawn(async move {
            let mut held = tokio::task::JoinSet::new();
            while let Ok((mut conn, _)) = listener.accept().await {
                let body = body.clone();
                held.spawn(async move {
                    let mut buf = [0u8; 4096];
                    let _ = conn.read(&mut buf).await;
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nconnection: close\r\ncontent-type: \
                         application/json\r\ncontent-length: {length}\r\n\r\n"
                    );
                    let _ = conn.write_all(head.as_bytes()).await;
                    let _ = conn.write_all(&body).await;
                    // hold the connection open until the server is aborted
                    std::future::pending::<()>().await;
                });
            }
        });
        (url, server)
    }

    /// #8 6229154631, "response bodies escaping the request deadline and lacking a byte cap":
    /// headers then a stalled body end at the request deadline (every attempt, then the error),
    /// and a body longer than [`MAX_REPLY`] is refused, never buffered whole.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn response_bodies_never_escape_the_request_deadline_and_have_a_byte_cap() {
        let (url, server) = stalling_server(100, b"{".to_vec()).await;
        let mut a = Archive::new(url, "t".into(), true).unwrap();
        a.backoff = Duration::from_millis(5);
        a.request_timeout = Duration::from_millis(200);
        let host = HostKey { target: "dev".into(), lease: "stall".into() };
        let began = std::time::Instant::now();
        let e = a.has(&host).await.expect_err("a stalled body is no answer");
        let took = began.elapsed();
        assert!(format!("{e:#}").contains("timed out"), "{e:#}");
        // five attempts of 200 ms and 5+10+20+40 ms of backoff; generous for a loaded machine
        assert!(took < Duration::from_secs(3), "the stalled body held the caller {took:?}");
        server.abort();

        let big = vec![b' '; MAX_REPLY + 1];
        let (url, server) = stalling_server(big.len(), big).await;
        let mut a = Archive::new(url, "t".into(), true).unwrap();
        a.backoff = Duration::from_millis(5);
        a.request_timeout = Duration::from_secs(10);
        let began = std::time::Instant::now();
        let e = a.has(&host).await.expect_err("an oversized body is no answer");
        assert!(format!("{e:#}").contains("read the reply"), "{e:#}");
        // refused at the cap on every attempt, never after a deadline
        assert!(began.elapsed() < Duration::from_secs(5), "{:?}", began.elapsed());
        server.abort();
    }
}
