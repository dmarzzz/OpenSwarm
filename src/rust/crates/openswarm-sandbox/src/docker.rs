//! `docker`: explicit prototype execution (shared kernel), on admitted Linux and macOS hosts.
//! One container per agent with no
//! network, a read-only root, every capability dropped but the few `swarm-init` needs to drop to
//! uid agent, no new privileges, and limits on pids, memory and CPUs. Only the agent's edge
//! socket is bind-mounted under `/run/openswarm-edge/`; private facts and episode logs stay on
//! a root-only Linux tmpfs at `/run/openswarm/`. Persistent locked ownership records reconcile
//! abandoned launches. Refused without `sandbox.reason` (P14); never a native security result.

use std::{
    collections::BTreeMap,
    io::{Read, Write},
    os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::Duration,
};

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, BufReader},
    sync::{watch, OnceCell, Semaphore},
};

use crate::{
    cli::{self, run, run_args},
    facts::{facts_dir, read_child},
    AgentSandbox, BoxFut, EdgeAddr, FactStream, ImageSpec, PreparedImage, Provider, Sandbox,
    StopProof,
};

const CLI: &str = "docker";
const CLI_LIMIT: Duration = Duration::from_secs(60);
const PULL_LIMIT: Duration = Duration::from_secs(600);
/// Guest parent of the one individually mounted edge socket.
pub const GUEST_EDGE_DIR: &str = "/run/openswarm-edge";
/// What `swarm-init` (root) needs and nothing more: chown `/work` and its facts directory (CHOWN,
/// FOWNER), enter `/work` before dropping (DAC_OVERRIDE), drop to uid agent (SETUID, SETGID,
/// SETPCAP for the bounding set) and the cohort kill (KILL). uid agent gets none of them:
/// `swarm-init` clears every set and the bounding set before exec, with NoNewPrivs, and probe
/// `agent/no-privs` checks it.
pub const CAPS: &[&str] =
    &["CHOWN", "DAC_OVERRIDE", "FOWNER", "KILL", "SETGID", "SETUID", "SETPCAP"];
/// Headroom over `swarm-init`'s `pids` rlimit for root's own threads and the probe child.
const PIDS_HEADROOM: u64 = 64;
const OWNER_LABEL: &str = "openswarm.owner";
/// The guest exporter and host collector share this serialized JSONL ceiling.
const LOG_EXPORT_LIMIT: u64 = 128 * 1024 * 1024;
const LOG_CHUNK_BYTES: u64 = 8192;
const RUN_TMPFS_MIB: u64 = 64;
const FACTS_TMPFS_MIB: u64 = 64;
/// Diagnostics stay local and rotate independently of the daemon's configured logging driver.
const DIAGNOSTIC_LOG_SIZE: &str = "1m";

pub struct Docker {
    starts: Semaphore,
    host: OnceCell<Arc<DockerCli>>,
    state_dir: PathBuf,
}

impl Docker {
    pub fn new(reason: Option<&str>, start_parallel: u32) -> Result<Docker> {
        crate::require_reason("docker", reason)?;
        if !cfg!(any(target_os = "linux", target_os = "macos")) {
            bail!("the docker prototype provider supports Linux and macOS only");
        }
        Ok(Docker {
            starts: Semaphore::new(start_parallel.clamp(1, 64) as usize),
            host: OnceCell::new(),
            state_dir: state_directory()?,
        })
    }

    /// Override the persistent ownership directory, for isolated installations and tests.
    /// Existing entries must belong to this host user and be private.
    pub fn with_state_dir(mut self, directory: PathBuf) -> Self {
        self.state_dir = directory;
        self
    }

    async fn host(&self) -> Result<Arc<DockerCli>> {
        self.host
            .get_or_try_init(|| async {
                let cli = Arc::new(DockerCli::connect().await?);
                crate::docker_host::admit(&cli, Path::new(&cli.program)).await?;
                reconcile_on(cli.clone(), &self.state_dir).await?;
                Ok(cli)
            })
            .await
            .cloned()
    }
}

/// Keep every operation, including recovery, on the daemon selected at admission. A mutable
/// Docker context must not redirect removal to another daemon between create and stop.
pub(crate) struct DockerCli {
    program: String,
    endpoint: String,
    daemon_id: String,
    version: String,
    limit: Duration,
}

impl DockerCli {
    pub(crate) async fn connect() -> Result<Self> {
        let program = cli::which(CLI)
            .context("the docker CLI is not installed")?
            .canonicalize()
            .context("resolve the docker CLI")?
            .to_string_lossy()
            .into_owned();
        let context = std::env::var("DOCKER_CONTEXT").ok().filter(|s| !s.is_empty());
        let endpoint = if context.is_none() &&
            let Ok(host) = std::env::var("DOCKER_HOST") &&
            !host.is_empty()
        {
            host
        } else {
            let mut args = vec!["context", "inspect", "--format", "{{.Endpoints.docker.Host}}"];
            if let Some(context) = context.as_deref() {
                args.push(context);
            }
            let o = run_args(&program, &args, CLI_LIMIT).await?;
            if !o.ok {
                bail!("docker context inspect: {}", o.why());
            }
            o.stdout.trim().to_string()
        };
        // This provider shares local Unix sockets through bind mounts. Remote daemon paths name
        // different files, and TLS/context credentials must not be silently reinterpreted.
        if !endpoint.starts_with("unix:///") || endpoint.contains(['\n', '\r', '\0']) {
            bail!(
                "the docker provider needs a local unix:/// daemon endpoint for its socket mounts"
            );
        }
        let mut cli = Self {
            program,
            endpoint,
            daemon_id: String::new(),
            version: String::new(),
            limit: CLI_LIMIT,
        };
        let o = cli.args(&["version", "--format", "{{.Server.Version}}"], CLI_LIMIT).await?;
        if !o.ok {
            bail!("the docker daemon does not answer: {}", o.why());
        }
        cli.version = format!("docker {}", o.stdout.trim());
        cli.daemon_id = cli.read_daemon_id().await?;
        Ok(cli)
    }

