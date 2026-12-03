//! `openswarm native gateway --deployment <dir>`: the registered-native gateway entry.
//!
//! Everything comes from the root registry through the sealed boundary: the descriptor and the
//! pinned `gateway.json` as `root:root 0444` public files, the gateway's copy of the run's tag
//! secret as the `root:<gateway gid> 0440` run secret. Before anything is bound the entry checks
//! that it runs as the registered gateway UID and that the pinned config's native `peers` and
//! `secrets` blocks name exactly the registered roles. It then binds the registered
//! `gateway-model` and `gateway-admin` sockets through C10's [`GuardedListener`] inside their
//! verified endpoint directories (mode `0660`, the registered endpoint gid), with the edge as the
//! model socket's peer and the coordinator alone as the admin socket's peer (the Witness has no
//! admin grant in the C10 ACL matrix), and runs the gateway's own `serve` / `serve_admin` loops on
//! them. No socket path is derived: both come from the registration.
//!
//! Shutdown (SIGTERM or ^C): the two serve loops are aborted and joined, then
//! [`Gateway::shutdown`] is called exactly once. After the coordinator's `POST /stop-admission`
//! the ledger is already sealed and `shutdown` returns the retained summary; otherwise it drains
//! in-flight calls (60 s, then 5 s for cancelled settles), flushes the queued call lines (10 s)
//! and seals, all inside [`DRAIN_GRACE`].

use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use anyhow::{Context as _, Result};
use openswarm_gateway::{
    config::Peers as ConfigPeers, secrets::SecretsPolicy, server::Accept, Config, Faults, Gateway,
    Public,
};
use openswarm_service_auth::{
    sealed::{SealedReader, TrustedDir},
    ExpectedPeer, ServiceRole,
};
use openswarm_world::access::{BindTarget, GuardedListener};
use thiserror::Error;
use tokio::net::UnixStream;

use super::{
    descriptor::{Descriptor, Endpoint, FileTrust},
    peers::Peers,
};

/// The model endpoint (the edge connects).
pub const MODEL: &str = "gateway-model";
/// The admin endpoint (the coordinator connects).
pub const ADMIN: &str = "gateway-admin";
/// The registered socket mode.
pub const SOCKET_MODE: u32 = 0o660;
/// The bound on the whole shutdown: the gateway's 60 s drain, 5 s for cancelled settles, 10 s for
/// the call-line flush, the seal.
pub const DRAIN_GRACE: Duration = Duration::from_secs(85);
/// The largest `gateway.json` accepted.
const MAX_CONFIG: usize = 1 << 20;
/// The tag secret's bounds (the gateway's own `read_secret` contract).
const MAX_SECRET: usize = 4096;
const MIN_SECRET: usize = 16;

/// Why the registered gateway refuses to start. Every variant fails closed before a socket exists.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum GatewayEntryError {
    #[error("the gateway runs as uid {actual}, the registration names uid {expected}")]
    WrongUid { expected: u32, actual: u32 },
    #[error("gateway.json peers {found} do not match the registered roles {expected}")]
    Peers { expected: String, found: String },
    #[error(
        "gateway.json secrets {found} do not match the registered gateway gid policy {expected}"
    )]
    Secrets { expected: String, found: String },
    #[error("endpoint {0} is not registered")]
    MissingEndpoint(&'static str),
    #[error(
        "endpoint {endpoint} is served by uid {server_uid}, not the gateway uid {gateway_uid}"
    )]
    EndpointServer { endpoint: &'static str, server_uid: u32, gateway_uid: u32 },
    #[error("endpoint {endpoint} has mode {mode:?}, not 0660")]
    EndpointMode { endpoint: &'static str, mode: String },
    #[error("endpoint {endpoint} path {path} has no parent directory or file name")]
    EndpointPath { endpoint: &'static str, path: PathBuf },
    #[error("the run's state directory cannot be derived from the receipts directory {0}")]
    StateDir(PathBuf),
    #[error("the gateway tag secret is not registered")]
    MissingSecret,
}

/// One socket to bind, from the registration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Socket {
    pub path: PathBuf,
    pub dir: PathBuf,
    pub name: String,
    pub gid: u32,
}

/// What the checks admit: everything the entry binds and opens, from the registration only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Admitted {
    pub run_id: String,
    pub run_dir: PathBuf,
    pub model: Socket,
    pub admin: Socket,
    pub secret: PathBuf,
    pub uid: u32,
}

