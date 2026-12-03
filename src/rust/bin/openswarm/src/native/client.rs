//! The controller's typed clients, one per endpoint of the identity matrix
//! (RUST_SERVICE_COMPOSITION.md). Every client authenticates the server's kernel UID through
//! `openswarm-service-auth` before any application byte, and every verb is bounded.
//!
//! - [`UdsCall`] is the peer-checked one-shot HTTP call: root's `uds::call_checked`. The legacy
//!   development `uds::call` is never used for a native run.
//! - The lifecycle helper client is [`super::lifecycle::HelperClient`] over the helper's own wire
//!   types (`openswarm.lifecycle.v1`).
//! - [`GatewayAdminHttp`] speaks the gateway administration routes: `GET /status` returns C3's
//!   ledger [`Summary`] (the `ledger::verify` result, field names as `ledger.json`), and `POST
//!   /stop-admission` stops model admission. No model forwarding exists here.
//! - [`WitnessVerify`] is `openswarm_witness::client::WitnessClient` (`openswarm.witness.v1`,
//!   four-byte big-endian length-prefixed strict JSON, peer check before any byte) on the
//!   coordinator's `witness-verify` socket: `status` and `verdict`, nothing else.
//! - [`CheckedWorldControl`] speaks the donor control routes (`/control/open`, `/control/state`,
//!   `/control/close`).

use std::{path::Path, sync::Arc, time::Duration};

use openswarm_sandbox::BoxFut;
use openswarm_service_auth::ExpectedPeer;
use serde::Serialize;
use serde_json::Value;
use thiserror::Error;

use super::{
    descriptor::{Digest, RecipeRole},
    lifecycle::RootFact,
};

/// Peer-checked one-shot HTTP over a Unix socket: connect, authenticate the server's kernel UID
/// against `expected`, and only then send `method path body`; `(status, body)` within `limit`.
pub trait NativeCall: Send + Sync {
    fn call_checked<'a>(
        &'a self,
        sock: &'a Path,
        expected: ExpectedPeer,
        method: &'a str,
        path: &'a str,
        body: &'a str,
        limit: Duration,
    ) -> BoxFut<'a, Result<(u16, Vec<u8>), ClientError>>;
}

/// Root's `uds::call_checked`: no header or body byte before the peer check.
#[derive(Debug, Default, Clone, Copy)]
pub struct UdsCall;

impl NativeCall for UdsCall {
    fn call_checked<'a>(
        &'a self,
        sock: &'a Path,
        expected: ExpectedPeer,
        method: &'a str,
        path: &'a str,
        body: &'a str,
        limit: Duration,
    ) -> BoxFut<'a, Result<(u16, Vec<u8>), ClientError>> {
        Box::pin(async move {
            crate::uds::call_checked(sock, expected, method, path, body, limit).await.map_err(|e| {
                let auth =
                    e.chain().find_map(|c| c.downcast_ref::<openswarm_service_auth::AuthError>());
                match auth {
                    Some(openswarm_service_auth::AuthError::DeadlineElapsed) => {
                        ClientError::Deadline
                    }
                    Some(a) => ClientError::Peer(a.to_string()),
                    None if format!("{e:#}").contains("no answer within") => ClientError::Deadline,
                    None => ClientError::Peer(format!("{e:#}")),
                }
            })
        })
    }
}

/// Typed client failures. Messages carry no request bytes, secrets or private host paths.
#[derive(Debug, Error, Clone, PartialEq, Eq, Serialize)]
pub enum ClientError {
    /// The server refused the request (typed code from the helper protocol).
    #[error("refused")]
    Refused,
    /// A Witness refusal retains the bounded reason supplied by its typed protocol.
    #[error("witness refused {verb}: {why}")]
    WitnessRefused { verb: String, why: String },
    #[error("busy")]
    Busy,
    #[error("invalid request")]
    Invalid,
    /// The reply was lost; STATUS or STOP resolves it, never a second START.
    #[error("unknown outcome")]
    UnknownOutcome,
    #[error("cleanup incomplete")]
    CleanupIncomplete,
    #[error("storage failed")]
    StorageFailed,
    #[error("evidence incomplete")]
    EvidenceIncomplete,
    /// Peer authentication or connection failure before any application byte.
    #[error("peer: {0}")]
    Peer(String),
    /// The bounded deadline for this verb elapsed.
    #[error("deadline elapsed")]
    Deadline,
    /// An HTTP status the route does not define.
    #[error("unexpected status {0}")]
    Status(u16),
    #[error("malformed reply")]
    Malformed,
}

