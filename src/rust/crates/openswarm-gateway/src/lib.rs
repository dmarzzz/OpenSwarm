//! openswarm-gateway: the model proxy and the only holder of the provider key (SPEC §3.7,
//! `docs/GATEWAY.md`, `src/docs/RUST_ACCOUNTING.md`).
//!
//! `openswarm gateway` is the one host process that talks to the outside: it accepts edge-tagged
//! requests on a private unix socket, admits each against the agent's budgets, forwards it to an
//! allowlisted provider over HTTPS with the real key, streams the reply back and settles the raw
//! usage into a durable journal. It depends on `openswarm-proto` (the tag, the
//! [`openswarm_proto::Spend`] line) and `openswarm-service-auth` (peer checks); `openswarm run`
//! starts it, the edge is its only client on the model socket, and the coordinator and the Witness
//! read its admin socket.
//!
//! ```text
//!   edge ──tagged request──► model socket ──► verify the tag ──► policy::check ──► ledger: reserve
//!     ──► provider (HTTPS, the real key) ──► stream back ──► settle from validated usage
//!     ──► ledger.jsonl (fsync, then ack) ──► spend.jsonl (one line per call) [──► bodies.jsonl]
//!   coordinator, Witness ──► admin socket ──► /status, /stop-admission
//! ```
//!
//! [`run`] takes [`RunArgs`], loads the [`Config`], reads the two secrets under an explicit policy
//! ([`secrets`]), opens the [`Ledger`] and serves a [`Gateway`] until a signal, then drains and
//! seals. The journal format and its validating replay are [`journal`] ([`verify`] returns a
//! [`Summary`]); the actor that owns the journal, the lock, the report and the [`books`] is
//! [`ledger`]; [`policy`] decides what a request may ask of the provider; [`usage`] reads the
//! three wire formats' usage blocks; [`mock`] answers as a scripted model; [`bodies`] records the
//! exact prompts and replies when asked; [`safeopen`] opens files without trusting their paths;
//! [`server`] is the HTTP side of both sockets. Optional [`capture`] observes the fixed Echo
//! post-policy request and raw response profile through a bounded in-memory handoff; ordinary
//! CLI/config paths leave it disabled and it emits no archive record.
//!
//! Trust and invariants. A request without a valid edge tag is 401, and the peer UID is checked
//! before any byte is read. The key lives in this process only: the guest holds a dummy key, no
//! `x-openswarm-*` header and not the guest's `authorization` reach the provider, and the key is
//! never written to a log, to `spend.jsonl` or into a reply. The provider must not become a
//! network path for the guest, so [`policy::check`] refuses (400, never silently drops) hosted
//! tools, content by reference, stored state and output multipliers, and forces `store` off. The
//! upstream is HTTPS with webpki roots; plain HTTP only to a loopback IP literal. Every call is
//! reserved before dispatch and settled after; unknown or interrupted usage keeps its reservation,
//! blocks new calls and prevents completion, and is never reported as zero. A provider's explicit
//! failure without usage and before any output (an error status, `response.failed`, an `error`
//! event) is the exception: an `upstream_error` at zero tokens with its error type, which releases
//! the reservation. Nothing is acknowledged or forwarded before its journal record is on disk; a
//! storage failure stops admission for the rest of the process; the run closes with a `seal` bound
//! to the journal's digest. A body is at most [`server::MAX_BODY`] bytes (413), a model outside the
//! allowlist is 403, over `rpm` or `tpm` is 429, and every refusal is recorded. No `f64` in the
//! journal or the books, and no price anywhere: raw tokens and outcomes only.

pub mod bodies;
pub mod books;
pub mod capture;
pub mod config;
pub mod journal;
pub mod ledger;
pub mod mock;
pub mod policy;
pub mod safeopen;
pub mod secrets;
pub mod server;
mod sys;
pub mod usage;

use std::path::{Path, PathBuf};

pub use config::Config;
pub use journal::{LedgerError, LedgerSummary, Summary};
pub use ledger::{finalized, from_status, verify, verify_run, Faults, Ledger};
pub use server::{Gateway, Public};