fn socket(d: &Descriptor, endpoint: &'static str) -> Result<Socket, GatewayEntryError> {
    let e: &Endpoint =
        d.sockets.get(endpoint).ok_or(GatewayEntryError::MissingEndpoint(endpoint))?;
    if e.server_uid != d.roles.gateway.uid {
        return Err(GatewayEntryError::EndpointServer {
            endpoint,
            server_uid: e.server_uid,
            gateway_uid: d.roles.gateway.uid,
        });
    }
    if e.mode != "0660" {
        return Err(GatewayEntryError::EndpointMode { endpoint, mode: e.mode.clone() });
    }
    let bad = || GatewayEntryError::EndpointPath { endpoint, path: e.path.clone() };
    let dir = e.path.parent().filter(|p| !p.as_os_str().is_empty()).ok_or_else(bad)?;
    let name = e.path.file_name().and_then(|n| n.to_str()).ok_or_else(bad)?;
    Ok(Socket { path: e.path.clone(), dir: dir.to_path_buf(), name: name.to_owned(), gid: e.gid })
}

/// The config's native blocks must name exactly the registered roles; the process must be the
/// registered gateway UID. Pure: the binary and the tests share it.
pub fn admit(d: &Descriptor, cfg: &Config, own_uid: u32) -> Result<Admitted, GatewayEntryError> {
    let r = &d.roles;
    if own_uid != r.gateway.uid {
        return Err(GatewayEntryError::WrongUid { expected: r.gateway.uid, actual: own_uid });
    }
    let peers = ConfigPeers::Native {
        edge_uid: r.edge.uid,
        coordinator_uid: r.coordinator.uid,
        witness_uid: r.witness.uid,
    };
    if cfg.peers != peers {
        return Err(GatewayEntryError::Peers {
            expected: format!("{peers:?}"),
            found: format!("{:?}", cfg.peers),
        });
    }
    let secrets = SecretsPolicy::Native { gid: r.gateway.gid };
    if cfg.secrets != secrets {
        return Err(GatewayEntryError::Secrets {
            expected: format!("{secrets:?}"),
            found: format!("{:?}", cfg.secrets),
        });
    }
    let model = socket(d, MODEL)?;
    let admin = socket(d, ADMIN)?;
    let state = d
        .receipts_dir
        .parent()
        .and_then(Path::parent)
        .ok_or_else(|| GatewayEntryError::StateDir(d.receipts_dir.clone()))?;
    let secret =
        d.secrets.tag_secret.get("gateway").ok_or(GatewayEntryError::MissingSecret)?.clone();
    Ok(Admitted {
        run_id: d.run_id.clone(),
        run_dir: state.join("gateway"),
        model,
        admin,
        secret,
        uid: own_uid,
    })
}

/// C10's guarded listener as the gateway's accept source (a newtype: both types are foreign here).
struct Guarded(GuardedListener);

impl Accept for Guarded {
    async fn accept_stream(&self) -> std::io::Result<Option<UnixStream>> {
        self.0.accept().await
    }
}

fn bind(s: &Socket, owner: u32, expected: ExpectedPeer, name: &'static str) -> Result<Guarded> {
    let dir = Arc::new(
        TrustedDir::native(&s.dir, owner)
            .with_context(|| format!("{name} endpoint directory {}", s.dir.display()))?,
    );
    let target = BindTarget::in_dir(&dir, &s.name).with_context(|| format!("{name} socket"))?;
    let l = GuardedListener::bind(target, expected, name, SOCKET_MODE, Some(s.gid))
        .with_context(|| format!("{name} socket"))?;
    Ok(Guarded(l))
}

/// Build the native gateway from the registry at `deployment` and serve it until SIGTERM.
pub fn run_registered(deployment: &Path) -> Result<()> {
    if !cfg!(target_os = "linux") {
        anyhow::bail!(
            "the registered gateway runs on Linux only (this is {})",
            std::env::consts::OS
        );
    }
    tokio::runtime::Runtime::new()?.block_on(serve_registered(deployment))
}