/// An opaque root-generated VM handle (32 lowercase hex characters, 128 bits).
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize)]
#[serde(transparent)]
pub struct VmHandle(String);

impl VmHandle {
    pub fn parse(s: &str) -> Result<Self, ClientError> {
        token(s).map(Self)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A controller-generated START request id, bound forever to its first recipe.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize)]
#[serde(transparent)]
pub struct StartId(String);

impl StartId {
    /// A fresh id from 16 random bytes.
    pub fn fresh() -> std::io::Result<Self> {
        let mut b = [0u8; 16];
        std::io::Read::read_exact(&mut std::fs::File::open("/dev/urandom")?, &mut b)?;
        Ok(Self(hex::encode(b)))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

fn token(s: &str) -> Result<String, ClientError> {
    if s.len() != 32 || !s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return Err(ClientError::Invalid);
    }
    Ok(s.to_owned())
}

/// STATUS and STOP select an owned handle or the START id that may still be creating it.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Selector {
    Handle(VmHandle),
    StartId(StartId),
}

/// The helper's retained lifecycle states.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum VmState {
    Registered,
    Starting,
    Running,
    Stopping,
    Stopped,
    Failed,
}

/// DESCRIBE: the frozen public metadata of a registered recipe.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct Described {
    pub recipe: Digest,
    pub role: RecipeRole,
    pub participant: String,
    pub image: Digest,
}

/// START: the handle after startup readback.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct Started {
    pub handle: VmHandle,
    pub state: VmState,
}

/// STATUS: bounded retained state.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct Status {
    pub state: VmState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub handle: Option<VmHandle>,
}

/// How a FACTS stream ended, if it did.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum FactsEnd {
    /// More pages may follow.
    Open,
    /// The guest's facts are complete (`survivors` seen by root).
    Complete,
    /// Root marked the evidence failed or missing; the guest was stopped.
    Failed,
}

/// FACTS: one bounded ordered page of root facts.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct FactsPage {
    pub facts: Vec<RootFact>,
    pub next: u64,
    pub end: FactsEnd,
}

/// STOP: host cleanup and guest-facts completeness are retained separately and never merged.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct StopReport {
    pub host_cleanup_proven: bool,
    pub guest_facts_complete: bool,
    pub readback: Vec<String>,
}

/// The lifecycle helper's typed verbs (RUST_LIFECYCLE.md "Local wire protocol"). Every future
/// is bounded by the implementation; dropping one never transfers resource ownership.
pub trait LifecycleClient: Send + Sync {
    fn describe<'a>(&'a self, recipe: &'a Digest) -> BoxFut<'a, Result<Described, ClientError>>;
    fn start<'a>(
        &'a self,
        recipe: &'a Digest,
        id: &'a StartId,
    ) -> BoxFut<'a, Result<Started, ClientError>>;
    fn status<'a>(&'a self, sel: &'a Selector) -> BoxFut<'a, Result<Status, ClientError>>;
    fn facts<'a>(
        &'a self,
        handle: &'a VmHandle,
        cursor: u64,
    ) -> BoxFut<'a, Result<FactsPage, ClientError>>;
    /// Normal-lane STOP on `control.sock`.
    fn stop<'a>(&'a self, sel: &'a Selector) -> BoxFut<'a, Result<StopReport, ClientError>>;
    /// Emergency-lane STOP on `stop.sock`; reserved capacity, STOP only.
    fn emergency_stop<'a>(
        &'a self,
        sel: &'a Selector,
    ) -> BoxFut<'a, Result<StopReport, ClientError>>;
}

/// The gateway owns both the detailed summary type and the status-envelope validator.
pub use openswarm_gateway::Summary;

/// Additional completion checks used by the native controller.
pub trait SummaryCompletion {
    fn reconciled_complete(&self) -> bool;
}