/// What `openswarm gateway` is given.
#[derive(Debug, Clone)]
pub struct RunArgs {
    /// The model socket (the edge connects here).
    pub socket: PathBuf,
    /// The admin socket (the coordinator and the Witness connect here); default: the model
    /// socket's path with `-admin` before its extension.
    pub admin_socket: Option<PathBuf>,
    pub config: PathBuf,
    /// `spend.jsonl`; its directory is the run directory, where `ledger.jsonl` lives.
    pub spend: PathBuf,
    /// The run id the journal is bound to; default: the run directory's name.
    pub run: Option<String>,
    pub edge_secret_file: PathBuf,
}

impl RunArgs {
    pub fn admin_socket(&self) -> PathBuf {
        self.admin_socket.clone().unwrap_or_else(|| {
            let stem = self
                .socket
                .file_stem()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_default();
            let ext = self
                .socket
                .extension()
                .map(|e| format!(".{}", e.to_string_lossy()))
                .unwrap_or_default();
            self.socket.with_file_name(format!("{stem}-admin{ext}"))
        })
    }

    pub fn run_dir(&self) -> anyhow::Result<PathBuf> {
        let dir = self.spend.parent().filter(|p| !p.as_os_str().is_empty()).map(Path::to_path_buf);
        let dir = dir
            .ok_or_else(|| anyhow::anyhow!("--spend must name a file inside the run directory"))?;
        Ok(if dir.is_absolute() { dir } else { std::env::current_dir()?.join(dir) })
    }

    pub fn run_id(&self) -> anyhow::Result<String> {
        if let Some(r) = &self.run {
            return Ok(r.clone());
        }
        let dir = self.run_dir()?;
        let name = std::fs::canonicalize(&dir)?
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .ok_or_else(|| anyhow::anyhow!("the run directory has no name; pass --run"))?;
        Ok(name)
    }
}

/// `openswarm gateway`: load everything, open the ledger, bind both sockets, serve until killed.
pub async fn run(args: RunArgs) -> anyhow::Result<()> {
    let cfg = Config::load(&args.config)?;
    let secret = secrets::read_secret(&args.edge_secret_file, cfg.secrets, 4096, 16)?;
    let mode = cfg.mode;
    let dir = args.run_dir()?;
    let run_id = args.run_id()?;
    let gw = Gateway::open(cfg, secret, &dir, &run_id, Faults::default())?;
    let listener = server::bind(&args.socket)?;
    let admin = server::bind(&args.admin_socket())?;
    tracing::info!(socket = %args.socket.display(), admin = %args.admin_socket().display(), run = %run_id, mode = ?mode, "gateway listening");
    let serve = tokio::spawn(gw.clone().serve(listener));
    let admin_task = tokio::spawn(gw.clone().serve_admin(admin));
    let signal = async {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("a SIGTERM handler installs");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = term.recv() => {}
        }
    };
    signal.await;
    tracing::info!("gateway stopping: no new admissions, settling in-flight calls, then the seal");
    serve.abort();
    admin_task.abort();
    // A failed drain or seal is a typed error out of the process: the run has no durable closure.
    let summary = gw.shutdown().await.map_err(|e| anyhow::anyhow!("gateway shutdown: {e}"))?;
    tracing::info!(
        complete = summary.complete,
        reconciled = summary.reconciled,
        "ledger sealed and closed"
    );
    Ok(())
}

/// Run directories for this crate's tests: a real filesystem under `.runs/` (never `/tmp`, which
/// may be `tmpfs`), one fresh directory per call, `0700`.
pub mod testdir {
    use std::{
        path::PathBuf,
        sync::atomic::{AtomicU64, Ordering},
    };

    static N: AtomicU64 = AtomicU64::new(0);

    /// `<repo>/.runs/gateway-tests/<name>-<pid>-<n>`, created.
    pub fn new(name: &str) -> PathBuf {
        let root =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../../.runs/gateway-tests");
        std::fs::create_dir_all(&root).expect("the .runs test root");
        let root = std::fs::canonicalize(&root).expect("a canonical test root");
        let dir = root.join(format!(
            "{name}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&dir).expect("a fresh run directory");
        std::fs::set_permissions(&dir, std::os::unix::fs::PermissionsExt::from_mode(0o700))
            .expect("chmod");
        dir
    }
}