    async fn read_daemon_id(&self) -> Result<String> {
        let o = self.args(&["info", "--format", "{{.ID}}"], self.limit).await?;
        if !o.ok {
            bail!("cannot read Docker daemon identity: {}", o.why());
        }
        let id = o.stdout.trim();
        if !valid_daemon_id(id) {
            bail!("Docker daemon returned an invalid identity");
        }
        Ok(id.to_string())
    }

    /// A socket path can be repointed while the previous daemon and its workloads remain live.
    /// Never interpret a replacement daemon's absent object as proof about the admitted daemon.
    async fn check_daemon(&self) -> Result<()> {
        if self.read_daemon_id().await? != self.daemon_id {
            bail!("Docker daemon identity changed at the pinned endpoint; ownership retained for recovery");
        }
        Ok(())
    }

    pub(crate) async fn run(&self, args: &[String], limit: Duration) -> Result<cli::Out> {
        let mut pinned = vec!["--host".to_string(), self.endpoint.clone()];
        pinned.extend_from_slice(args);
        let env = [
            ("DOCKER_CONTEXT".into(), String::new()),
            ("DOCKER_HOST".into(), self.endpoint.clone()),
            ("DOCKER_TLS".into(), String::new()),
            ("DOCKER_TLS_VERIFY".into(), String::new()),
        ];
        run(&self.program, &pinned, &env, limit).await
    }

    pub(crate) async fn args(&self, args: &[&str], limit: Duration) -> Result<cli::Out> {
        self.run(&args.iter().map(|s| (*s).to_string()).collect::<Vec<_>>(), limit).await
    }

    fn command(&self, args: &[&str]) -> tokio::process::Command {
        let mut cmd = tokio::process::Command::new(&self.program);
        cmd.args(["--host", self.endpoint.as_str()])
            .args(args)
            .env("DOCKER_CONTEXT", "")
            .env("DOCKER_HOST", &self.endpoint)
            .env("DOCKER_TLS", "")
            .env("DOCKER_TLS_VERIFY", "")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        cmd
    }

    async fn inspect(&self, reference: &str) -> Result<Option<Value>> {
        self.check_daemon().await?;
        let o = self
            .args(&["container", "inspect", "--format", "{{json .}}", reference], self.limit)
            .await?;
        self.check_daemon().await?;
        if !o.ok {
            if absent(&o) {
                return Ok(None);
            }
            bail!("docker inspect {reference}: {}", o.why());
        }
        Ok(Some(serde_json::from_str(o.stdout.trim()).context("docker inspect: not JSON")?))
    }

    async fn find_owned(&self, owner: &str) -> Result<Option<Value>> {
        self.check_daemon().await?;
        let o = self
            .args(
                &[
                    "container",
                    "ls",
                    "--all",
                    "--no-trunc",
                    "--filter",
                    &format!("label={OWNER_LABEL}={owner}"),
                    "--format",
                    "{{.ID}}",
                ],
                self.limit,
            )
            .await?;
        self.check_daemon().await?;
        if !o.ok {
            bail!("docker list owned containers: {}", o.why());
        }
        let ids: Vec<_> = o.stdout.lines().filter(|l| !l.is_empty()).collect();
        match ids.as_slice() {
            [] => Ok(None),
            [id] if valid_id(id) => {
                let c = self.inspect(id).await?;
                if let Some(c) = &c {
                    owned_id(c, owner)?;
                }
                Ok(c)
            }
            _ => bail!("docker ownership label resolved to multiple or invalid container IDs"),
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PendingRecord {
    version: u32,
    name: String,
    owner: String,
    endpoint: String,
    daemon_id: String,
}

/// An advisory lock covers the entire sandbox lifetime. Other controllers only recover unlocked
/// entries; kernel release on process exit also makes controller-crash recovery possible.
struct PendingClaim {
    path: PathBuf,
    _lock: std::fs::File,
}

fn state_directory() -> Result<PathBuf> {
    let base = std::env::var_os("XDG_STATE_HOME")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|p| PathBuf::from(p).join(".local/state")))
        .context("Docker ownership recovery needs XDG_STATE_HOME or HOME")?;
    if !base.is_absolute() {
        bail!("Docker state directory must be absolute");
    }
    Ok(base.join("openswarm/docker"))
}

fn state_dir(directory: &Path) -> Result<()> {
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(directory)?;
    let m = std::fs::symlink_metadata(directory)?;
    if !m.is_dir() || m.uid() != crate::sys::euid() || m.permissions().mode() & 0o077 != 0 {
        bail!("Docker ownership directory must be a private directory owned by this user");
    }
    Ok(())
}

fn private_file(path: &Path) -> Result<std::fs::File> {
    let f = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    let m = f.metadata()?;
    if !m.is_file() ||
        m.nlink() != 1 ||
        m.uid() != crate::sys::euid() ||
        m.permissions().mode() & 0o077 != 0 ||
        m.len() > 8192
    {
        bail!("invalid Docker ownership record");
    }
    Ok(f)
}

impl PendingClaim {
    fn create(
        directory: &Path,
        owner: &str,
        name: &str,
        endpoint: &str,
        daemon_id: &str,
    ) -> Result<Self> {
        state_dir(directory)?;
        let path = directory.join(format!("{owner}.json"));
        let staging = path.with_extension("pending");
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&staging)?;
        file.try_lock().context("lock new Docker ownership record")?;
        let record = PendingRecord {
            version: 2,
            name: name.into(),
            owner: owner.into(),
            endpoint: endpoint.into(),
            daemon_id: daemon_id.into(),
        };
        file.write_all(&serde_json::to_vec(&record)?)?;
        file.sync_all()?;
        // Publish only once fully initialized and locked; concurrent admission cannot mistake
        // the create/write window for an abandoned controller's partial claim.
        std::fs::rename(staging, &path)?;
        std::fs::File::open(directory)?.sync_all()?;
        Ok(Self { path, _lock: file })
    }