async fn serve_registered(deployment: &Path) -> Result<()> {
    let own = super::controller::own_uid()?;
    let registry = TrustedDir::public_registry(deployment).context("registry directory")?;
    let sealed = Descriptor::read(&deployment.join("deployment.json"), FileTrust::RootOwned)?;
    let d = &sealed.descriptor;
    let peers = Peers::native(d)?;
    let public = SealedReader::public_descriptor(deployment)?;
    let bytes = public.read(Path::new("gateway.json"), MAX_CONFIG)?;
    let text = std::str::from_utf8(bytes.expose()).context("gateway.json is not UTF-8")?;
    // the provider key (outside mock) is read here, under the native secrets policy
    let cfg = Config::from_json(text)?;
    let a = admit(d, &cfg, own)?;
    let secret_dir = a.secret.parent().context("secrets directory")?;
    let secret_name = a.secret.file_name().context("secret file name")?;
    let secret = SealedReader::run_secret(secret_dir, d.roles.gateway.gid)?
        .read(Path::new(secret_name), MAX_SECRET)?;
    let secret = secret.expose().trim_ascii().to_vec();
    if secret.len() < MIN_SECRET {
        anyhow::bail!("the gateway tag secret is shorter than {MIN_SECRET} bytes");
    }
    let edge = peers.roles().expected(ServiceRole::Edge)?;
    let coordinator = peers.roles().expected(ServiceRole::Coordinator)?;
    sealed.verify()?;
    registry.verify_identity()?;
    let mode = cfg.mode;
    // the approved projections (LIVE_API N4), pre-created by registration: every call, and the
    // byte copy of `bodies.jsonl` when registration created one (`record_bodies` with archiving
    // on, `register::publishes_bodies`); absent, nothing is published and nothing is logged
    let public = a.run_dir.with_file_name("public");
    let calls = public.join("calls.jsonl");
    let bodies = public.join(openswarm_gateway::bodies::BODIES);
    let bodies = (cfg.record_bodies && bodies.symlink_metadata().is_ok()).then_some(bodies);
    let gw = Gateway::open_publishing(
        cfg,
        secret,
        &a.run_dir,
        &a.run_id,
        Faults::default(),
        Public { calls: Some(&calls), bodies: bodies.as_deref() },
    )?;
    let model = bind(&a.model, a.uid, edge, MODEL)?;
    let admin = bind(&a.admin, a.uid, coordinator, ADMIN)?;
    eprintln!(
        "openswarm native gateway: run {} listening on {} and {} (mode {mode:?})",
        a.run_id,
        a.model.path.display(),
        a.admin.path.display()
    );
    let serve = tokio::spawn(gw.clone().serve(model));
    let admin_task = tokio::spawn(gw.clone().serve_admin(admin));
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .context("SIGTERM handler")?;
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = term.recv() => {}
    }
    eprintln!("openswarm native gateway: stopping; loops joined, then one shutdown");
    serve.abort();
    admin_task.abort();
    // joined: the listeners (and their sockets) are dropped before the ledger closes
    let _ = serve.await;
    let _ = admin_task.await;
    let summary = tokio::time::timeout(DRAIN_GRACE, gw.shutdown())
        .await
        .map_err(|_| anyhow::anyhow!("gateway shutdown exceeded the {DRAIN_GRACE:?} drain grace"))?
        .map_err(|e| anyhow::anyhow!("gateway shutdown: {e}"))?;
    eprintln!(
        "openswarm native gateway: ledger sealed={} complete={}",
        summary.sealed, summary.complete
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{super::descriptor::fixture, *};

    fn registered() -> Descriptor {
        let mut d = fixture::descriptor();
        d.sockets.insert(
            MODEL.into(),
            fixture::endpoint(
                "/run/openswarm/run-1/gateway-model/gateway-model.sock",
                2004,
                "os-r1-gm",
            ),
        );
        d.sockets.get_mut(ADMIN).unwrap().path =
            PathBuf::from("/run/openswarm/run-1/gateway-admin/gateway-admin.sock");
        d
    }

    fn config(d: &Descriptor) -> String {
        format!(
            r#"{{"mode":"mock","secrets":{{"policy":"native","gid":{}}},"peers":{{"profile":"native","edge_uid":{},"coordinator_uid":{},"witness_uid":{}}}}}"#,
            d.roles.gateway.gid, d.roles.edge.uid, d.roles.coordinator.uid, d.roles.witness.uid
        )
    }

    #[test]
    fn admits_the_registered_gateway_with_registered_sockets() {
        let d = registered();
        let cfg = Config::from_json(&config(&d)).unwrap();
        let a = admit(&d, &cfg, 2004).unwrap();
        // the admin path is the registration's, not `<model>-admin.sock`
        assert_eq!(a.admin.path, d.sockets[ADMIN].path);
        assert_eq!(a.admin.dir, PathBuf::from("/run/openswarm/run-1/gateway-admin"));
        assert_eq!(a.admin.name, "gateway-admin.sock");
        assert_eq!(a.model.path, d.sockets[MODEL].path);
        assert_eq!((a.model.gid, a.admin.gid), (d.sockets[MODEL].gid, d.sockets[ADMIN].gid));
        assert_eq!(a.run_id, "run-1");
        assert_eq!(a.secret, d.secrets.tag_secret["gateway"]);
        assert!(a.run_dir.ends_with("gateway"));
    }

    #[test]
    fn refuses_a_wrong_uid() {
        let d = registered();
        let cfg = Config::from_json(&config(&d)).unwrap();
        assert_eq!(
            admit(&d, &cfg, 2002),
            Err(GatewayEntryError::WrongUid { expected: 2004, actual: 2002 })
        );
    }

    #[test]
    fn refuses_mismatched_peers() {
        let d = registered();
        for (from, to) in [
            (r#""edge_uid":2002"#, r#""edge_uid":2003"#),
            (r#""coordinator_uid":2001"#, r#""coordinator_uid":2005"#),
            (r#""witness_uid":2005"#, r#""witness_uid":2006"#),
        ] {
            let text = config(&d).replace(from, to);
            assert_ne!(text, config(&d), "{from}");
            let cfg = Config::from_json(&text).unwrap();
            assert!(matches!(admit(&d, &cfg, 2004), Err(GatewayEntryError::Peers { .. })), "{to}");
        }
        let dev = Config::from_json(&config(&d).replace(
            r#""peers":{"profile":"native","edge_uid":2002,"coordinator_uid":2001,"witness_uid":2005}"#,
            r#""peers":{"profile":"dev"}"#,
        ))
        .unwrap();
        assert!(matches!(admit(&d, &dev, 2004), Err(GatewayEntryError::Peers { .. })));
    }

    #[test]
    fn refuses_mismatched_secrets() {
        let d = registered();
        let wrong =
            config(&d).replace(&format!(r#""gid":{}"#, d.roles.gateway.gid), r#""gid":4242"#);
        let cfg = Config::from_json(&wrong).unwrap();
        assert!(matches!(admit(&d, &cfg, 2004), Err(GatewayEntryError::Secrets { .. })));
        let dev = config(&d).replace(
            &format!(r#""secrets":{{"policy":"native","gid":{}}}"#, d.roles.gateway.gid),
            r#""secrets":{"policy":"dev"}"#,
        );
        let cfg = Config::from_json(&dev).unwrap();
        assert!(matches!(admit(&d, &cfg, 2004), Err(GatewayEntryError::Secrets { .. })));
    }

    #[test]
    fn refuses_an_unregistered_or_foreign_endpoint() {
        let d = registered();
        let cfg = Config::from_json(&config(&d)).unwrap();
        let mut missing = d.clone();
        missing.sockets.remove(ADMIN);
        assert_eq!(admit(&missing, &cfg, 2004), Err(GatewayEntryError::MissingEndpoint(ADMIN)));
        let mut foreign = d.clone();
        foreign.sockets.get_mut(MODEL).unwrap().server_uid = 2003;
        assert!(matches!(
            admit(&foreign, &cfg, 2004),
            Err(GatewayEntryError::EndpointServer { endpoint: MODEL, .. })
        ));
        let mut open = d;
        open.sockets.get_mut(ADMIN).unwrap().mode = "0666".into();
        assert!(matches!(
            admit(&open, &cfg, 2004),
            Err(GatewayEntryError::EndpointMode { endpoint: ADMIN, .. })
        ));
    }
}