impl SummaryCompletion for Summary {
    fn reconciled_complete(&self) -> bool {
        // Unknown settlements do not refuse completion: the gateway charged each at its
        // reservation, and `reconciled` must say truthfully whether any exist.
        self.format_version == 2 &&
            self.complete &&
            self.reconciled == (self.unknown_settlements == 0) &&
            self.sealed &&
            self.spend_reconciled &&
            self.held_reservations == 0 &&
            self.uncertain_settlements == 0 &&
            self.budget_violations == 0 &&
            self.storage_failures == 0 &&
            !self.blocked
    }
}

/// Gateway administration: the ledger status and stop-admission only; no model forwarding.
pub trait GatewayAdmin: Send + Sync {
    fn status(&self) -> BoxFut<'_, Result<Summary, ClientError>>;
    fn stop_admission(&self) -> BoxFut<'_, Result<(), ClientError>>;
}

/// The gateway admin routes over a peer-checked [`NativeCall`].
pub struct GatewayAdminHttp {
    http: Http,
    run: String,
}

impl GatewayAdminHttp {
    pub fn new(
        call: Arc<dyn NativeCall>,
        sock: &Path,
        expected: ExpectedPeer,
        limit: Duration,
        run: &str,
    ) -> Self {
        Self { http: Http::new(call, sock, expected, limit), run: run.into() }
    }
}

impl GatewayAdmin for GatewayAdminHttp {
    fn status(&self) -> BoxFut<'_, Result<Summary, ClientError>> {
        Box::pin(async move {
            let v = self.http.json("GET", "/status", "").await?;
            let detail: Summary =
                serde_json::from_value(v["detail"].clone()).map_err(|_| ClientError::Malformed)?;
            if self.run.is_empty() || detail.run != self.run {
                return Err(ClientError::Malformed);
            }
            openswarm_gateway::from_status(&v).map_err(|e| match e {
                openswarm_gateway::LedgerError::NotSealed { .. } => ClientError::Busy,
                _ => ClientError::Malformed,
            })?;
            Ok(detail)
        })
    }

    fn stop_admission(&self) -> BoxFut<'_, Result<(), ClientError>> {
        Box::pin(async move { self.http.json("POST", "/stop-admission", "").await.map(|_| ()) })
    }
}

/// The Witness verification API (`openswarm.witness.v1`, coordinator side): `status` and
/// `verdict`. The world's append client and this one are the same `openswarm_witness::client::
/// WitnessClient`; no second client exists. `Ok(None)` from `verdict` means pending.
pub trait WitnessClient: Send + Sync {
    fn status(&self) -> BoxFut<'_, Result<openswarm_witness::Status, ClientError>>;
    fn verdict(&self) -> BoxFut<'_, Result<Option<openswarm_witness::Verdict>, ClientError>>;
}

/// The coordinator's verify client: `openswarm_witness::client::WitnessClient` on the registered
/// `witness-verify` socket, answered by the registered witness uid. Its calls are blocking
/// one-shot exchanges, so they run on the blocking pool.
pub struct WitnessVerify {
    socket: std::path::PathBuf,
    expected: ExpectedPeer,
}

impl WitnessVerify {
    pub fn new(socket: &Path, expected: ExpectedPeer) -> Self {
        Self { socket: socket.to_path_buf(), expected }
    }

    fn client(&self) -> Result<openswarm_witness::client::WitnessClient, ClientError> {
        openswarm_witness::client::WitnessClient::new(self.socket.clone(), self.expected)
            .map_err(witness_error)
    }
}

fn witness_error(e: openswarm_witness::WitnessError) -> ClientError {
    match e {
        openswarm_witness::WitnessError::Refused { verb, why } => {
            ClientError::WitnessRefused { verb: verb.into(), why }
        }
        other => ClientError::Peer(other.to_string()),
    }
}

impl WitnessClient for WitnessVerify {
    fn status(&self) -> BoxFut<'_, Result<openswarm_witness::Status, ClientError>> {
        Box::pin(async move {
            let c = self.client()?;
            tokio::task::spawn_blocking(move || c.status())
                .await
                .map_err(|e| ClientError::Peer(e.to_string()))?
                .map_err(witness_error)
        })
    }

    fn verdict(&self) -> BoxFut<'_, Result<Option<openswarm_witness::Verdict>, ClientError>> {
        Box::pin(async move {
            let c = self.client()?;
            tokio::task::spawn_blocking(move || c.verdict())
                .await
                .map_err(|e| ClientError::Peer(e.to_string()))?
                .map_err(witness_error)
        })
    }
}