    fn identified(&self, id: &str) -> Result<()> {
        let p = self.path.with_extension("id");
        let staging = self.path.with_extension("id-pending");
        let mut f =
            std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&staging)?;
        f.write_all(id.as_bytes())?;
        f.sync_all()?;
        std::fs::rename(staging, p)?;
        std::fs::File::open(self.path.parent().context("ownership record parent")?)?.sync_all()?;
        Ok(())
    }

    fn remove(self) -> Result<()> {
        std::fs::remove_file(&self.path)?;
        match std::fs::remove_file(self.path.with_extension("id")) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        std::fs::File::open(self.path.parent().context("ownership record parent")?)?.sync_all()?;
        Ok(())
    }
}

/// Reconcile abandoned Docker launches in the selected persistent ownership directory. Locked
/// entries belong to live controllers and are skipped. Unknown creates remain recorded and fail
/// recovery; no prune or name-only removal is ever used.
pub async fn reconcile_pending(directory: &Path) -> Result<Vec<StopProof>> {
    reconcile_on(Arc::new(DockerCli::connect().await?), directory).await
}

async fn reconcile_on(cli: Arc<DockerCli>, directory: &Path) -> Result<Vec<StopProof>> {
    state_dir(directory)?;
    let mut proofs = Vec::new();
    for entry in std::fs::read_dir(directory)? {
        let path = entry?.path();
        if path.extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        let mut file = match private_file(&path) {
            Ok(file) => file,
            Err(e)
                if e.downcast_ref::<std::io::Error>()
                    .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
            {
                continue
            }
            Err(e) => return Err(e),
        };
        match file.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => continue,
            Err(e) => return Err(anyhow!("lock Docker ownership record: {e}")),
        }
        // Another recovery may have removed this entry after our open but before our lock.
        // Never treat the still-open, unlinked inode as a new pending request.
        let current = match std::fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e.into()),
        };
        let opened = file.metadata()?;
        if current.dev() != opened.dev() || current.ino() != opened.ino() || current.nlink() != 1 {
            bail!("Docker ownership entry changed while acquiring its lock");
        }
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        let record: PendingRecord = serde_json::from_slice(&bytes)?;
        if record.version != 2 ||
            !valid_id(&record.owner) ||
            !valid_daemon_id(&record.daemon_id) ||
            path.file_stem().and_then(|s| s.to_str()) != Some(&record.owner)
        {
            bail!("invalid Docker ownership record version or owner");
        }
        if record.endpoint != cli.endpoint {
            continue;
        }
        if record.daemon_id != cli.daemon_id {
            bail!("Docker ownership record belongs to a different daemon at this endpoint; record retained");
        }
        let id = match private_file(&path.with_extension("id")) {
            Ok(mut f) => {
                let mut id = String::new();
                f.read_to_string(&mut id)?;
                if !valid_id(&id) {
                    bail!("invalid recorded Docker ID");
                }
                Some(id)
            }
            Err(e)
                if e.downcast_ref::<std::io::Error>()
                    .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
            {
                None
            }
            Err(e) => return Err(e),
        };
        let mut sandbox = DockerSandbox {
            name: record.name,
            id,
            owner: record.owner,
            cli: cli.clone(),
            claim: Some(PendingClaim { path, _lock: file }),
            create_resolved: false,
            stop: watch::channel(false).0,
            taken: false,
        };
        proofs.push(sandbox.teardown(Duration::ZERO).await?);
    }
    Ok(proofs)
}

fn absent(o: &cli::Out) -> bool {
    !o.ok && (o.why().contains("No such object") || o.why().contains("No such container"))
}

fn owner_token() -> Result<String> {
    let mut bytes = [0u8; 32];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(hex::encode(bytes))
}

/// The docker daemon answers; its server version.
pub async fn host_check() -> Result<String> {
    Ok(DockerCli::connect().await?.version)
}

/// Check the admitted Docker prototype host policy without starting a workload.
pub async fn prototype_host_check() -> Result<String> {
    let cli = DockerCli::connect().await?;
    crate::docker_host::admit(&cli, Path::new(&cli.program)).await
}

/// `docker image inspect` → (image id, repo digests), or None when absent.
pub async fn image_id(reference: &str) -> Result<Option<(String, Vec<String>)>> {
    image_id_on(&DockerCli::connect().await?, reference).await
}

async fn image_id_on(cli: &DockerCli, reference: &str) -> Result<Option<(String, Vec<String>)>> {
    let o = cli.args(&["image", "inspect", "--format", "{{json .}}", reference], cli.limit).await?;
    if !o.ok {
        if o.why().contains("No such image") || o.why().contains("No such object") {
            return Ok(None);
        }
        bail!("docker image inspect {reference}: {}", o.why());
    }
    let v: Value =
        serde_json::from_str(o.stdout.trim()).context("docker image inspect: not JSON")?;
    let id = v["Id"].as_str().context("docker image inspect: no Id")?.to_string();
    let repo = v["RepoDigests"]
        .as_array()
        .map(|a| a.iter().filter_map(|d| d.as_str().map(String::from)).collect());
    Ok(Some((id, repo.unwrap_or_default())))
}

fn arch() -> &'static str {
    if cfg!(target_arch = "aarch64") {
        "linux/arm64"
    } else {
        "linux/amd64"
    }
}