/// Every client the drive needs.
#[derive(Clone)]
pub struct Clients {
    pub lifecycle: Arc<dyn LifecycleClient>,
    pub witness: Arc<dyn WitnessClient>,
    pub gateway: Arc<dyn GatewayAdmin>,
    pub world: Arc<dyn WorldControl>,
}

/// The world's state as its control API reports it.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct WorldState {
    pub open: bool,
    pub closed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub close_reason: Option<String>,
}

/// World control for this registered run: open, state, close. There is no agent action verb.
pub trait WorldControl: Send + Sync {
    fn open(&self) -> BoxFut<'_, Result<(), ClientError>>;
    fn state(&self) -> BoxFut<'_, Result<WorldState, ClientError>>;
    fn close<'a>(&'a self, why: &'a str) -> BoxFut<'a, Result<(), ClientError>>;
}

/// World control over a peer-checked [`NativeCall`] against the registered control socket.
pub struct CheckedWorldControl {
    http: Http,
}

impl CheckedWorldControl {
    pub fn new(
        call: Arc<dyn NativeCall>,
        sock: &Path,
        expected: ExpectedPeer,
        limit: Duration,
    ) -> Self {
        Self { http: Http::new(call, sock, expected, limit) }
    }
}

/// A world-control reply as the world server's core writes it (`control_state`, `open`, `close`):
/// `ok` must be `true`, and `state` must be one of the engine's `waiting`, `open` or `closed`.
/// Anything else is a refusal or a malformed reply, never a default.
fn world_reply(v: &Value) -> Result<WorldState, ClientError> {
    match v.get("ok").and_then(Value::as_bool) {
        Some(true) => {}
        Some(false) => return Err(ClientError::Refused),
        None => return Err(ClientError::Malformed),
    }
    let state = v.get("state").and_then(Value::as_str).ok_or(ClientError::Malformed)?;
    let (open, closed) = match state {
        "waiting" => (false, false),
        "open" => (true, false),
        "closed" => (false, true),
        _ => return Err(ClientError::Malformed),
    };
    let close_reason = match v.get("closeReason") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(_) => return Err(ClientError::Malformed),
    };
    Ok(WorldState { open, closed, close_reason })
}

impl WorldControl for CheckedWorldControl {
    fn open(&self) -> BoxFut<'_, Result<(), ClientError>> {
        Box::pin(async move {
            let v = self.http.json("POST", "/control/open", "").await?;
            world_reply(&v).map(|_| ())
        })
    }

    fn state(&self) -> BoxFut<'_, Result<WorldState, ClientError>> {
        Box::pin(async move { world_reply(&self.http.json("GET", "/control/state", "").await?) })
    }

    fn close<'a>(&'a self, why: &'a str) -> BoxFut<'a, Result<(), ClientError>> {
        Box::pin(async move {
            let body = serde_json::json!({ "why": why }).to_string();
            world_reply(&self.http.json("POST", "/control/close", &body).await?).map(|_| ())
        })
    }
}

/// One endpoint's bound JSON exchange: a 200 with a JSON body, or a typed error.
struct Http {
    call: Arc<dyn NativeCall>,
    sock: std::path::PathBuf,
    expected: ExpectedPeer,
    limit: Duration,
}

impl Http {
    fn new(
        call: Arc<dyn NativeCall>,
        sock: &Path,
        expected: ExpectedPeer,
        limit: Duration,
    ) -> Self {
        Self { call, sock: sock.to_path_buf(), expected, limit }
    }

    async fn json(&self, method: &str, path: &str, body: &str) -> Result<Value, ClientError> {
        let (status, bytes) = self
            .call
            .call_checked(&self.sock, self.expected, method, path, body, self.limit)
            .await?;
        if status != 200 {
            return Err(ClientError::Status(status));
        }
        serde_json::from_slice(&bytes).map_err(|_| ClientError::Malformed)
    }
}

#[cfg(test)]
pub(crate) mod fake_http {
    //! A fake HTTP/1.1 service over a Unix socket for the route clients: one request per
    //! connection, `connection: close`, scripted `(status, body)` by `(method, path)`.

    use std::{path::PathBuf, sync::Arc};

    use tokio::{io::AsyncWriteExt, net::UnixListener};

    pub type Routes = Arc<dyn Fn(&str, &str, &str) -> (u16, String) + Send + Sync>;

    pub struct FakeHttp {
        pub sock: PathBuf,
        dir: PathBuf,
        task: tokio::task::JoinHandle<()>,
    }

    impl FakeHttp {
        pub fn start(tag: &str, routes: Routes) -> Self {
            let dir = std::env::temp_dir().join(format!("osw-http-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let sock = dir.join("s.sock");
            let listener = UnixListener::bind(&sock).unwrap();
            let task = tokio::spawn(async move {
                loop {
                    let Ok((mut s, _)) = listener.accept().await else { return };
                    let routes = routes.clone();
                    tokio::spawn(async move {
                        let mut raw = Vec::new();
                        let mut buf = [0u8; 1024];
                        // read until the head ends, then the announced body
                        loop {
                            let Ok(n) = tokio::io::AsyncReadExt::read(&mut s, &mut buf).await
                            else {
                                return
                            };
                            if n == 0 {
                                break;
                            }
                            raw.extend_from_slice(&buf[..n]);
                            if let Some(end) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                                let head = String::from_utf8_lossy(&raw[..end]).into_owned();
                                let len = head
                                    .lines()
                                    .find_map(|l| {
                                        l.to_ascii_lowercase()
                                            .strip_prefix("content-length:")
                                            .map(|v| v.trim().parse::<usize>().unwrap())
                                    })
                                    .unwrap_or(0);
                                if raw.len() >= end + 4 + len {
                                    let body =
                                        String::from_utf8_lossy(&raw[end + 4..end + 4 + len])
                                            .into_owned();
                                    let mut words = head.split_whitespace();
                                    let (method, path) = (
                                        words.next().unwrap_or("").to_owned(),
                                        words.next().unwrap_or("").to_owned(),
                                    );
                                    let (status, reply) = routes(&method, &path, &body);
                                    let out = format!(
                                        "HTTP/1.1 {status} X\r\ncontent-length: {}\r\n\r\n{reply}",
                                        reply.len()
                                    );
                                    let _ = s.write_all(out.as_bytes()).await;
                                    let _ = s.shutdown().await;
                                    return;
                                }
                            }
                        }
                    });
                }
            });
            Self { sock, dir, task }
        }
    }