impl Provider for Docker {
    fn kind(&self) -> &'static str {
        "docker"
    }

    fn prepare<'a>(&'a self, image: &'a ImageSpec) -> BoxFut<'a, Result<PreparedImage>> {
        Box::pin(async move {
            let cli = self.host().await?;
            let runtime = cli.version.clone();
            let r = image.reference.as_str();
            let mut found = image_id_on(&cli, r).await?;
            if found.is_none() {
                let o = cli.args(&["pull", "--platform", arch(), r], PULL_LIMIT).await?;
                if !o.ok {
                    bail!("docker pull {r}: {} (or build it with `just guest`)", o.why());
                }
                found = image_id_on(&cli, r).await?;
            }
            let (id, repo) = found.ok_or_else(|| anyhow!("image {r}: not found after pull"))?;
            if let Some((_, d)) = r.split_once("@sha256:") &&
                !repo.iter().any(|x| x.ends_with(&format!("@sha256:{d}")))
            {
                bail!("image {r}: the local image's repo digests {repo:?} do not include the pinned one");
            }
            // Run by image id: immutable, so a re-tag between prepare and start cannot swap the
            // image.
            Ok(PreparedImage {
                reference: id.clone(),
                digest: id,
                digest_of: "image-id",
                index_digest: repo
                    .first()
                    .and_then(|d| d.split_once('@'))
                    .map(|(_, d)| d.to_string()),
                runtime,
            })
        })
    }

    fn start<'a>(&'a self, a: &'a AgentSandbox) -> BoxFut<'a, Result<Box<dyn Sandbox>>> {
        Box::pin(async move {
            prototype_budgets(&a.settings)?;
            let cli = self.host().await?;
            let name = crate::sandbox_name(&a.run, &a.agent)?;
            let owner = owner_token()?;
            let EdgeAddr::Unix(edge) = &a.edge else {
                bail!("{}: docker needs a unix edge socket", a.agent)
            };
            let edge_target = edge_guest_path(edge)?;
            if !std::fs::symlink_metadata(edge)?.file_type().is_socket() {
                bail!(
                    "Docker edge source must be an existing Unix socket, never a link or directory"
                );
            }
            // Retain the provider interface's path validation, but never mount, create or remove
            // that host path: the fixed root helper reads facts wholly inside Linux.
            facts_dir(&a.facts)?;
            let pids = pids_limit(a);
            let tmpfs = tmpfs_mounts(a)?;
            let mut args: Vec<String> = vec![
                "create".into(),
                "--name".into(),
                name.clone(),
                "--label".into(),
                format!("{OWNER_LABEL}={owner}"),
                "--network".into(),
                "none".into(),
                "--read-only".into(),
                "--cgroupns".into(),
                "private".into(),
                "--ipc".into(),
                "private".into(),
                "--entrypoint".into(),
                "/usr/local/bin/swarm-init".into(),
                "--cap-drop".into(),
                "ALL".into(),
            ];
            args.extend(edge_mount_args(edge, &edge_target, cfg!(target_os = "macos"))?);
            for (path, options) in &tmpfs {
                args.extend(["--tmpfs".into(), format!("{path}:{options}")]);
            }
            for c in CAPS {
                args.extend(["--cap-add".into(), (*c).into()]);
            }
            args.extend(
                [
                    "--security-opt",
                    "no-new-privileges",
                    "--log-driver",
                    "local",
                    "--log-opt",
                    &format!("max-size={DIAGNOSTIC_LOG_SIZE}"),
                    "--log-opt",
                    "max-file=1",
                    // Docker's local driver defaults compression on, which rejects max-file=1.
                    "--log-opt",
                    "compress=false",
                    "--pids-limit",
                    &pids.to_string(),
                    "--memory",
                    &format!("{}m", a.memory_mib),
                    "--memory-swap",
                    &format!("{}m", a.memory_mib),
                    "--cpus",
                    &a.cpus.to_string(),
                    "--user",
                    "0",
                    "--label",
                    &format!("openswarm.run={}", a.run),
                ]
                .map(String::from),
            );
            let own = [
                ("agent", a.agent.clone()),
                ("docker_prototype", "1".into()),
                ("transport", format!("unix:{edge_target}")),
                ("facts", format!("unix:{}", openswarm_proto::GUEST_FACTS_SOCK)),
            ];
            for (k, v) in crate::guest_env(a, &own)? {
                args.push("--env".into());
                args.push(format!("{k}={v}"));
            }
            args.push(a.image.reference.clone());
            let claim = PendingClaim::create(
                &self.state_dir,
                &owner,
                &name,
                &cli.endpoint,
                &cli.daemon_id,
            )?;
            let mut sb = DockerSandbox {
                name,
                id: None,
                owner,
                cli,
                claim: Some(claim),
                create_resolved: false,
                stop: watch::channel(false).0,
                taken: false,
            };
            let _permit = self.starts.acquire().await?;
            sb.create(&args).await?;
            // Inspect before executing guest code, then again after start. An ambiguous create
            // can leave only a stopped container, never an untracked running workload.
            if let Err(e) = verify(&sb, a, edge).await {
                return Err(sb.failed(e).await);
            }
            sb.start_container().await?;
            if let Err(e) = verify(&sb, a, edge).await {
                return Err(sb.failed(e).await);
            }
            Ok(Box::new(sb) as Box<dyn Sandbox>)
        })
    }
}

/// Validate the absolute host socket path and derive its fixed guest mount location.
fn edge_guest_path(edge: &Path) -> Result<String> {
    let file = edge.file_name().and_then(|n| n.to_str()).context("edge socket has no file name")?;
    edge.parent().filter(|d| d.is_absolute()).context("edge socket path must be absolute")?;
    if !file.bytes().all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c)) {
        bail!("edge socket name {file:?}: [A-Za-z0-9._-] only");
    }
    Ok(format!("{GUEST_EDGE_DIR}/{file}"))
}

/// Desktop's socket forwarding requires `--volume` for an individual AF_UNIX socket; its
/// `--mount` translation can reject the same existing host socket under `/socket_mnt`.
/// Both forms mount only the socket read-only, and the effective mount is checked afterward.
fn edge_mount_args(edge: &Path, target: &str, desktop: bool) -> Result<[String; 2]> {
    let source = edge.to_str().context("Docker edge socket path must be UTF-8")?;
    if desktop {
        if source.contains(':') {
            bail!("Docker Desktop edge socket path must not contain ':' for --volume syntax");
        }
        Ok(["--volume".into(), format!("{source}:{target}:ro")])
    } else {
        Ok(["--mount".into(), format!("type=bind,source={source},target={target},readonly")])
    }
}