    impl Drop for FakeHttp {
        fn drop(&mut self) {
            self.task.abort();
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{fake_http::*, *};
    use openswarm_gateway::journal::AgentSummary;
    use std::collections::BTreeMap;

    fn summary(complete: bool) -> Summary {
        Summary {
            complete,
            reconciled: complete,
            sealed: complete,
            spend_reconciled: complete,
            journal_digest: complete.then(|| "a".repeat(64)),
            calls: 3,
            held_reservations: 0,
            unknown_settlements: 0,
            uncertain_settlements: 0,
            budget_violations: 0,
            storage_failures: 0,
            blocked: false,
            secrets_profile: "native".into(),
            format_version: 2,
            run: "run-1".into(),
            last_seq: 9,
            agents: BTreeMap::from([("agent-1".to_string(), AgentSummary { calls: 3, open: 0 })]),
        }
    }

    #[test]
    fn tokens_are_128_bit_hex() {
        let id = StartId::fresh().unwrap();
        assert_eq!(id.as_str().len(), 32);
        assert_eq!(VmHandle::parse("abc"), Err(ClientError::Invalid));
        assert_eq!(VmHandle::parse(&"G".repeat(32)), Err(ClientError::Invalid));
        assert!(VmHandle::parse(&"a".repeat(32)).is_ok());
    }

    #[test]
    fn the_summary_is_the_ledger_wire_contract() {
        let text = serde_json::to_string(&summary(true)).unwrap();
        assert_eq!(serde_json::from_str::<Summary>(&text).unwrap(), summary(true));
        assert!(serde_json::from_str::<Summary>(&text.replacen("{", r#"{"extra":1,"#, 1)).is_err());
        assert!(summary(true).reconciled_complete());
        assert!(!summary(false).reconciled_complete());
        for version in [1, 3] {
            let mut s = summary(true);
            s.format_version = version;
            assert!(!s.reconciled_complete(), "unsupported journal format {version}");
        }
        let mut s = summary(true);
        s.held_reservations = 1;
        assert!(
            !s.reconciled_complete(),
            "a complete flag with a held reservation is an assertion, not a reconciliation"
        );
        let mut s = summary(true);
        s.uncertain_settlements = 1;
        assert!(!s.reconciled_complete());
        let mut s = summary(true);
        s.blocked = true;
        assert!(!s.reconciled_complete());
        // Unknown usage is charged at the reservation and reported: it does not refuse
        // completion, but the summary has to say so truthfully.
        let mut s = summary(true);
        s.unknown_settlements = 2;
        assert!(!s.reconciled_complete(), "reconciled cannot be true with unknown settlements");
        s.reconciled = false;
        assert!(s.reconciled_complete());
    }

    #[tokio::test]
    async fn gateway_admin_routes() {
        let routes: Routes = Arc::new(|m, p, _| match (m, p) {
            ("GET", "/status") => (
                200,
                serde_json::json!({"detail": summary(true), "summary": summary(true).wire()})
                    .to_string(),
            ),
            ("POST", "/stop-admission") => (200, "{\"admission\":\"stopped\"}".into()),
            _ => (404, String::new()),
        });
        let f = FakeHttp::start("gw", routes);
        let g = GatewayAdminHttp::new(
            Arc::new(UdsCall),
            &f.sock,
            ExpectedPeer::development_current().unwrap(),
            Duration::from_secs(2),
            "run-1",
        );
        let s = g.status().await.unwrap();
        assert!(s.reconciled_complete());
        assert_eq!(s.agents["agent-1"].calls, 3);
        g.stop_admission().await.unwrap();
    }

    #[tokio::test]
    async fn actual_gateway_admin_requires_durable_seal_and_registered_run() {
        use openswarm_gateway::{Config, Faults, Gateway};
        // Keep the socket under macOS SUN_LEN even in a managed worktree checkout.
        let dir = openswarm_gateway::testdir::new("na");
        let socket = dir.join("admin.sock");
        let gateway = Gateway::open(
            Config::from_json(r#"{"mode":"mock"}"#).unwrap(),
            b"native-admin-test-secret".to_vec(),
            &dir,
            "actual-run",
            Faults::default(),
        )
        .unwrap();
        let listener = openswarm_gateway::server::bind(&socket).unwrap();
        let server = tokio::spawn(gateway.clone().serve_admin(listener));
        let peer = ExpectedPeer::development_current().unwrap();
        let client = GatewayAdminHttp::new(
            Arc::new(UdsCall),
            &socket,
            peer,
            Duration::from_secs(2),
            "actual-run",
        );
        let result = async {
            if client.status().await != Err(ClientError::Busy) {
                return Err("unsealed ledger must be pending");
            }
            client.stop_admission().await.map_err(|_| "stop admission failed")?;
            let summary = tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    match client.status().await {
                        Err(ClientError::Busy) => tokio::task::yield_now().await,
                        other => break other,
                    }
                }
            })
            .await
            .map_err(|_| "seal deadline")?
            .map_err(|_| "sealed status failed")?;
            if !summary.reconciled_complete() || summary.calls != 0 || summary.run != "actual-run" {
                return Err("incomplete sealed accounting");
            }
            let wrong = GatewayAdminHttp::new(
                Arc::new(UdsCall),
                &socket,
                peer,
                Duration::from_secs(2),
                "other-run",
            );
            if wrong.status().await != Err(ClientError::Malformed) {
                return Err("another run's seal was accepted");
            }
            Ok::<(), &str>(())
        }
        .await;
        server.abort();
        let _ = server.await;
        gateway.shutdown().await.unwrap();
        std::fs::remove_dir_all(dir).unwrap();
        result.unwrap();
    }

    #[tokio::test]
    async fn witness_verify_is_the_crates_client() {
        // no Witness answers at this path: the real client refuses before any byte; the wrapper
        // surfaces a typed error, never a verdict
        let w = WitnessVerify::new(
            Path::new("/nonexistent/witness-verify.sock"),
            ExpectedPeer::development_current().unwrap(),
        );
        assert!(w.status().await.is_err());
        assert!(w.verdict().await.is_err());
    }

    #[tokio::test]
    async fn world_control_routes_and_typed_failures() {
        // the world server core's actual replies (core.rs `open`, `close`, `control_state`)
        let routes: Routes = Arc::new(|m, p, body| {
            match (m, p) {
            ("POST", "/control/open") => {
                (200, r#"{"ok":true,"opened":true,"state":"open","cursor":0}"#.into())
            }
            ("GET", "/control/state") => (
                200,
                r#"{"ok":true,"task":"echo","state":"open","inputs":0,"events":0,"opened":true,"gameMs":0,"closeReason":null,"worldFailed":false,"agents":2,"waiters":0,"held":0,"clockEpochMs":0}"#.into(),
            ),
            ("POST", "/control/close") if body.contains("\"why\"") => {
                (200, r#"{"ok":true,"opened":true,"state":"closed","cursor":3}"#.into())
            }
            _ => (404, String::new()),
        }
        });
        let f = FakeHttp::start("world", routes);
        let peer = ExpectedPeer::development_current().unwrap();
        let w = CheckedWorldControl::new(Arc::new(UdsCall), &f.sock, peer, Duration::from_secs(2));
        w.open().await.unwrap();
        assert_eq!(
            w.state().await.unwrap(),
            WorldState { open: true, closed: false, close_reason: None }
        );
        w.close("done").await.unwrap();
        let g = GatewayAdminHttp::new(
            Arc::new(UdsCall),
            &f.sock,
            peer,
            Duration::from_secs(2),
            "run-1",
        );
        assert_eq!(g.status().await, Err(ClientError::Status(404)));
    }

    #[test]
    fn world_replies_are_strict() {
        let st = |v: &str| world_reply(&serde_json::from_str(v).unwrap());
        assert_eq!(
            st(r#"{"ok":true,"state":"closed","closeReason":"all agents done"}"#).unwrap(),
            WorldState { open: false, closed: true, close_reason: Some("all agents done".into()) }
        );
        assert_eq!(
            st(r#"{"ok":true,"state":"waiting"}"#).unwrap(),
            WorldState { open: false, closed: false, close_reason: None }
        );
        assert_eq!(st(r#"{"ok":false,"state":"open","error":"x"}"#), Err(ClientError::Refused));
        // the invented boolean shape this client used to read is now malformed, never "not closed"
        assert_eq!(st(r#"{"open":true,"closed":false}"#), Err(ClientError::Malformed));
        assert_eq!(st(r#"{"ok":true}"#), Err(ClientError::Malformed));
        assert_eq!(st(r#"{"ok":true,"state":"halted"}"#), Err(ClientError::Malformed));
        assert_eq!(st(r#"{"ok":"true","state":"open"}"#), Err(ClientError::Malformed));
        assert_eq!(
            st(r#"{"ok":true,"state":"open","closeReason":7}"#),
            Err(ClientError::Malformed)
        );
    }

    #[tokio::test]
    async fn a_wrong_peer_is_refused_before_any_byte() {
        let seen = Arc::new(std::sync::Mutex::new(0usize));
        let dir = std::env::temp_dir().join(format!("osw-http-peer-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let listener = tokio::net::UnixListener::bind(dir.join("s.sock")).unwrap();
        let got = seen.clone();
        let server = tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let mut buf = Vec::new();
            let _ = tokio::time::timeout(
                Duration::from_millis(500),
                tokio::io::AsyncReadExt::read_to_end(&mut s, &mut buf),
            )
            .await;
            *got.lock().unwrap() = buf.len();
        });
        let own = ExpectedPeer::development_current().unwrap().uid();
        let wrong = ExpectedPeer::development(own ^ 1).unwrap();
        let g = GatewayAdminHttp::new(
            Arc::new(UdsCall),
            &dir.join("s.sock"),
            wrong,
            Duration::from_secs(1),
            "run-1",
        );
        let r = g.status().await;
        assert!(matches!(r, Err(ClientError::Peer(ref m)) if m.contains("mismatch")), "{r:?}");
        server.await.unwrap();
        assert_eq!(*seen.lock().unwrap(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