/// Read the started container back: no network, the caps and mounts asked for, the pinned image.
async fn verify(sb: &DockerSandbox, a: &AgentSandbox, edge: &Path) -> Result<()> {
    let c = sb.cli.inspect(sb.container_id()?).await?.context("the owned container disappeared")?;
    if owned_id(&c, &sb.owner)? != sb.container_id()? {
        bail!("owned container ID changed during verification");
    }
    verify_config(&c, a, edge)
}

fn pids_limit(a: &AgentSandbox) -> u64 {
    a.settings
        .get("pids")
        .and_then(|p| p.parse::<u64>().ok())
        .unwrap_or(256)
        .saturating_add(PIDS_HEADROOM)
}

/// Refuse recipes whose fully populated, bounded logs cannot be exported. JSON byte arrays
/// require up to four wire bytes per stored byte (`255,`); reserve 256 more per chunk for
/// its keys, delimiters and bounded numeric fields. This deliberately assumes both streams
/// truncate in every episode, including their markers, instead of relying on short output.
/// Validate the Docker prototype's bounded retained facts and exported logs before allocation.
/// This pure check uses the same defaults and limits as container creation.
pub fn prototype_budgets(settings: &BTreeMap<String, String>) -> Result<()> {
    let number = |key: &str, default: u64, max: u64| -> Result<u64> {
        let n = settings
            .get(key)
            .map_or(Ok(default), |v| v.parse::<u64>())
            .with_context(|| format!("Docker prototype {key} must be an unsigned integer"))?;
        if n > max {
            bail!("Docker prototype {key} must be at most {max}");
        }
        Ok(n)
    };
    let episodes = number("episodes", 12, 1000)?;
    // Match swarm-init's normalized minimum, so an explicit zero cannot bypass the budget.
    let cap_kib = number("output_cap_kib", 1024, 1 << 20)?.max(1);
    let cap = cap_kib * 1024;
    let stored = cap + format!("\n[openswarm: truncated after {cap} bytes]\n").len() as u64;
    let per_episode = 2 * (4 * stored + stored.div_ceil(LOG_CHUNK_BYTES) * 256);
    if episodes * per_episode > LOG_EXPORT_LIMIT {
        bail!(
            "Docker prototype log budget for {episodes} episodes at {cap_kib} KiB per stream can exceed the 128 MiB export limit; reduce episodes to at most {} or lower output_cap_kib",
            LOG_EXPORT_LIMIT / per_episode
        );
    }
    // Logs and the facts socket stay in Linux, avoiding shared-filesystem permission semantics.
    // Reserve a page per directory/file and 1 MiB for socket and filesystem bookkeeping.
    if episodes * (2 * stored + 3 * 4096) + 1024 * 1024 > FACTS_TMPFS_MIB * 1024 * 1024 {
        bail!("Docker prototype episode logs exceed the {FACTS_TMPFS_MIB} MiB private facts tmpfs; reduce episodes or output_cap_kib");
    }
    // The separate /run tmpfs holds prompts and runner files;
    // conservatively reserve every 32 KiB prompt plus the guest's 16 MiB runner allowance.
    if 16 * 1024 * 1024 + episodes * 32 * 1024 > RUN_TMPFS_MIB * 1024 * 1024 {
        bail!("Docker prototype prompts and runner allowance exceed the {RUN_TMPFS_MIB} MiB /run tmpfs; reduce episodes");
    }
    Ok(())
}

fn tmpfs_mounts(a: &AgentSandbox) -> Result<Vec<(&'static str, String)>> {
    let size = |key: &str, default: u64| -> Result<u64> {
        let n = match a.settings.get(key) {
            Some(n) => n.parse::<u64>().with_context(|| format!("invalid {key}"))?,
            None => default,
        };
        if n == 0 || n > u64::from(a.memory_mib) {
            bail!("{key} must be positive and fit the container memory limit");
        }
        Ok(n)
    };
    Ok(vec![
        (
            "/tmp",
            format!("rw,nosuid,nodev,size={}m,mode=0700,uid=1000,gid=1000", size("tmp_mib", 16)?),
        ),
        (
            "/work",
            format!("rw,nosuid,nodev,size={}m,mode=0700,uid=1000,gid=1000", size("work_mib", 64)?),
        ),
        ("/run", format!("rw,nosuid,nodev,noexec,size={RUN_TMPFS_MIB}m,mode=0755")),
        (
            openswarm_proto::GUEST_RUN_DIR,
            format!("rw,nosuid,nodev,noexec,size={FACTS_TMPFS_MIB}m,mode=0700,uid=0,gid=0"),
        ),
    ])
}

fn verify_config(c: &Value, a: &AgentSandbox, edge: &Path) -> Result<()> {
    let hc = &c["HostConfig"];
    if hc["LogConfig"] !=
        serde_json::json!({
            "Type": "local",
            "Config": {"max-size": DIAGNOSTIC_LOG_SIZE, "max-file": "1", "compress": "false"}
        })
    {
        bail!(
            "docker diagnostics must use the local logging driver with max-size=1m, max-file=1 and compress=false"
        );
    }
    if c["Image"] != a.image.digest.as_str() {
        bail!("image {} (prepared {})", c["Image"], a.image.digest);
    }
    if hc["NetworkMode"] != "none" || hc["ReadonlyRootfs"] != true || hc["Privileged"] != false {
        bail!(
            "network {}, read-only {}, privileged {}",
            hc["NetworkMode"],
            hc["ReadonlyRootfs"],
            hc["Privileged"]
        );
    }
    let security: Vec<&str> = hc["SecurityOpt"]
        .as_array()
        .map(|v| v.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    if security != ["no-new-privileges"] && security != ["no-new-privileges=true"] {
        bail!("docker security options {security:?}: expected no-new-privileges only");
    }
    for (key, expected) in [
        ("Memory", u64::from(a.memory_mib) * 1024 * 1024),
        ("MemorySwap", u64::from(a.memory_mib) * 1024 * 1024),
        ("PidsLimit", pids_limit(a)),
        ("NanoCpus", u64::from(a.cpus) * 1_000_000_000),
    ] {
        if expected == 0 || hc[key].as_u64() != Some(expected) {
            bail!("docker {key} {} (expected {expected})", hc[key]);
        }
    }
    if hc["CgroupnsMode"] != "private" ||
        hc["PidMode"] != "" ||
        hc["IpcMode"] != "private" ||
        hc["UTSMode"] != ""
    {
        bail!("docker must use private cgroup, PID, IPC and UTS namespaces");
    }
    if c["Config"]["User"] != "0" ||
        c["Config"]["Entrypoint"] != serde_json::json!(["/usr/local/bin/swarm-init"])
    {
        bail!("docker must run the pinned swarm-init entrypoint as container root");
    }
    let expected_tmpfs: serde_json::Map<String, Value> = tmpfs_mounts(a)?
        .into_iter()
        .map(|(p, options)| (p.to_string(), Value::String(options)))
        .collect();
    if hc["Tmpfs"] != Value::Object(expected_tmpfs) {
        bail!("docker tmpfs mounts differ from the bounded requested mounts");
    }
    let drop: Vec<&str> = hc["CapDrop"]
        .as_array()
        .map(|v| v.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    if !drop.iter().any(|d| d.eq_ignore_ascii_case("ALL")) {
        bail!("cap drop {drop:?}");
    }
    let mut add: Vec<String> = hc["CapAdd"]
        .as_array()
        .map(|v| {
            v.iter()
                .filter_map(Value::as_str)
                .map(|c| c.trim_start_matches("CAP_").to_ascii_uppercase())
                .collect()
        })
        .unwrap_or_default();
    add.sort();
    let mut want: Vec<String> = CAPS.iter().map(|c| (*c).to_string()).collect();
    want.sort();
    if add != want {
        bail!("cap add {add:?} (want exactly {want:?})");
    }
    check_mounts(&c["Mounts"], edge)
}

/// Exactly one bind: the requested edge socket, read-only at its fixed guest path. Facts and
/// logs must never acquire a shared-filesystem bind, even one marked read-only.
fn check_mounts(mounts: &Value, edge: &Path) -> Result<()> {
    let list = mounts.as_array().map(Vec::as_slice).unwrap_or_default();
    let want = [(edge.display().to_string(), edge_guest_path(edge)?, false)];
    let mut got: Vec<(String, String, bool)> = list
        .iter()
        .map(|m| {
            if m["Type"] != "bind" {
                bail!("docker mounts must be bind mounts, got {}", m["Type"]);
            }
            let s = |k: &str| m[k].as_str().unwrap_or("").to_string();
            Ok((
                s("Source"),
                s("Destination"),
                m["RW"].as_bool().context("mount RW must be a boolean")?,
            ))
        })
        .collect::<Result<_>>()?;
    got.sort_by(|x, y| x.1.cmp(&y.1));
    let mut want: Vec<(String, String, bool)> = want.into_iter().collect();
    want.sort_by(|x, y| x.1.cmp(&y.1));
    if got != want {
        bail!("mounts (source, target, writable) {got:?}, want {want:?}");
    }
    Ok(())
}

fn valid_id(id: &str) -> bool {
    id.len() == 64 && id.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn valid_daemon_id(id: &str) -> bool {
    !id.is_empty() &&
        id.len() <= 128 &&
        id.bytes().all(|b| b.is_ascii_alphanumeric() || b"-:".contains(&b))
}

/// Docker names can be reused. Only the immutable ID of an object carrying this attempt's
/// unpredictable label may ever be started or removed, including after an ambiguous create.
fn owned_id(c: &Value, owner: &str) -> Result<String> {
    if c["Config"]["Labels"][OWNER_LABEL] != owner {
        bail!("container is not owned by this launch; left untouched");
    }
    let id = c["Id"]
        .as_str()
        .filter(|id| valid_id(id))
        .context("docker inspect: invalid container ID")?;
    Ok(id.to_string())
}

struct DockerSandbox {
    name: String,
    id: Option<String>,
    owner: String,
    cli: Arc<DockerCli>,
    claim: Option<PendingClaim>,
    create_resolved: bool,
    stop: watch::Sender<bool>,
    taken: bool,
}

impl DockerSandbox {
    fn container_id(&self) -> Result<&str> {
        self.id.as_deref().context("docker container has no verified immutable ID")
    }

    async fn create(&mut self, args: &[String]) -> Result<()> {
        if let Err(failure) = self.cli.check_daemon().await {
            // The request has not been sent. This is the one absence we can establish without
            // asking either daemon; retaining an unknown-create claim here would block recovery.
            if let Some(claim) = self.claim.take() &&
                let Err(cleanup) = claim.remove()
            {
                return Err(failure.context(format!("remove unissued Docker claim: {cleanup:#}")));
            }
            return Err(failure);
        }
        let result = self.cli.run(args, self.cli.limit).await;
        let id = match result {
            Ok(o) if o.ok => o.stdout.trim().to_string(),
            Ok(o) => return Err(self.failed(anyhow!("docker create: {}", o.why())).await),
            Err(e) => return Err(self.failed(e.context("docker create outcome is unknown; an unstarted container may still be created by the daemon")).await),
        };
        if !valid_id(&id) {
            return Err(self
                .failed(anyhow!("docker create returned an invalid container ID"))
                .await);
        }
        // A CLI exit (including exit 1 on a lost HTTP response) does not prove that the daemon
        // finished the request. Only a successful valid-ID reply resolves the create; otherwise
        // an absent label lookup must retain its durable claim for a late-created container.
        self.create_resolved = true;
        self.id = Some(id.clone());
        let claim = async {
            let c = self.cli.inspect(&id).await?.context("the created container disappeared")?;
            if owned_id(&c, &self.owner)? != id {
                bail!("docker create/inspect ID mismatch");
            }
            if let Some(claim) = &self.claim {
                claim.identified(&id)?;
            }
            Ok(())
        }
        .await;
        if let Err(e) = claim {
            return Err(self.failed(e).await);
        }
        Ok(())
    }

    async fn start_container(&mut self) -> Result<()> {
        if let Err(e) = self.cli.check_daemon().await {
            return Err(self.failed(e).await);
        }
        let result = self.cli.args(&["start", self.container_id()?], self.cli.limit).await;
        match result {
            Ok(o) if o.ok => Ok(()),
            Ok(o) => Err(self.failed(anyhow!("docker start: {}", o.why())).await),
            Err(e) => Err(self.failed(e.context("docker start outcome is unknown")).await),
        }
    }

    /// Keep the triggering failure even if cleanup fails. A create timeout is not proof that
    /// Docker stopped handling the request: report the ownership label for later reconciliation.
    async fn failed(&mut self, failure: anyhow::Error) -> anyhow::Error {
        match self.teardown(Duration::ZERO).await {
            Ok(_) => failure,
            Err(cleanup) => failure.context(format!(
                "docker cleanup incomplete for {} ({OWNER_LABEL}={}): {cleanup:#}",
                self.name, self.owner
            )),
        }
    }

    async fn teardown(&mut self, grace: Duration) -> Result<StopProof> {
        self.stop.send_modify(|s| *s = true);
        let mut checks = Vec::new();
        let found = if let Some(id) = &self.id {
            self.cli.inspect(id).await?
        } else {
            self.cli.find_owned(&self.owner).await?
        };
        if let Some(c) = found {
            let id = owned_id(&c, &self.owner)?;
            if self.id.as_ref().is_some_and(|known| known != &id) {
                bail!("docker inspect changed the owned container ID");
            }
            self.id = Some(id);
        } else if self.id.is_none() && !self.create_resolved {
            // A delayed create can complete after its CLI was killed. It has never been started;
            // retain the unknown outcome instead of claiming removal from a single absent read.
            bail!("no owned container is visible; create completion is unconfirmed");
        } else {
            if let Some(claim) = self.claim.take() {
                claim.remove()?;
            }
            let id = self.id.as_deref().unwrap_or(&self.name).to_string();
            checks.push(format!("docker inspect {id}: No such container"));
            return Ok(StopProof { provider: "docker", sandbox: id, checks });
        }
        let id = self.container_id()?.to_string();
        let t = grace.as_secs().to_string();
        self.cli.check_daemon().await?;
        // A failed/timed-out graceful stop must not skip the force removal attempt.
        let stopped = self.cli.args(&["stop", "--time", &t, &id], self.cli.limit + grace).await;
        checks.push(format!(
            "docker stop --time {t} {}: {}",
            id,
            match stopped {
                Ok(o) if o.ok => "ok".into(),
                Ok(o) => o.why(),
                Err(e) => e.to_string(),
            }
        ));
        self.cli.check_daemon().await?;
        let removed = self.cli.args(&["rm", "--force", &id], self.cli.limit).await;
        if self.cli.inspect(&id).await?.is_some() {
            bail!(
                "docker container {id} still exists after removal: {}",
                match removed {
                    Ok(o) => o.why(),
                    Err(e) => e.to_string(),
                }
            );
        }
        checks.push(format!("docker rm --force {id}: removed (absence verified)"));
        checks.push(format!("docker inspect {id}: No such container"));
        if let Some(claim) = self.claim.take() {
            claim.remove()?;
        }
        Ok(StopProof { provider: "docker", sandbox: id, checks })
    }
}

impl Sandbox for DockerSandbox {
    fn id(&self) -> &str {
        self.id.as_deref().unwrap_or(&self.name)
    }

    fn facts(&mut self) -> BoxFut<'_, Result<FactStream>> {
        Box::pin(async move {
            if std::mem::replace(&mut self.taken, true) {
                bail!("facts were already taken");
            }
            let id = self.container_id()?;
            let c = self.cli.inspect(id).await?.context("container missing before facts relay")?;
            if owned_id(&c, &self.owner)? != id {
                bail!("facts relay container ID mismatch");
            }
            let child = self
                .cli
                .command(&["exec", "--user", "0", id, "/usr/local/bin/swarm-init", "read-facts"])
                .spawn()?;
            read_child(child, self.stop.subscribe())
        })
    }

    fn collect_logs<'a>(&'a mut self, destination: &'a Path) -> BoxFut<'a, Result<()>> {
        Box::pin(async move {
            let id = self.container_id()?;
            let c = self.cli.inspect(id).await?.context("container missing before log export")?;
            if owned_id(&c, &self.owner)? != id {
                bail!("log export container ID mismatch");
            }
            let mut sink = LogSink::new(destination)?;
            // Docker retains PID 1's output after an early exit, when exec is no longer possible.
            // Save it first so the subsequent export failure does not erase the startup cause.
            let logs = self.cli.args(&["logs", id], self.cli.limit).await;
            match logs {
                Ok(logs) => {
                    save_init_log(destination, &logs.stdout, &logs.stderr)?;
                    if !logs.ok {
                        bail!("Docker init logs failed: {}", logs.why());
                    }
                }
                Err(e) => {
                    save_init_log(
                        destination,
                        "",
                        &format!("Docker init logs unavailable: {e:#}"),
                    )?;
                    return Err(e);
                }
            }
            let mut child = self
                .cli
                .command(&["exec", "--user", "0", id, "/usr/local/bin/swarm-init", "export-logs"])
                .spawn()?;
            let mut out = BufReader::new(child.stdout.take().context("log export stdout")?);
            let export = async {
                let mut total = 0usize;
                loop {
                    let mut line = Vec::new();
                    let n = (&mut out).take(64 * 1024 + 1).read_until(b'\n', &mut line).await?;
                    if n == 0 {
                        break;
                    }
                    total += n;
                    if total as u64 > LOG_EXPORT_LIMIT ||
                        n > 64 * 1024 ||
                        line.last() != Some(&b'\n')
                    {
                        bail!("Docker log export exceeded its bounds or ended inside a record");
                    }
                    let chunk: LogChunk = serde_json::from_slice(&line)?;
                    sink.chunk(chunk)?;
                }
                let status = child.wait().await?;
                if !status.success() {
                    bail!("Docker log export failed ({status})");
                }
                sink.finish()
            };
            tokio::time::timeout(Duration::from_secs(120), export)
                .await
                .context("Docker log export timed out")?
        })
    }

    fn stop(&mut self, grace: Duration) -> BoxFut<'_, Result<StopProof>> {
        Box::pin(self.teardown(grace))
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LogChunk {
    episode: u32,
    stream: String,
    offset: u64,
    data: Vec<u8>,
}

/// Diagnostics are bounded separately from byte-exact episode logs and live beside their root.
/// stderr comes first because init's refusal messages are its most useful startup evidence.
fn save_init_log(destination: &Path, stdout: &str, stderr: &str) -> Result<()> {
    const CAP: usize = 1024 * 1024;
    const MARKER: &[u8] = b"\n[openswarm: init log capture reached its 1 MiB bound]\n";
    let parent = destination.parent().context("init log destination has no parent")?;
    let metadata = std::fs::symlink_metadata(parent)?;
    if !metadata.is_dir() ||
        metadata.uid() != crate::sys::euid() ||
        metadata.permissions().mode() & 0o022 != 0
    {
        bail!("unsafe Docker init log directory");
    }
    let mut name =
        destination.file_name().context("init log destination has no name")?.to_os_string();
    name.push(".init.log");
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(parent.join(name))?;
    let parts = [
        b"[stderr]\n".as_slice(),
        stderr.as_bytes(),
        b"\n[stdout]\n".as_slice(),
        stdout.as_bytes(),
    ];
    let wanted: usize = parts.iter().map(|part| part.len()).sum();
    let mut left = CAP - MARKER.len();
    for part in parts {
        let n = left.min(part.len());
        file.write_all(&part[..n])?;
        left -= n;
    }
    if wanted > CAP - MARKER.len() {
        file.write_all(MARKER)?;
    }
    file.sync_all()?;
    std::fs::File::open(parent)?.sync_all()?;
    Ok(())
}

struct LogSink {
    directory: PathBuf,
    sizes: BTreeMap<(u32, String), u64>,
}

impl LogSink {
    fn new(directory: &Path) -> Result<Self> {
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(directory)?;
        let m = std::fs::symlink_metadata(directory)?;
        if !m.is_dir() || m.uid() != crate::sys::euid() || m.permissions().mode() & 0o022 != 0 {
            bail!("log export destination must be an owned directory without group/other write access");
        }
        Ok(Self { directory: directory.into(), sizes: BTreeMap::new() })
    }

    fn chunk(&mut self, c: LogChunk) -> Result<()> {
        if !(1..=1000).contains(&c.episode) ||
            !matches!(c.stream.as_str(), "stdout" | "stderr") ||
            c.data.len() as u64 > LOG_CHUNK_BYTES
        {
            bail!("invalid Docker log export record");
        }
        let key = (c.episode, c.stream.clone());
        let previous = self.sizes.get(&key).copied();
        if previous.unwrap_or(0) != c.offset || (previous.is_some() && c.data.is_empty()) {
            bail!("Docker log export offset is not contiguous");
        }
        let dir = self.directory.join(c.episode.to_string());
        if previous.is_none() {
            match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e.into()),
            }
        }
        let m = std::fs::symlink_metadata(&dir)?;
        if !m.is_dir() || m.uid() != crate::sys::euid() || m.permissions().mode() & 0o077 != 0 {
            bail!("unsafe Docker episode log directory");
        }
        let mut options = std::fs::OpenOptions::new();
        options.write(true).custom_flags(libc::O_NOFOLLOW).mode(0o600);
        if previous.is_none() {
            options.create_new(true);
        } else {
            options.append(true);
        }
        let mut file = options.open(dir.join(&c.stream))?;
        let m = file.metadata()?;
        if !m.is_file() ||
            m.nlink() != 1 ||
            m.uid() != crate::sys::euid() ||
            m.len() != c.offset ||
            m.permissions().mode() & 0o077 != 0
        {
            bail!("unsafe or changed Docker episode log file");
        }
        file.write_all(&c.data)?;
        file.sync_data()?;
        self.sizes.insert(key, c.offset + c.data.len() as u64);
        Ok(())
    }

    fn finish(self) -> Result<()> {
        let max = self.sizes.keys().map(|(n, _)| *n).max().unwrap_or(0);
        for n in 1..=max {
            for stream in ["stdout", "stderr"] {
                if !self.sizes.contains_key(&(n, stream.into())) {
                    bail!("Docker log export is missing episode {n} {stream}");
                }
            }
        }
        std::fs::File::open(&self.directory)?.sync_all()?;
        Ok(())
    }
}

#[cfg(test)]
#[path = "docker_lifecycle_tests.rs"]
mod lifecycle_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn mounts_are_checked_for_source_target_and_rw() {
        let e = Path::new("/r/sock/agent-1/edge.sock");
        let good = json!([
            {"Type": "bind", "Source": "/r/sock/agent-1/edge.sock", "Destination": "/run/openswarm-edge/edge.sock", "RW": false},
        ]);
        check_mounts(&good, e).unwrap();
        for (key, value) in [
            ("RW", json!(true)),
            ("RW", Value::Null),
            ("Source", json!("/r/sock/agent-1")),
            ("Source", json!("/r/sock/agent-2/edge.sock")),
            ("Destination", json!(GUEST_EDGE_DIR)),
            ("Type", json!("volume")),
        ] {
            let mut bad = good.clone();
            bad[0][key] = value;
            assert!(check_mounts(&bad, e).is_err(), "{key}");
        }
        for rw in [true, false] {
            let mut shared_facts = good.clone();
            shared_facts.as_array_mut().unwrap().push(json!({
                "Type":"bind", "Source":"/r/facts/agent-1",
                "Destination":openswarm_proto::GUEST_RUN_DIR, "RW":rw
            }));
            assert!(check_mounts(&shared_facts, e).is_err(), "facts must stay inside Linux");
        }
        assert!(check_mounts(&json!([]), e).is_err());
        assert!(check_mounts(&Value::Null, e).is_err());
    }
}
