//! `firecracker`: one KVM microVM per agent under the jailer (chroot, its own uid and gid, an empty
//! network namespace, a cgroup v2 leaf with cpu, memory and pids limits, Firecracker's seccomp
//! filters), with **no network device**: vsock only. Linux only, and the provider runs as root
//! because the jailer must (SPEC §3.1: so `openswarm run` cannot use it until it runs the host
//! services as their own users). SPEC §3.3, ADR 0002, `docs/SANDBOXES.md`.
//!
//! Per agent, under `<chroot base>/firecracker/<jail id>/root/`:
//! - `vmlinux` and `rootfs.ext4`: read-only bind mounts of the kernel and the read-only base drive
//!   built from the guest image by `scripts/build-rootfs.sh`, cached by image id. Each source is
//!   hashed once per provider and mounted from the verified descriptor, so every jail shares one
//!   inode and a start reads none of its bytes (`stage`). No scratch drive: `swarm-init` mounts
//!   `/tmp`, `/run` and `/work` as tmpfs, backed by guest memory on touch and bounded by `work_mib`
//!   and the VM's size.
//! - `vm.json`: kernel, boot args, the one drive, vCPUs and memory, `vsock {guest_cid 3, uds_path
//!   v.sock}`, no `network-interfaces`.
//! - `v.sock_4000`: the provider's listener, owned by the jail's uid. The guest dials CID 2 port
//!   4000, Firecracker connects here, and the provider copies bytes to and from the agent's
//!   `edge.sock` (which the edge created before the jail existed, SPEC §3.2). Nothing is parsed.
//! - `v.sock`: Firecracker's vsock socket. The provider connects, says `CONNECT 4001`, and reads
//!   facts from root's `swarm-init`.
//!
//! The serial console (guest output and Firecracker's own log) goes to `<facts dir>/console.log`,
//! at most 1 MiB; the rest is drained unread, never streamed to the host's console.

use std::{
    fmt::Write as _,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

use anyhow::{anyhow, bail, Context, Result};
use serde_json::json;
use sha2::{Digest, Sha256};
use tokio::{
    io::AsyncReadExt,
    net::{UnixListener, UnixStream},
    process::{Child, Command},
    sync::{watch, OnceCell, Semaphore},
    task::JoinHandle,
};

mod control;
mod evidence;
#[cfg(all(test, target_os = "linux"))]
mod native_tests;
mod pit;
mod stage;
pub use control::LifecycleControl;
pub use evidence::{StartupReadback, ThreadReadback, MAX_THREADS};
use openswarm_admission::{
    CgroupLimits, CgroupReadback, KernelTask, Seccomp, StartReadback, VmmReadback,
};
pub use stage::VerifiedArtifact;

use crate::{
    apple::make_private_dir, cli, facts::facts_dir, sys, AgentSandbox, BoxFut, EdgeAddr,
    FactStream, ImageSpec, PreparedImage, Provider, Sandbox, StartStep, StopProof,
};

/// The Firecracker and jailer release the provider was verified with.
pub const VERIFIED: &str = "v1.17.";
/// The guest's vsock CID (any value ≥ 3; each VM has its own vsock device, so all can use the
/// same).
pub const GUEST_CID: u32 = 3;
/// Boot arguments before the `openswarm.*` settings. Quiet console, no PCI, no legacy keyboard
/// probing, cgroup v2 only, the read-only base drive as root, `swarm-init` as init.
pub const BOOT_ARGS: &str = "console=ttyS0 8250.nr_uarts=1 quiet reboot=k panic=1 pci=off random.trust_cpu=on \
                             i8042.noaux i8042.nomux i8042.dumbkbd cgroup_no_v1=all root=/dev/vda ro rootfstype=ext4 \
                             init=/usr/local/bin/swarm-init";
/// The kernel's command line limit on x86 (COMMAND_LINE_SIZE), less the terminating NUL.
pub const MAX_CMDLINE: usize = 2047;
/// The jail uids (and gids) are taken from here up: far above login users and the usual
/// subordinate-id ranges.
pub const UID_BASE: u32 = 2_000_000;
const UID_SPAN: u32 = 100_000;
/// Firecracker's own memory on top of the guest's, in the jail's `memory.max`.
const VMM_OVERHEAD_MIB: u64 = 128;
/// The jail's `pids.max`: Firecracker's threads (one per vCPU, the VMM, the event loop) with room
/// to spare.
const PIDS_MAX: u32 = 64;
/// The most of the serial console kept per VM.
const CONSOLE_CAP: u64 = 1 << 20;
/// Concurrent guest connections to the edge relayed per VM (the guest's forwarder allows as many).
const RELAY_CONNS: usize = 64;
const CLI_LIMIT: Duration = Duration::from_secs(30);
/// How long the jailer may take to become Firecracker in its jail.
const EXEC_LIMIT: Duration = Duration::from_secs(10);
const CGROUP_ROOT: &str = "/sys/fs/cgroup";
/// The parent cgroup the jailer puts each VM's leaf under (its default).
const PARENT_CGROUP: &str = "firecracker";
const NETNS_DIR: &str = "/run/netns";

/// Where things are on this host. Defaults, each overridable by the environment of the process that
/// runs the provider: `OPENSWARM_FC_KERNEL` (`/opt/openswarm/kernels/vmlinux`),
/// `OPENSWARM_FC_DRIVES` (`$HOME/.cache/openswarm/drives`), `OPENSWARM_FC_CHROOT`
/// (`/srv/openswarm/jail`). `firecracker` and `jailer` are found on `PATH`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    pub kernel: PathBuf,
    pub drives: PathBuf,
    pub chroot_base: PathBuf,
}

impl Config {
    pub fn from_env() -> Config {
        let var = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty()).map(PathBuf::from);
        let home = var("HOME").unwrap_or_else(|| PathBuf::from("/root"));
        Config {
            kernel: var("OPENSWARM_FC_KERNEL")
                .unwrap_or_else(|| PathBuf::from("/opt/openswarm/kernels/vmlinux")),
            drives: var("OPENSWARM_FC_DRIVES")
                .unwrap_or_else(|| home.join(".cache/openswarm/drives")),
            chroot_base: var("OPENSWARM_FC_CHROOT")
                .unwrap_or_else(|| PathBuf::from("/srv/openswarm/jail")),
        }
    }
}

/// What the host check found, once per provider.
#[derive(Debug, Clone)]
struct Host {
    firecracker: PathBuf,
    jailer: PathBuf,
    kernel: PathBuf,
    runtime: String,
    ip: PathBuf,
}

/// Root-sealed executable paths. No executable is searched on PATH in owned mode.
#[derive(Clone)]
pub struct PinnedTools {
    pub firecracker: PathBuf,
    pub jailer: PathBuf,
    pub ip: PathBuf,
}

pub struct Firecracker {
    cfg: Config,
    starts: Semaphore,
    host: OnceCell<Host>,
    pinned: Option<PinnedTools>,
    /// Sources hashed once, shared by every start of this provider.
    sealed: Arc<stage::Sealed>,
}

impl Firecracker {
    pub fn new(cfg: Config, start_parallel: u32) -> Result<Firecracker> {
        if !cfg!(target_os = "linux") {
            bail!("the firecracker provider needs Linux with KVM (docs/SANDBOXES.md): use apple on macOS");
        }
        for (what, p) in
            [("kernel", &cfg.kernel), ("drives", &cfg.drives), ("chroot base", &cfg.chroot_base)]
        {
            if !p.is_absolute() {
                bail!("firecracker {what} path {} must be absolute", p.display());
            }
        }
        Ok(Firecracker {
            cfg,
            starts: Semaphore::new(start_parallel.clamp(1, 64) as usize),
            host: OnceCell::new(),
            pinned: None,
            sealed: Arc::default(),
        })
    }

    /// Native helper construction from sealed root configuration.
    pub fn pinned(cfg: Config, tools: PinnedTools, start_parallel: u32) -> Result<Self> {
        for path in [&tools.firecracker, &tools.jailer, &tools.ip] {
            if !path.is_absolute() {
                bail!("pinned tools must be absolute");
            }
        }
        let mut provider = Self::new(cfg, start_parallel)?;
        provider.pinned = Some(tools);
        Ok(provider)
    }

    /// Carry the native helper's mandatory verification into this provider before any START.
    /// Each opaque proof owns the hashed descriptor; its identity must still match the reopened
    /// path, with final guest-readable permissions. Refuse observable identity changes since
    /// verification. The trusted root owner must keep these sources immutable for the provider's
    /// lifetime; metadata cannot detect every privileged in-place write. Matching identities are
    /// not hashed again on their first START.
    pub fn with_verified_artifacts(
        self,
        artifacts: impl IntoIterator<Item = (PathBuf, VerifiedArtifact)>,
    ) -> Result<Self> {
        if self.pinned.is_none() {
            bail!("verified artifact handoff requires a pinned native provider");
        }
        for (path, verified) in artifacts {
            self.sealed.retain(&path, verified)?;
        }
        Ok(self)
    }

    async fn host(&self) -> Result<&Host> {
        self.host.get_or_try_init(|| host_check(&self.cfg, self.pinned.as_ref())).await
    }
}

/// The first line of `<bin> --version`, which must be the verified release.
pub async fn version(bin: &str) -> Result<String> {
    let o = clean_args(Path::new(bin), &["--version"], CLI_LIMIT).await?;
    if !o.ok {
        bail!("{bin} --version: {}", o.why());
    }
    let v = o.stdout.lines().next().unwrap_or("").trim().to_string();
    if !v.contains(VERIFIED) {
        bail!("{bin}: {v:?}: the provider was verified with {VERIFIED}x");
    }
    Ok(v)
}

/// Bounded root command with sealed executable, fixed argv and no inherited environment.
async fn clean_args(program: &Path, args: &[&str], limit: Duration) -> Result<cli::Out> {
    let mut child = Command::new(program)
        .args(args)
        .env_clear()
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let mut stdout = child.stdout.take().context("stdout pipe")?;
    let mut stderr = child.stderr.take().context("stderr pipe")?;
    let work = async {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let read_out = async {
            (&mut stdout).take(65537).read_to_end(&mut out).await?;
            Ok::<_, std::io::Error>(())
        };
        let read_err = async {
            (&mut stderr).take(65537).read_to_end(&mut err).await?;
            Ok::<_, std::io::Error>(())
        };
        tokio::try_join!(read_out, read_err)?;
        if out.len() > 65536 || err.len() > 65536 {
            bail!("fixed command output exceeded bound");
        }
        let status = child.wait().await?;
        Ok(cli::Out {
            ok: status.success(),
            code: status.code(),
            stdout: String::from_utf8_lossy(&out).into_owned(),
            stderr: String::from_utf8_lossy(&err).into_owned(),
        })
    };
    match tokio::time::timeout(limit, work).await {
        Ok(Ok(out)) => Ok(out),
        outcome => {
            let _kill = child.start_kill();
            child.wait().await?;
            bail!("fixed root command failed or timed out: {outcome:?}");
        }
    }
}

// The wire receipt keeps its existing effective-capabilities field. Admission additionally
// refuses permitted or ambient capabilities before publishing any startup evidence.
fn verify_zero_capabilities(status: &str) -> Result<u64> {
    for name in ["CapEff:", "CapPrm:", "CapAmb:"] {
        let mut fields = status.lines().filter_map(|line| line.strip_prefix(name));
        let value = fields.next().context("thread capability field missing")?.trim();
        if fields.next().is_some() ||
            value.len() != 16 ||
            !value.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            bail!("thread capability field malformed or repeated");
        }
        if u64::from_str_radix(value, 16)? != 0 {
            bail!("VMM thread retains capabilities in {name}");
        }
    }
    Ok(0)
}

fn verify_threads(pid: u32, uid: u32, vcpus: u32) -> Result<Vec<ThreadReadback>> {
    let mut threads = Vec::new();
    for entry in std::fs::read_dir(format!("/proc/{pid}/task"))? {
        if threads.len() >= MAX_THREADS {
            bail!("VMM thread bound exceeded");
        }
        let entry = entry?;
        let status = pit::read(entry.path().join("status"))?;
        let field =
            |name: &str| status.lines().find_map(|line| line.strip_prefix(name).map(str::trim));
        let ids = |key: &str| -> Result<[u32; 4]> {
            let values = field(key)
                .context("thread identity missing")?
                .split_whitespace()
                .map(str::parse)
                .collect::<Result<Vec<u32>, _>>()?;
            values.try_into().map_err(|_| anyhow!("thread identity shape"))
        };
        let thread = ThreadReadback {
            tid: entry.file_name().to_string_lossy().parse()?,
            uids: ids("Uid:")?,
            gids: ids("Gid:")?,
            effective_capabilities: verify_zero_capabilities(&status)?,
            seccomp: field("Seccomp:").context("seccomp missing")?.parse()?,
            seccomp_filters: field("Seccomp_filters:")
                .context("seccomp filter count missing")?
                .parse()?,
        };
        if thread.uids != [uid; 4] ||
            thread.gids != [uid; 4] ||
            thread.effective_capabilities != 0 ||
            thread.seccomp != 2 ||
            thread.seccomp_filters == 0
        {
            bail!("VMM thread confinement incomplete");
        }
        threads.push(thread);
    }
    if threads.len() < vcpus as usize + 1 {
        bail!("VMM thread readback lacks registered vCPU threads");
    }
    threads.sort_by_key(|thread| thread.tid);
    Ok(threads)
}

/// sha256 of a file, read in the blocking pool.
async fn file_sha256(p: &Path) -> Result<String> {
    let p = p.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let mut f = std::fs::File::open(&p).with_context(|| format!("{}", p.display()))?;
        let mut h = Sha256::new();
        std::io::copy(&mut f, &mut h).with_context(|| format!("{}", p.display()))?;
        Ok(hex::encode(h.finalize()))
    })
    .await?
}

async fn host_check(cfg: &Config, tools: Option<&PinnedTools>) -> Result<Host> {
    if sys::euid() != 0 {
        bail!("the firecracker provider runs as root: the jailer needs it (docs/SANDBOXES.md)");
    }
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/kvm")
        .context("/dev/kvm (read-write)")?;
    if !Path::new(CGROUP_ROOT).join("cgroup.controllers").is_file() {
        bail!("{CGROUP_ROOT} is not cgroup v2 (the jailer is run with --cgroup-version 2)");
    }
    let mut found = Vec::new();
    for (bin, pinned) in
        [("firecracker", tools.map(|t| &t.firecracker)), ("jailer", tools.map(|t| &t.jailer))]
    {
        let path = pinned
            .cloned()
            .or_else(|| cli::which(bin))
            .ok_or_else(|| anyhow!("{bin}: not on PATH"))?;
        let v = version(path.to_str().context("executable path")?).await?;
        found.push((path, v));
    }
    let ip =
        tools.map(|t| t.ip.clone()).or_else(|| cli::which("ip")).context("ip executable absent")?;
    let kernel =
        file_sha256(&cfg.kernel).await.with_context(|| "the guest kernel (OPENSWARM_FC_KERNEL)")?;
    let (jailer, jv) = found.pop().expect("two");
    let (firecracker, fv) = found.pop().expect("two");
    let runtime = format!("{fv}, {jv}, kernel {} sha256:{kernel}", cfg.kernel.display());
    Ok(Host { firecracker, jailer, kernel: cfg.kernel.clone(), runtime, ip })
}

/// `sha256:<64 hex>`
fn is_digest(s: &str) -> bool {
    s.strip_prefix("sha256:")
        .is_some_and(|h| h.len() == 64 && h.bytes().all(|c| c.is_ascii_hexdigit()))
}

/// The cached base drive for an image id and the sha256 recorded beside it.
pub fn drive_paths(drives: &Path, image_id: &str) -> Result<(PathBuf, PathBuf)> {
    if !is_digest(image_id) {
        bail!("image id {image_id:?} is not sha256:<64 hex>");
    }
    let hex = &image_id["sha256:".len()..];
    Ok((drives.join(format!("{hex}.ext4")), drives.join(format!("{hex}.ext4.sha256"))))
}

/// `os-<run>-<agent short name>` with every byte the jailer refuses (it takes `[A-Za-z0-9-]`, ≤ 64)
/// made `-`.
pub fn jail_id(run: &str, agent: &str) -> Result<String> {
    let name = crate::sandbox_name(run, agent)?;
    let id: String =
        name.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '-' }).collect();
    if id.len() > 64 {
        bail!("jail id {id:?} is over 64 bytes (the jailer's limit): use a shorter run id");
    }
    Ok(id)
}

/// A setting value on the kernel command line: everything but `[A-Za-z0-9._~/:,@+-]`
/// percent-encoded (`swarm-init` decodes it), so a value is one word and cannot add a kernel
/// parameter.
fn pct(v: &str) -> String {
    let mut out = String::with_capacity(v.len());
    for b in v.bytes() {
        if b.is_ascii_alphanumeric() || b"._~/:,@+-".contains(&b) {
            out.push(b as char);
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

/// The kernel command line: [`BOOT_ARGS`], then `openswarm.<key>=<value>` for the provider's own
/// settings and the caller's (checked by the guest environment validator).
pub fn boot_args(a: &AgentSandbox) -> Result<String> {
    let own = [("agent", a.agent.clone()), ("transport", "vsock".to_string())];
    let mut s = BOOT_ARGS.to_string();
    for (k, v) in crate::guest_env(a, &own)? {
        let key = k.strip_prefix("OPENSWARM_").unwrap_or(&k).to_ascii_lowercase();
        let _ = write!(s, " openswarm.{key}={}", pct(&v));
    }
    if s.len() > MAX_CMDLINE {
        bail!(
            "{}: the kernel command line is {} bytes, over {MAX_CMDLINE} (shorter settings)",
            a.agent,
            s.len()
        );
    }
    Ok(s)
}

/// A template's kernel command line: [`BOOT_ARGS`], `openswarm.template=1`, vsock, the caller's
/// settings and **no** agent (identity is bound after restore, never frozen into the snapshot).
pub fn template_boot_args(a: &AgentSandbox) -> Result<String> {
    let own = [("template", "1".to_string()), ("transport", "vsock".to_string())];
    let mut s = BOOT_ARGS.to_string();
    for (k, v) in crate::guest_env(a, &own)? {
        let key = k.strip_prefix("OPENSWARM_").unwrap_or(&k).to_ascii_lowercase();
        let _ = write!(s, " openswarm.{key}={}", pct(&v));
    }
    if s.len() > MAX_CMDLINE {
        bail!("template kernel command line is {} bytes, over {MAX_CMDLINE}", s.len());
    }
    Ok(s)
}

/// `vm.json` for `firecracker --no-api --config-file`: paths are inside the jail. No
/// `network-interfaces`.
pub fn vm_config(a: &AgentSandbox, boot_args: &str) -> Result<serde_json::Value> {
    if !(1..=32).contains(&a.cpus) {
        bail!("{}: cpus = {}: Firecracker takes 1..=32 vCPUs", a.agent, a.cpus);
    }
    if a.memory_mib < 128 {
        bail!("{}: memory_mib = {}: at least 128", a.agent, a.memory_mib);
    }
    Ok(json!({
        "boot-source": {"kernel_image_path": "vmlinux", "boot_args": boot_args},
        "drives": [{"drive_id": "rootfs", "path_on_host": "rootfs.ext4", "is_root_device": true, "is_read_only": true}],
        "machine-config": {"vcpu_count": a.cpus, "mem_size_mib": a.memory_mib, "smt": false},
        "vsock": {"guest_cid": GUEST_CID, "uds_path": "v.sock"},
    }))
}

/// The jail's cgroup v2 limits, as `--cgroup` arguments.
pub fn cgroup_limits(a: &AgentSandbox) -> [String; 3] {
    [
        format!("cpu.max={} 100000", u64::from(a.cpus) * 100_000),
        format!("memory.max={}", (u64::from(a.memory_mib) + VMM_OVERHEAD_MIB) << 20),
        format!("pids.max={PIDS_MAX}"),
    ]
}

impl Provider for Firecracker {
    fn kind(&self) -> &'static str {
        "firecracker"
    }

    fn prepare<'a>(&'a self, image: &'a ImageSpec) -> BoxFut<'a, Result<PreparedImage>> {
        Box::pin(async move {
            let host = self.host().await?;
            let r = image.reference.as_str();
            let id = if is_digest(r) {
                r.to_string()
            } else {
                match crate::docker::image_id(r).await {
                    Ok(Some((id, _))) => id,
                    Ok(None) => bail!("image {r}: not in docker's store (build it: just guest)"),
                    Err(e) => {
                        return Err(e.context(format!(
                            "image {r}: name it by id (sha256:…) or install docker"
                        )))
                    }
                }
            };
            let (drive, sum) = drive_paths(&self.cfg.drives, &id)?;
            let want = std::fs::read_to_string(&sum).map(|s| s.trim().to_string()).map_err(|e| {
                anyhow!(
                    "image {r} ({id}): no drive at {}: {e}; build it: sudo scripts/build-rootfs.sh {r}",
                    sum.display()
                )
            })?;
            let got = file_sha256(&drive).await?;
            if got != want {
                bail!(
                    "{}: sha256 {got}, but {} says {want}: rebuild it",
                    drive.display(),
                    sum.display()
                );
            }
            Ok(PreparedImage {
                reference: drive.display().to_string(),
                digest: id,
                digest_of: "image-id",
                index_digest: None,
                runtime: format!("{}; drive sha256:{got}", host.runtime),
            })
        })
    }

    fn start<'a>(&'a self, a: &'a AgentSandbox) -> BoxFut<'a, Result<Box<dyn Sandbox>>> {
        Box::pin(async move {
            self.start_owned(
                a,
                &jail_id(&a.run, &a.agent)?,
                Arc::new(LifecycleControl::default()),
                None,
            )
            .await
        })
    }
}

impl Firecracker {
    /// Start under caller-retained cancellation ownership. The caller MUST retain and join this
    /// future.
    pub async fn start_owned(
        &self,
        a: &AgentSandbox,
        id: &str,
        control: Arc<LifecycleControl>,
        upstream_uid: Option<u32>,
    ) -> Result<Box<dyn Sandbox>> {
        self.start_owned_observed(a, id, control, upstream_uid, None).await
    }

    /// The existing owned, non-admitted start with optional fixed provider progress. This
    /// shares the native provider stages but does not establish registered helper admission.
    /// The caller retains and joins the future; progress is not reclamation proof.
    pub async fn start_owned_observed(
        &self,
        a: &AgentSandbox,
        id: &str,
        control: Arc<LifecycleControl>,
        upstream_uid: Option<u32>,
        mut progress: Option<&mut crate::startup::Progress>,
    ) -> Result<Box<dyn Sandbox>> {
        if let Some(progress) = &mut progress {
            progress.coverage(crate::startup::Coverage::Cold);
        }
        crate::startup::enter(&mut progress, crate::startup::Stage::Preflight);
        let result = async {
            if self.pinned.is_some() {
                bail!("pinned launches require a registered admission plan");
            }
            Ok(Box::new(
                self.start_native(
                    a,
                    id,
                    control,
                    upstream_uid,
                    None,
                    OwnedVmRecipe::agent(),
                    progress.as_deref_mut(),
                )
                .await?,
            ) as Box<dyn Sandbox>)
        }
        .await;
        if let Some(progress) = &mut progress {
            progress.end(result.is_ok());
        }
        result
    }

    /// Start only with the exact limits from the frozen root admission plan.
    pub async fn start_admitted(
        &self,
        a: &AgentSandbox,
        id: &str,
        control: Arc<LifecycleControl>,
        upstream_uid: u32,
        admitted: Arc<CgroupLimits>,
        recipe: OwnedVmRecipe,
    ) -> Result<(Box<dyn Sandbox>, StartupReadback)> {
        self.start_admitted_observed(a, id, control, upstream_uid, admitted, recipe, None).await
    }

    /// The admitted start with optional caller-owned, fixed provider progress. The original
    /// admission/cleanup behavior is unchanged. Progress survives errors and dropped futures;
    /// its incomplete intervals do not prove cleanup. No observer callback is executed.
    #[allow(clippy::too_many_arguments)] // Additive observation preserves the existing arguments.
    pub async fn start_admitted_observed(
        &self,
        a: &AgentSandbox,
        id: &str,
        control: Arc<LifecycleControl>,
        upstream_uid: u32,
        admitted: Arc<CgroupLimits>,
        recipe: OwnedVmRecipe,
        mut progress: Option<&mut crate::startup::Progress>,
    ) -> Result<(Box<dyn Sandbox>, StartupReadback)> {
        if let Some(progress) = &mut progress {
            progress.coverage(match &recipe.launch {
                VmLaunch::Cold => crate::startup::Coverage::Cold,
                VmLaunch::Template => crate::startup::Coverage::TemplatePartial,
                VmLaunch::Restore(_) => crate::startup::Coverage::RestorePartial,
            });
        }
        crate::startup::enter(&mut progress, crate::startup::Stage::Preflight);
        let result = async {
            if self.pinned.is_none() {
                bail!("admitted launch requires pinned tools");
            }
            let sandbox = self
                .start_native(
                    a,
                    id,
                    control,
                    Some(upstream_uid),
                    Some(admitted),
                    recipe,
                    progress.as_deref_mut(),
                )
                .await?;
            let startup = sandbox.startup.clone().context("admitted startup evidence missing")?;
            Ok((Box::new(sandbox) as Box<dyn Sandbox>, startup))
        }
        .await;
        if let Some(progress) = &mut progress {
            progress.end(result.is_ok());
        }
        result
    }

    #[allow(clippy::too_many_arguments)] // Fixed provider progress is not a launch authority.
    async fn start_native(
        &self,
        a: &AgentSandbox,
        id: &str,
        control: Arc<LifecycleControl>,
        upstream_uid: Option<u32>,
        admitted: Option<Arc<CgroupLimits>>,
        recipe: OwnedVmRecipe,
        mut progress: Option<&mut crate::startup::Progress>,
    ) -> Result<FcSandbox> {
        if id.is_empty() ||
            id.len() > 64 ||
            !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            bail!("invalid owned jail identity");
        }
        let host = self.host().await?.clone();
        let EdgeAddr::Unix(edge) = &a.edge else {
            bail!("firecracker needs a unix edge socket");
        };
        let fdir = facts_dir(&a.facts)?;
        make_private_dir(fdir)?;
        let args = match recipe.launch {
            VmLaunch::Template => template_boot_args(a)?,
            _ => boot_args(a)?,
        };
        recipe.validate()?;
        let mut vm = vm_config(a, &args)?;
        if recipe.bundle.is_some() {
            vm["drives"].as_array_mut().context("drives array missing")?.push(json!({
                "drive_id": "world", "path_on_host": WORLD_DRIVE, "is_root_device": false,
                "is_read_only": true
            }));
        }
        let drive = PathBuf::from(&a.image.reference);
        let _permit = crate::startup::permit(&self.starts, &mut progress).await?;
        crate::startup::enter(&mut progress, crate::startup::Stage::Claim);
        // Native-only stage marks (`admitted`): the development path's `start.run`/`start.verify`
        // and their sum identity stay as they were.
        let queued = Instant::now();
        if control.cancelled() {
            bail!("owned start cancelled");
        }
        let jail = self.cfg.chroot_base.join("firecracker").join(id);
        let claim_base = if self.pinned.is_some() {
            PathBuf::from("/var/lib/openswarm-lifecycle")
        } else {
            self.cfg.chroot_base.clone()
        };
        // The host-wide PIT creation lock is taken later, in `launch`, around only the jailer
        // spawn and the PIT placement: claiming, the namespace and staging run concurrently.
        control.begin_claim()?;
        let uid = claim_uid(&claim_base, id)?;
        control.register_claim(claim_base.join("uids").join(uid.to_string()))?;
        let claimed = Instant::now();
        let (stop, _) = watch::channel(false);
        let mut sb = FcSandbox {
            id: id.into(),
            agent: a.agent.clone(),
            jail,
            chroot_base: self.cfg.chroot_base.clone(),
            claim_base,
            uid,
            child: None,
            pid: None,
            relay: None,
            console_tasks: Vec::new(),
            console: Vec::new(),
            console_log: fdir.join("console.log"),
            stop,
            taken: false,
            started: Instant::now(),
            steps: if admitted.is_some() {
                vec![
                    StartStep { phase: "start.queue", end: queued },
                    StartStep { phase: "start.claim", end: claimed },
                ]
            } else {
                Vec::new()
            },
            control,
            ip: host.ip.clone(),
            upstream_uid,
            admitted,
            startup: None,
            pit: None,
            pit_baseline: None,
            creation_lock: None,
            sealed: self.sealed.clone(),
            recipe,
        };
        if let Err(error) = sb.launch(a, &host, edge, &drive, &vm, progress.as_deref_mut()).await {
            // A failed start keeps the creation lock through its teardown: its PIT check compares
            // against the baseline, and no other VM may be created meanwhile.
            if let Some(progress) = &mut progress {
                progress.end(false);
                progress.enter(crate::startup::Stage::Cleanup);
                progress.cleanup(crate::startup::Cleanup::Incomplete);
            }
            let cleaned = sb.teardown(Duration::ZERO).await;
            if let Some(progress) = &mut progress {
                progress.end(cleaned.is_ok());
                progress.cleanup(if cleaned.is_ok() {
                    crate::startup::Cleanup::ReturnedComplete
                } else {
                    crate::startup::Cleanup::Failed
                });
            }
            return match cleaned {
                Ok(_) => Err(error.context("owned firecracker start; cleanup proved")),
                Err(cleanup) => {
                    Err(anyhow!("owned start failed: {error:#}; cleanup incomplete: {cleanup:#}"))
                }
            };
        }
        sb.creation_lock = None;
        Ok(sb)
    }
}

/// Detach the artifact bind mounts under a jail's `root` (nothing mounted is not an error). Owners
/// that reclaim a crashed helper's jail call this before removing it.
pub fn unbind_jail(root: &Path) -> Result<()> {
    stage::unbind(root)
}

/// A custom world's registered raw drive (`src/docs/WORLD_DRIVES.md`): the helper's verified
/// sealed copy and the pin the jail copy must hash to before Firecracker is configured with it.
#[derive(Debug, Clone)]
pub struct WorldDrive {
    pub path: PathBuf,
    pub sha256: String,
    pub max_bytes: u64,
}

/// The jail's name for the world drive.
pub const WORLD_DRIVE: &str = "world.drive";

/// Native-only immutable deployment choices supplied by the root registration adapter.
#[derive(Debug, Clone)]
pub struct OwnedVmRecipe {
    pub bundle: Option<WorldDrive>,
    pub upstream_port: u32,
    pub single_connection: bool,
    /// Cold boot (unchanged), a template build or a warm restore (`docs/RUST_SNAPSHOTS.md`).
    pub launch: VmLaunch,
}

/// The jail-relative Firecracker API socket of a template build or a restore. A cold boot runs
/// `--no-api` and has none.
pub const API_SOCK: &str = "api.sock";

/// How an owned VM comes up.
#[derive(Debug, Clone, Default)]
pub enum VmLaunch {
    /// `--no-api --config-file vm.json`, as before.
    #[default]
    Cold,
    /// `--api-sock api.sock --config-file vm.json` with `openswarm.template=1` and no agent on the
    /// command line; the helper pauses it and calls `/snapshot/create` through the socket.
    Template,
    /// `--api-sock api.sock` only: the verified template is staged into the jail, loaded and
    /// resumed through the socket before the start readback, then bound with one `RestoreBind`.
    Restore(RestoreLaunch),
}

/// What a restore needs from the helper; taken once by `launch`.
#[derive(Debug, Clone)]
pub struct RestoreLaunch {
    /// The template verified by descriptor; staged by copy from those descriptors.
    pub template: Arc<std::sync::Mutex<Option<crate::snapshot::VerifiedTemplate>>>,
    /// The recipe's run-settings delta for the bound guest.
    pub bind_settings: std::collections::BTreeMap<String, String>,
    pub bind_retry_ms: u64,
    /// Set to the wall-clock seconds the `RestoreBind` carried, for the `bound` fact check.
    pub bind_realtime_s: Arc<std::sync::atomic::AtomicI64>,
}

impl OwnedVmRecipe {
    pub fn agent() -> Self {
        Self {
            bundle: None,
            upstream_port: openswarm_proto::VSOCK_EDGE_PORT,
            single_connection: false,
            launch: VmLaunch::Cold,
        }
    }
    fn validate(&self) -> Result<()> {
        if !matches!((self.upstream_port, self.single_connection), (4000, false) | (4002, true)) ||
            (self.bundle.is_some() && !self.single_connection) ||
            (!matches!(self.launch, VmLaunch::Cold) && self.upstream_port != 4000)
        {
            bail!("unsupported owned relay recipe");
        }
        Ok(())
    }
}

/// Lock `<chroot base>/uids/.lock` (flock, exclusive) until the returned file is dropped. Every
/// claim and release of a jail uid holds it, across processes.
fn lock_uids(base: &Path) -> Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    let dir = base.join("uids");
    make_private_dir(&dir)?;
    let p = dir.join(".lock");
    let f = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .mode(0o600)
        .open(&p)
        .with_context(|| format!("{}", p.display()))?;
    use std::os::unix::fs::MetadataExt;
    let metadata = f.metadata()?;
    if !metadata.is_file() ||
        metadata.uid() != sys::euid() ||
        metadata.nlink() != 1 ||
        metadata.mode() & 0o077 != 0
    {
        bail!("unsafe allocator lock");
    }
    f.lock().with_context(|| format!("lock {}", p.display()))?;
    Ok(f)
}

/// Make the jail's directory and claim a uid for it: `<chroot base>/uids/<uid>`, holding the jail
/// id. A retained claim or incomplete publication always occupies its UID, even if its jail
/// directory is absent. Independent orphan recovery is required before any such claim is freed.
///
/// Directory creation and complete claim publication run under [`lock_uids`]. Teardown releases
/// only its exact claim after independently proving that the owned resources and processes are
/// gone; another start never takes ownership merely because a directory disappeared.
fn claim_uid(base: &Path, id: &str) -> Result<u32> {
    use std::os::unix::fs::DirBuilderExt;
    let _lock = lock_uids(base)?;
    let jails = base.join("firecracker");
    std::fs::DirBuilder::new().recursive(true).mode(0o755).create(&jails)?;
    let jail = jails.join(id);
    match std::fs::DirBuilder::new().mode(0o755).create(&jail) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            bail!(
                "{} already exists (another sandbox, or a run that was not torn down)",
                jail.display()
            )
        }
        Err(e) => return Err(anyhow!("{}: {e}", jail.display())),
    }
    let picked = pick_uid(&base.join("uids"), &jails, id);
    if picked.is_err() {
        let _ = std::fs::remove_dir(&jail);
    }
    picked
}

/// Claim the first UID from the jail ID's hash with neither a claim nor a pending publication.
/// The caller holds the allocator lock; unknown ownership is never reclaimed here.
fn pick_uid(dir: &Path, _jails: &Path, id: &str) -> Result<u32> {
    use std::io::Write;
    let start = u32::from_str_radix(&hex::encode(&Sha256::digest(id.as_bytes())[..4]), 16)
        .unwrap_or(0) %
        UID_SPAN;
    for i in 0..UID_SPAN {
        let uid = UID_BASE + (start + i) % UID_SPAN;
        let p = dir.join(uid.to_string());
        if dir.join(format!(".pending-{uid}")).try_exists()? {
            continue;
        }
        match std::fs::symlink_metadata(&p) {
            Ok(_) => continue,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => bail!("{}: {e}", p.display()),
        }
        // The held allocator lock makes this no-replace publication exclusive. A crash
        // leaves either a complete claim or an occupied temp file; neither is reclaimed.
        let temp = dir.join(format!(".pending-{uid}"));
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&temp)?;
        f.write_all(id.as_bytes())?;
        f.sync_all()?;
        std::fs::rename(&temp, &p)?;
        std::fs::File::open(dir)?.sync_all()?;
        return Ok(uid);
    }
    bail!("no free jail uid in {UID_BASE}..{}", UID_BASE + UID_SPAN)
}

/// Release the exact jail's UID claim after the caller has independently proved cleanup.
/// Changed or unreadable ownership fails closed.
fn release_uid(base: &Path, uid: u32, id: &str) -> Result<()> {
    let _lock = lock_uids(base)?;
    let claim = base.join("uids").join(uid.to_string());
    if std::fs::read_to_string(&claim).is_ok_and(|h| h.trim() == id) {
        std::fs::remove_file(&claim).with_context(|| format!("{}", claim.display()))?;
        std::fs::File::open(base.join("uids"))?.sync_all()?;
        let marker = base.join("firecracker").join(id);
        if marker.exists() {
            std::fs::remove_dir(&marker)?;
        }
    } else {
        bail!("UID claim identity changed or is unreadable");
    }
    Ok(())
}

/// Copy at most [`CONSOLE_CAP`] bytes (shared by both streams) of a Firecracker stream into the
/// console log, then drain the rest unread.
fn capture(
    mut r: impl tokio::io::AsyncRead + Unpin + Send + 'static,
    log: Arc<std::fs::File>,
    left: Arc<AtomicU64>,
) -> JoinHandle<Result<()>> {
    tokio::spawn(async move {
        use std::io::Write;
        let mut buf = vec![0u8; 16 * 1024];
        loop {
            let n = match r.read(&mut buf).await {
                Ok(0) => {
                    log.sync_all()?;
                    return Ok(());
                }
                Err(error) => return Err(error.into()),
                Ok(n) => n,
            };
            let take = left.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |l| {
                Some(l.saturating_sub(n as u64))
            });
            let room = take.unwrap_or(0).min(n as u64) as usize;
            if room > 0 {
                (&*log).write_all(&buf[..room])?;
            }
        }
    })
}

/// Authenticate Firecracker's connections and forward bytes to the registered service.
/// Agents allow at most [`RELAY_CONNS`] concurrently; worlds allow one for the entire lifetime.
fn relay(
    l: UnixListener,
    edge: PathBuf,
    vmm_uid: u32,
    upstream_uid: Option<u32>,
    mut stop: watch::Receiver<bool>,
    lifetime: Option<Arc<LifecycleControl>>,
) -> JoinHandle<Result<()>> {
    tokio::spawn(async move {
        let slots = Arc::new(Semaphore::new(RELAY_CONNS));
        let mut conns = tokio::task::JoinSet::new();
        let mut accepted_once = false;
        loop {
            tokio::select! {
                _ = stop.changed() => break,
                Some(result) = conns.join_next(), if !conns.is_empty() => { result?; },
                accepted = l.accept() => {
                    let (mut c, _) = accepted?;
                    if !c.peer_cred().is_ok_and(|peer| peer.uid() == vmm_uid) { continue; }
                    if let Some(control) = &lifetime {
                        if accepted_once {
                            // Cancel before storage/bridging. The root adapter retains this fault.
                            control.fail_world_relay();
                            break;
                        }
                        accepted_once = true;
                    }
                    let Ok(slot) = slots.clone().try_acquire_owned() else { continue; };
                    let edge = edge.clone();
                    conns.spawn(async move {
                        let _slot = slot;
                        if let Ok(Ok(mut e)) = tokio::time::timeout(Duration::from_secs(2), UnixStream::connect(&edge)).await {
                            if upstream_uid.is_some_and(|uid| !e.peer_cred().is_ok_and(|peer| peer.uid() == uid)) { return; }
                            let _result = tokio::io::copy_bidirectional(&mut c, &mut e).await;
                        }
                    });
                }
            }
        }
        conns.abort_all();
        while conns.join_next().await.is_some() {}
        Ok(())
    })
}

/// A field of `/proc/<pid>/status` (`Uid:` → `"2000001\t2000001\t…"`).
fn status_field(pid: u32, key: &str) -> Option<String> {
    let s = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    s.lines().find_map(|l| l.strip_prefix(key).map(|v| v.trim().to_string()))
}

struct FcSandbox {
    id: String,
    agent: String,
    /// `<chroot base>/firecracker/<id>`
    jail: PathBuf,
    chroot_base: PathBuf,
    uid: u32,
    child: Option<Child>,
    pid: Option<u32>,
    relay: Option<JoinHandle<Result<()>>>,
    console_tasks: Vec<JoinHandle<Result<()>>>,
    claim_base: PathBuf,
    control: Arc<LifecycleControl>,
    ip: PathBuf,
    upstream_uid: Option<u32>,
    admitted: Option<Arc<CgroupLimits>>,
    startup: Option<StartupReadback>,
    pit: Option<KernelTask>,
    pit_baseline: Option<std::collections::BTreeSet<KernelTask>>,
    /// The host-wide PIT creation lock, held from the baseline through the PIT placement (and a
    /// failed start's teardown).
    creation_lock: Option<pit::CreationLock<'static>>,
    sealed: Arc<stage::Sealed>,
    recipe: OwnedVmRecipe,
    /// What `launch` did and read back, for the stop proof.
    console: Vec<String>,
    console_log: PathBuf,
    stop: watch::Sender<bool>,
    taken: bool,
    started: Instant,
    /// `start.run` (the jailer spawned) and `start.verify` (read back as Firecracker); none for a
    /// restore. A native (admitted) start also records `start.queue` (provider permit),
    /// `start.claim` (jail uid), `start.netns`, `start.stage` (kernel and drives bind-mounted into
    /// the jail) and `start.lock` (the host-wide PIT creation lock and its baseline) before them.
    steps: Vec<StartStep>,
}

impl FcSandbox {
    fn limit_args(&self, a: &AgentSandbox) -> Vec<String> {
        match &self.admitted {
            None => cgroup_limits(a).into(),
            Some(limits) => vec![
                format!("cpu.max={}", limits.cpu_max_line()),
                format!("memory.max={}", limits.memory_max_line()),
                format!("memory.swap.max={}", limits.memory_swap_max_line()),
                format!("memory.oom.group={}", limits.memory_oom_group_line()),
                format!("pids.max={}", limits.pids_max_line()),
            ],
        }
    }

    fn root(&self) -> PathBuf {
        self.jail.join("root")
    }

    fn cgroup(&self) -> PathBuf {
        Path::new(CGROUP_ROOT).join(PARENT_CGROUP).join(&self.id)
    }

    fn netns(&self) -> PathBuf {
        Path::new(NETNS_DIR).join(&self.id)
    }

    async fn launch(
        &mut self,
        a: &AgentSandbox,
        host: &Host,
        edge: &Path,
        drive: &Path,
        vm: &serde_json::Value,
        mut progress: Option<&mut crate::startup::Progress>,
    ) -> Result<()> {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        crate::startup::enter(&mut progress, crate::startup::Stage::Namespace);
        // An empty network namespace for the jail: Firecracker gets no device and no route, even on
        // its host side.
        if self.control.cancelled() {
            bail!("cancelled before namespace creation");
        }
        // every step names its path: a bare io error ("No such file or directory") is not evidence
        let o = clean_args(&self.ip, &["netns", "add", &self.id], CLI_LIMIT)
            .await
            .with_context(|| format!("ip netns add {} ({})", self.id, self.ip.display()))?;
        if !o.ok {
            bail!("ip netns add {}: {}", self.id, o.why());
        }
        if self.admitted.is_some() {
            self.steps.push(StartStep::now("start.netns"));
        }
        crate::startup::enter(&mut progress, crate::startup::Stage::Assets);
        let root = self.root();
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o755)
            .create(&root)
            .with_context(|| format!("jail root {}", root.display()))?;
        let kernel = host.kernel.clone();
        let drive = drive.to_path_buf();
        let bundle = self.recipe.bundle.clone();
        let sealed = self.sealed.clone();
        let stage_root = root.clone();
        // Each source is verified (hashed only on its first use) and mounted from that descriptor;
        // a world drive must also match its registered pin before vm.json exists, so a swapped
        // drive never reaches Firecracker.
        let (k, d) = tokio::task::spawn_blocking(move || -> Result<_> {
            let mount = |src: &Path, name: &str, pin: Option<(&str, u64)>| -> Result<String> {
                let v = sealed.verify(src, pin)?;
                stage::bind(&v, &stage_root.join(name))?;
                let how = if v.hashed { "hashed now" } else { "verified earlier" };
                Ok(format!("bind-mounted read-only (sha256:{}, {how})", &v.sha256[..12]))
            };
            let k = mount(&kernel, "vmlinux", None)
                .with_context(|| format!("stage kernel {}", kernel.display()))?;
            let d = mount(&drive, "rootfs.ext4", None)
                .with_context(|| format!("stage drive {}", drive.display()))?;
            if let Some(w) = &bundle {
                mount(&w.path, WORLD_DRIVE, Some((&w.sha256, w.max_bytes)))
                    .with_context(|| format!("stage world drive {}", w.path.display()))?;
            }
            Ok((k, d))
        })
        .await??;
        if self.control.cancelled() {
            bail!("cancelled during artifact staging");
        }
        if self.admitted.is_some() {
            self.steps.push(StartStep::now("start.stage"));
        }
        crate::startup::enter(&mut progress, crate::startup::Stage::ConfigRelay);
        self.console.push(format!("kernel {k}, drive {d} into {}", root.display()));
        let vm_json = root.join("vm.json");
        std::fs::write(&vm_json, serde_json::to_vec_pretty(vm)?)
            .with_context(|| format!("{}", vm_json.display()))?;
        std::fs::set_permissions(&vm_json, std::fs::Permissions::from_mode(0o444))
            .with_context(|| format!("{}", vm_json.display()))?;
        // The edge, as Firecracker sees it: owned by the jail's uid, nobody else's.
        let edge_in = root.join(format!("v.sock_{}", self.recipe.upstream_port));
        let l = UnixListener::bind(&edge_in).with_context(|| format!("{}", edge_in.display()))?;
        std::os::unix::fs::chown(&edge_in, Some(self.uid), Some(self.uid))
            .with_context(|| format!("chown {}", edge_in.display()))?;
        std::fs::set_permissions(&edge_in, std::fs::Permissions::from_mode(0o600))
            .with_context(|| format!("chmod {}", edge_in.display()))?;
        // A restored clone has no edge until bound (RUST_SNAPSHOTS.md §2.2): its listener exists
        // (unanswered) and the relay is attached only after `RestoreBind` was delivered.
        let mut unbound_edge = None;
        if matches!(self.recipe.launch, VmLaunch::Restore(_)) {
            unbound_edge = Some(l);
        } else {
            self.relay = Some(relay(
                l,
                edge.to_path_buf(),
                self.uid,
                self.upstream_uid,
                self.stop.subscribe(),
                self.recipe.single_connection.then(|| self.control.clone()),
            ));
        }

        let log = std::fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(&self.console_log)
            .with_context(|| format!("{}", self.console_log.display()))?;
        let (log, left) = (Arc::new(log), Arc::new(AtomicU64::new(CONSOLE_CAP)));
        let mut cmd = Command::new(&host.jailer);
        cmd.arg("--id")
            .arg(&self.id)
            .arg("--exec-file")
            .arg(&host.firecracker)
            .args(["--uid", &self.uid.to_string(), "--gid", &self.uid.to_string()])
            .arg("--chroot-base-dir")
            .arg(&self.chroot_base)
            .arg("--netns")
            .arg(self.netns())
            .args(["--cgroup-version", "2", "--parent-cgroup", PARENT_CGROUP]);
        for c in self.limit_args(a) {
            cmd.args(["--cgroup", &c]);
        }
        if let Some(limits) = &self.admitted {
            cmd.args(["--resource-limit", &format!("no-file={}", limits.nofile)]);
        }
        // A restore stages the template and listens for the guest's one bind dial before the VMM
        // exists, so the first dial after resume already finds `v.sock_4003`.
        let bind_listener = if let VmLaunch::Restore(r) = &self.recipe.launch {
            let verified = r
                .template
                .lock()
                .map_err(|_| anyhow!("template lock poisoned"))?
                .take()
                .context("restore template already taken")?;
            let staging_root = root.clone();
            tokio::task::spawn_blocking(move || {
                let mut v = verified;
                v.stage(&staging_root).map(|_| ())
            })
            .await?
            .map_err(|e| anyhow!("restore staging: {e}"))?;
            let path = crate::snapshot::bind_socket(&root);
            let l = UnixListener::bind(&path).with_context(|| format!("{}", path.display()))?;
            std::os::unix::fs::chown(&path, Some(self.uid), Some(self.uid))?;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
            Some(l)
        } else {
            None
        };
        match &self.recipe.launch {
            VmLaunch::Cold => {
                cmd.args(["--", "--no-api", "--config-file", "vm.json", "--level", "Warning"])
            }
            VmLaunch::Template => cmd.args([
                "--",
                "--api-sock",
                API_SOCK,
                "--config-file",
                "vm.json",
                "--level",
                "Warning",
            ]),
            VmLaunch::Restore(_) => cmd.args(["--", "--api-sock", API_SOCK, "--level", "Warning"]),
        }
        .env_clear()
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
        // Only now, with everything staged, the host-wide PIT creation lock: the baseline, the
        // spawn and the PIT placement in `verify` must not interleave with another VM's creation.
        if self.admitted.is_some() {
            crate::startup::enter(&mut progress, crate::startup::Stage::PitAcquire);
            self.creation_lock = Some(pit::creation_lock(&self.control).await?);
            if let Some(progress) = &mut progress {
                progress.end(true);
            }
            self.steps.push(StartStep::now("start.lock"));
        }
        crate::startup::enter(&mut progress, crate::startup::Stage::Spawn);
        if self.admitted.is_some() {
            self.pit_baseline = Some(pit::snapshot()?);
        }
        let mut child = self
            .control
            .spawn(&mut cmd)
            .with_context(|| format!("{}: could not start", host.jailer.display()))?;
        let pid = child.id().context("jailer: no pid")?;
        self.pid = Some(pid);
        if let Some(o) = child.stdout.take() {
            self.console_tasks.push(capture(o, log.clone(), left.clone()));
        }
        if let Some(e) = child.stderr.take() {
            self.console_tasks.push(capture(e, log, left));
        }
        self.child = Some(child);
        let VmLaunch::Restore(r) = self.recipe.launch.clone() else {
            // a cold boot or a template build: the jailer is spawned, then read back. A restore
            // records no steps (its load, resume and bind sit between the two).
            self.steps.push(StartStep::now("start.run"));
            crate::startup::enter(&mut progress, crate::startup::Stage::Verify);
            self.verify(pid, a).await?;
            self.steps.push(StartStep::now("start.verify"));
            if let Some(progress) = &mut progress {
                progress.end(true);
            }
            return Ok(());
        };
        crate::startup::enter(&mut progress, crate::startup::Stage::Restore);
        // Restore steps 3-5: load and resume through the API, read the VMM back exactly as a cold
        // start, then the one RestoreBind on the jail's v.sock_4003.
        let api_path = root.join(API_SOCK);
        let t0 = Instant::now();
        while !api_path.exists() {
            if self.control.cancelled() || t0.elapsed() > EXEC_LIMIT {
                bail!("restore: no API socket within {EXEC_LIMIT:?}");
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        crate::snapshot::Api::new(&api_path)
            .load_and_resume(&self.id)
            .await
            .map_err(|e| anyhow!("restore load: {e}"))?;
        self.verify(pid, a).await?;
        let bind = crate::snapshot::RestoreBind::new(&self.agent, r.bind_settings.clone())
            .map_err(|e| anyhow!("restore bind: {e}"))?;
        r.bind_realtime_s.store(bind.realtime_s(), std::sync::atomic::Ordering::Release);
        let listener = bind_listener.context("restore bind listener missing")?;
        let wait = Duration::from_millis(r.bind_retry_ms.saturating_mul(4).saturating_add(1000));
        crate::snapshot::serve_bind(&listener, bind, wait)
            .await
            .map_err(|e| anyhow!("restore bind: {e}"))?;
        drop(listener);
        let _gone = std::fs::remove_file(crate::snapshot::bind_socket(&root));
        // Bound: only now does the clone's edge reach its upstream slot.
        let l = unbound_edge.context("restore edge listener missing")?;
        self.relay = Some(relay(
            l,
            edge.to_path_buf(),
            self.uid,
            self.upstream_uid,
            self.stop.subscribe(),
            self.recipe.single_connection.then(|| self.control.clone()),
        ));
        if let Some(progress) = &mut progress {
            progress.end(true);
        }
        Ok(())
    }

    /// Read the started VM back: the jailer became Firecracker, under the jail's uid and gid, in
    /// its chroot, its cgroup with the limits asked for, and exactly the empty network
    /// namespace made for it.
    async fn verify(&mut self, pid: u32, a: &AgentSandbox) -> Result<()> {
        use std::os::unix::fs::MetadataExt;
        let t0 = Instant::now();
        let want_uid = self.uid.to_string();
        loop {
            if self.control.cancelled() {
                bail!("cancelled during jailer verification");
            }
            let comm = std::fs::read_to_string(format!("/proc/{pid}/comm")).unwrap_or_default();
            let uids = status_field(pid, "Uid:").unwrap_or_default();
            if comm.trim() == "firecracker" &&
                uids.split_whitespace().count() == 4 &&
                uids.split_whitespace().all(|u| u == want_uid)
            {
                break;
            }
            if let Some(c) = self.child.as_mut() &&
                let Ok(Some(st)) = c.try_wait()
            {
                let tail = std::fs::read_to_string(&self.console_log).unwrap_or_default();
                let tail: String = tail.lines().rev().take(5).collect::<Vec<_>>().join(" | ");
                bail!("the jailer exited {st} before Firecracker ran: {tail}");
            }
            if t0.elapsed() > EXEC_LIMIT {
                bail!(
                    "pid {pid} is not Firecracker as uid {want_uid} after {EXEC_LIMIT:?} (comm {comm:?}, Uid {uids})"
                );
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let gids = status_field(pid, "Gid:").unwrap_or_default();
        if gids.split_whitespace().count() != 4 || !gids.split_whitespace().all(|g| g == want_uid) {
            bail!("pid {pid}: Gid {gids}, want {want_uid}");
        }
        // The jailer pivots into the jail in its own mount namespace, so `/proc/<pid>/root` reads
        // `/`: compare what the process sees at its root with the jail's directory instead.
        let ino = |p: PathBuf| std::fs::metadata(&p).map(|m| (m.dev(), m.ino())).ok();
        let (theirs_root, jail_root) =
            (ino(format!("/proc/{pid}/root/vm.json").into()), ino(self.root().join("vm.json")));
        if theirs_root.is_none() || theirs_root != jail_root {
            bail!("pid {pid}: its root is not the jail {}", self.root().display());
        }
        // The netns: `/proc/<pid>/ns/net` and the bind mount `ip netns add` made at
        // `/run/netns/<id>` are the same nsfs inode exactly when Firecracker is in the
        // namespace we made (empty: no device but its own `lo`).
        let (theirs_net, made) = (ino(format!("/proc/{pid}/ns/net").into()), ino(self.netns()));
        if theirs_net.is_none() || theirs_net != made {
            bail!(
                "pid {pid}: net namespace {theirs_net:?} is not {} {made:?}",
                self.netns().display()
            );
        }
        let ns =
            |p: &str| std::fs::read_link(p).map(|l| l.display().to_string()).unwrap_or_default();
        let (theirs, ours) = (ns(&format!("/proc/{pid}/ns/mnt")), ns("/proc/self/ns/mnt"));
        if theirs.is_empty() || theirs == ours {
            bail!("pid {pid}: mnt namespace {theirs:?} is the host's {ours:?}");
        }
        let theirs = ns(&format!("/proc/{pid}/ns/net"));
        let cg = std::fs::read_to_string(format!("/proc/{pid}/cgroup")).unwrap_or_default();
        let want_cg = format!("0::/{PARENT_CGROUP}/{}", self.id);
        if cg.trim() != want_cg {
            bail!("pid {pid}: cgroup {:?}, want {want_cg:?}", cg.trim());
        }
        self.control.register_cgroup(&self.cgroup())?;
        let threads = loop {
            match verify_threads(pid, self.uid, a.cpus) {
                Ok(threads) => break threads,
                Err(error) if t0.elapsed() >= EXEC_LIMIT => return Err(error),
                Err(_) => {
                    if self.control.cancelled() || self.control.process_exited()? {
                        bail!("VMM ended before complete thread confinement readback");
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            }
        };
        for c in self.limit_args(a) {
            let (file, want) = c.split_once('=').expect("key=value");
            let got = std::fs::read_to_string(self.cgroup().join(file)).unwrap_or_default();
            if got.trim() != want {
                bail!("cgroup {file} = {:?}, want {want:?}", got.trim());
            }
        }
        if let Some(limits) = &self.admitted {
            let task = pit::place(
                self.pit_baseline.as_ref().context("PIT baseline missing")?,
                pid,
                limits.nofile,
                &self.cgroup(),
                &self.control,
            )?;
            self.pit = Some(task.clone());
            let read = |name: &str| -> Result<Option<String>> {
                Ok(Some(pit::read(self.cgroup().join(name))?.trim().into()))
            };
            let procs = pit::read(self.cgroup().join("cgroup.procs"))?
                .split_whitespace()
                .map(str::parse)
                .collect::<Result<Vec<u32>, _>>()?;
            let limits_text = pit::read(format!("/proc/{pid}/limits"))?;
            let nofile = limits_text
                .lines()
                .find_map(|line| line.strip_prefix("Max open files"))
                .context("nofile readback absent")?
                .split_whitespace()
                .nth(1)
                .context("nofile hard bound absent")?
                .parse()?;
            let vm: serde_json::Value =
                serde_json::from_str(&pit::read(self.root().join("vm.json"))?)?;
            let profile = &vm["machine-config"];
            let admitted = StartReadback {
                cgroup: CgroupReadback {
                    controllers: Some(
                        pit::read(self.cgroup().join("cgroup.controllers"))?
                            .split_whitespace()
                            .map(str::to_owned)
                            .collect(),
                    ),
                    path: Some(cg.trim().into()),
                    cpu_max: read("cpu.max")?,
                    memory_max: read("memory.max")?,
                    memory_swap_max: read("memory.swap.max")?,
                    memory_oom_group: read("memory.oom.group")?,
                    pids_max: read("pids.max")?,
                    procs: Some(procs),
                },
                vmm: VmmReadback {
                    pid,
                    vcpu_count: profile["vcpu_count"].as_u64().and_then(|v| v.try_into().ok()),
                    mem_size_mib: profile["mem_size_mib"].as_u64(),
                    smt: profile["smt"].as_bool(),
                    nofile: Some(nofile),
                    seccomp: Some(Seccomp::Filter),
                },
                pit: Some(openswarm_admission::PitReadback {
                    pid: task.pid,
                    start_time: task.start_time,
                    cgroup: Some(task.cgroup.clone()),
                }),
            };
            let (root_device, root_inode) = jail_root.context("root inode absent")?;
            let (network_namespace_device, network_namespace_inode) =
                made.context("network namespace inode absent")?;
            let startup = StartupReadback {
                protocol: "openswarm.lifecycle.startup.v1".into(),
                admitted,
                jailed_uid: self.uid,
                threads,
                root_device,
                root_inode,
                network_namespace_device,
                network_namespace_inode,
                mount_namespace_inode: std::fs::metadata(format!("/proc/{pid}/ns/mnt"))?.ino(),
                pit: task,
                placement_pin_closed: true,
                no_network_device: vm.get("network-interfaces").is_none(),
                readonly_root_bytes: std::fs::metadata(self.root().join("rootfs.ext4"))?.len(),
                console_cap_bytes: CONSOLE_CAP,
            };
            startup.validate_shape()?;
            self.startup = Some(startup);
        }
        self.console.push(format!(
            "pid {pid}: firecracker as uid/gid {want_uid}, root {}, netns {theirs}, cgroup {want_cg} ({}), {} ms",
            self.root().display(),
            self.limit_args(a).join(", "),
            self.started.elapsed().as_millis()
        ));
        Ok(())
    }

    async fn teardown(&mut self, _grace: Duration) -> Result<StopProof> {
        let _sent = self.stop.send(true);
        let mut failed = Vec::new();
        let mut checks = std::mem::take(&mut self.console);
        // A failed jailer may have created its cgroup before verification finished.
        if self.cgroup().try_exists()? {
            self.control.register_cgroup(&self.cgroup())?;
        }
        if let Err(error) = self.control.interrupt() {
            failed.push(error.to_string());
        }
        if let Some(mut child) = self.child.take() {
            match tokio::time::timeout(Duration::from_secs(10), child.wait()).await {
                Ok(Ok(status)) => checks.push(format!("owned jailer/VMM reaped: {status}")),
                _ => {
                    self.child = Some(child);
                    failed.push("owned VMM wait incomplete".into());
                }
            }
        }
        if let Some(mut task) = self.relay.take() {
            match tokio::time::timeout(Duration::from_secs(3), &mut task).await {
                Ok(Ok(Ok(()))) => {}
                _ => {
                    task.abort();
                    let _joined = task.await;
                    failed.push("relay drain incomplete".into());
                }
            }
        }
        for mut task in self.console_tasks.drain(..) {
            match tokio::time::timeout(Duration::from_secs(3), &mut task).await {
                Ok(Ok(Ok(()))) => {}
                _ => {
                    task.abort();
                    let _joined = task.await;
                    failed.push("console drain incomplete".into());
                }
            }
        }
        let dead = self.control.process_exited()?;
        if !dead {
            failed.push("owned pidfd is still live".into());
        }
        let cg = self.cgroup();
        let mut empty = !cg.try_exists()?;
        if !empty {
            let until = Instant::now() + Duration::from_secs(5);
            loop {
                let events = std::fs::read_to_string(cg.join("cgroup.events"))?;
                empty = events.lines().any(|line| line == "populated 0");
                if empty || Instant::now() >= until {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
        if !empty {
            failed.push("owned cgroup remains populated".into());
        }
        let pit_gone = if let Some(task) = &self.pit {
            pit::gone(task)?
        } else if let Some(before) = &self.pit_baseline {
            pit::snapshot()?.difference(before).next().is_none()
        } else {
            true
        };
        if !pit_gone {
            failed.push("identified or ambiguous new PIT helper remains".into());
        }
        let uid_empty = self.control.uid_processes_gone()?;
        if !uid_empty {
            failed.push("jailed UID still has a process or uncertain claim".into());
        }
        // Nothing is removed and no UID is reusable until kernel death is proven.
        if dead && empty && pit_gone && uid_empty {
            if cg.try_exists()? {
                std::fs::remove_dir(&cg)?;
            }
            // The VMM, and with it the jailer's mount namespace, is gone: detach the artifact bind
            // mounts in this namespace before removing the jail, or the removal fails busy.
            stage::unbind(&self.root())?;
            match std::fs::remove_dir_all(&self.jail) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
            if self.netns().try_exists()? {
                let out = clean_args(&self.ip, &["netns", "del", &self.id], CLI_LIMIT).await?;
                if !out.ok {
                    failed.push(format!("owned netns deletion: {}", out.why()));
                }
            }
        }
        for (label, path) in
            [("cgroup", cg), ("jail", self.jail.clone()), ("namespace", self.netns())]
        {
            if path.try_exists()? {
                failed.push(format!("{label} remains"));
            } else {
                checks.push(format!("{label}: independently absent"));
            }
        }
        if !self.control.may_release_claim() {
            failed.push("owned facts consumer/reader not joined before UID release".into());
        }
        if failed.is_empty() {
            release_uid(&self.claim_base, self.uid, &self.id)?;
        }
        if !self.control.claim_released()? {
            failed.push("UID claim retained pending complete cleanup".into());
        }
        if !failed.is_empty() {
            bail!("{}: cleanup incomplete: {}", self.agent, failed.join("; "));
        }
        checks.push(
            "pidfd exited; cgroup populated=0; UID claim released; relay/console tasks joined"
                .into(),
        );
        Ok(StopProof { provider: "firecracker", sandbox: self.id.clone(), checks })
    }
}

impl Sandbox for FcSandbox {
    fn id(&self) -> &str {
        &self.id
    }

    fn start_steps(&self) -> &[StartStep] {
        &self.steps
    }

    fn facts(&mut self) -> BoxFut<'_, Result<FactStream>> {
        Box::pin(async move {
            if std::mem::replace(&mut self.taken, true) {
                bail!("facts were already taken");
            }
            let stop = if self.admitted.is_some() {
                self.control.facts_exported();
                self.control.cancellation()
            } else {
                self.stop.subscribe()
            };
            Ok(crate::facts::read_vsock_owned(
                self.root().join("v.sock"),
                openswarm_proto::VSOCK_FACTS_PORT,
                self.uid,
                stop,
            ))
        })
    }

    fn stop(&mut self, grace: Duration) -> BoxFut<'_, Result<StopProof>> {
        Box::pin(self.teardown(grace))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::PreparedImage;

    #[test]
    fn the_kernel_never_forces_gpt_on_the_world_drive() {
        // the kernel never forces GPT on the world drive (its first 64 KiB are host-written, so
        // without `gpt` no partition parser reads the world author's bytes; WORLD_DRIVES.md)
        assert!(!BOOT_ARGS.split_whitespace().any(|w| w == "gpt" || w.starts_with("gpt=")));
    }

    #[tokio::test]
    async fn world_relay_accepts_one_stream_then_cancels_without_second_upstream() {
        use tokio::io::AsyncWriteExt;
        struct Fixture(PathBuf);
        impl Drop for Fixture {
            fn drop(&mut self) {
                let _removed = std::fs::remove_dir_all(&self.0);
            }
        }
        let fixture = Fixture(std::env::temp_dir().join(format!("oswr-{}", std::process::id())));
        std::fs::create_dir(&fixture.0).unwrap();
        let ingress = fixture.0.join("v");
        let upstream_path = fixture.0.join("u");
        let listener = UnixListener::bind(&ingress).unwrap();
        let upstream = UnixListener::bind(&upstream_path).unwrap();
        let control = Arc::new(LifecycleControl::default());
        let (_stop, receiver) = watch::channel(false);
        let task = relay(
            listener,
            upstream_path,
            sys::euid(),
            Some(sys::euid()),
            receiver,
            Some(control.clone()),
        );
        let mut first = UnixStream::connect(&ingress).await.unwrap();
        first.write_all(b"first").await.unwrap();
        let (mut service, _) =
            tokio::time::timeout(Duration::from_secs(2), upstream.accept()).await.unwrap().unwrap();
        let mut bytes = [0; 5];
        tokio::time::timeout(Duration::from_secs(2), service.read_exact(&mut bytes))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&bytes, b"first");
        drop(first);
        drop(service);
        let mut second = UnixStream::connect(&ingress).await.unwrap();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), second.read(&mut bytes))
                .await
                .unwrap()
                .unwrap(),
            0
        );
        tokio::time::timeout(Duration::from_secs(2), task).await.unwrap().unwrap().unwrap();
        assert!(control.cancelled() && control.relay_fault());
        assert!(tokio::time::timeout(Duration::from_millis(100), upstream.accept()).await.is_err());
    }

    fn agent(settings: &[(&str, &str)]) -> AgentSandbox {
        AgentSandbox {
            run: "market-8-linux-20261013t1200".into(),
            agent: "local/agent-1".into(),
            edge: EdgeAddr::Unix("/r/sock/agent-1/edge.sock".into()),
            facts: "/r/facts/agent-1/facts.sock".into(),
            cpus: 1,
            memory_mib: 512,
            image: PreparedImage {
                reference: "/d/x.ext4".into(),
                digest: format!("sha256:{}", "a".repeat(64)),
                digest_of: "image-id",
                index_digest: None,
                runtime: "t".into(),
            },
            settings: settings.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
        }
    }

    #[test]
    fn template_boot_args_have_no_agent_and_cold_args_are_unchanged() {
        let a = agent(&[("episodes", "3"), ("bind_wait_s", "60"), ("bind_retry_ms", "250")]);
        let t = template_boot_args(&a).unwrap();
        assert!(t.contains(" openswarm.template=1") && t.contains(" openswarm.transport=vsock"));
        assert!(!t.contains("openswarm.agent="), "identity is never frozen into a template: {t}");
        assert!(
            t.contains(" openswarm.bind_wait_s=60") && t.contains(" openswarm.bind_retry_ms=250")
        );
        let cold = boot_args(&agent(&[("episodes", "3")])).unwrap();
        assert!(cold.contains(" openswarm.agent=") && !cold.contains("template"));
        assert!(OwnedVmRecipe::agent().validate().is_ok());
        let mut world = OwnedVmRecipe {
            bundle: None,
            upstream_port: 4002,
            single_connection: true,
            launch: VmLaunch::Template,
        };
        assert!(world.validate().is_err(), "no world templates (C7 is out of this slice)");
        world.launch = VmLaunch::Cold;
        assert!(world.validate().is_ok());
    }

    #[test]
    fn boot_args_carry_settings_as_single_words() {
        let a = agent(&[
            ("client", "command"),
            ("command", r#"["sh","-c","echo hi; x=1"]"#),
            ("episodes", "2"),
        ]);
        let s = boot_args(&a).unwrap();
        assert!(s.starts_with(BOOT_ARGS));
        assert_eq!(
            &s[BOOT_ARGS.len()..],
            " openswarm.agent=local/agent-1 openswarm.transport=vsock openswarm.client=command \
             openswarm.command=%5B%22sh%22,%22-c%22,%22echo%20hi%3B%20x%3D1%22%5D openswarm.episodes=2"
        );
        assert!(!s.contains("network"));
        let e = boot_args(&agent(&[("transport", "unix:/x")])).unwrap_err().to_string();
        assert_eq!(
            e,
            "local/agent-1: setting \"transport\" is not one a caller may pass (docs/GUEST.md)"
        );
        let long = "x".repeat(2000);
        let e = boot_args(&agent(&[("model", &long)])).unwrap_err().to_string();
        assert!(e.starts_with("local/agent-1: the kernel command line is "), "{e}");
    }

    #[test]
    fn vm_json_has_vsock_and_no_network() {
        let a = agent(&[]);
        let v = vm_config(&a, "x").unwrap();
        assert_eq!(v["vsock"], json!({"guest_cid": 3, "uds_path": "v.sock"}));
        assert_eq!(
            v["machine-config"],
            json!({"vcpu_count": 1, "mem_size_mib": 512, "smt": false})
        );
        assert_eq!(v["drives"][0]["is_read_only"], true);
        let keys: Vec<&String> = v.as_object().unwrap().keys().collect();
        assert_eq!(keys, ["boot-source", "drives", "machine-config", "vsock"]);
        let mut b = agent(&[]);
        b.cpus = 0;
        assert!(vm_config(&b, "x").is_err());
        b.cpus = 1;
        b.memory_mib = 64;
        assert!(vm_config(&b, "x").is_err());
        assert_eq!(
            cgroup_limits(&a),
            [
                "cpu.max=100000 100000".to_string(),
                format!("memory.max={}", 640u64 << 20),
                "pids.max=64".to_string()
            ]
        );
    }

    #[test]
    fn jail_ids_and_drives() {
        assert_eq!(jail_id("r.1_x", "local/agent-1").unwrap(), "os-r-1-x-agent-1");
        assert!(jail_id(&"r".repeat(60), "local/agent-1").is_err());
        assert!(jail_id("r", "../x").is_err());
        let id = format!("sha256:{}", "ab".repeat(32));
        let (d, s) = drive_paths(Path::new("/c"), &id).unwrap();
        assert_eq!(d, PathBuf::from(format!("/c/{}.ext4", "ab".repeat(32))));
        assert_eq!(s, PathBuf::from(format!("/c/{}.ext4.sha256", "ab".repeat(32))));
        assert!(drive_paths(Path::new("/c"), "sha256:../../etc").is_err());
    }

    #[test]
    fn uid_claims_never_reclaim_unknown_ownership() {
        let base = std::env::temp_dir().join(format!("os-fc-claim-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let a = claim_uid(&base, "jail-a").unwrap();
        let b = claim_uid(&base, "jail-b").unwrap();
        assert_ne!(a, b);
        assert!((UID_BASE..UID_BASE + UID_SPAN).contains(&a));
        assert_eq!(
            std::fs::read_to_string(base.join("uids").join(a.to_string())).unwrap(),
            "jail-a"
        );
        let e = claim_uid(&base, "jail-a").unwrap_err().to_string();
        assert!(
            e.ends_with("jail-a already exists (another sandbox, or a run that was not torn down)"),
            "{e}"
        );
        // jail-a's run died: its directory is gone, its claim is not. The next jail hashed onto
        // that uid takes it over.
        std::fs::remove_dir(base.join("firecracker/jail-a")).unwrap();
        let start = |id: &str| {
            UID_BASE +
                u32::from_str_radix(&hex::encode(&Sha256::digest(id.as_bytes())[..4]), 16)
                    .unwrap() %
                    UID_SPAN
        };
        std::fs::write(base.join("uids").join(start("jail-c").to_string()), "jail-a").unwrap();
        let c = claim_uid(&base, "jail-c").unwrap();
        assert_ne!(c, start("jail-c"));
        // a live claim on its slot is skipped
        std::fs::write(base.join("uids").join(start("jail-d").to_string()), "jail-b").unwrap();
        assert_ne!(claim_uid(&base, "jail-d").unwrap(), start("jail-d"));
        // release only removes a claim that is still this jail's
        assert!(release_uid(&base, c, "jail-a").is_err());
        assert!(base.join("uids").join(start("jail-c").to_string()).exists());
        release_uid(&base, c, "jail-c").unwrap();
        assert!(!base.join("uids").join(c.to_string()).exists());
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn capability_readback_refuses_permitted_or_ambient_privileges() {
        let zero =
            "CapEff:\t0000000000000000\nCapPrm:\t0000000000000000\nCapAmb:\t0000000000000000\n";
        assert_eq!(verify_zero_capabilities(zero).unwrap(), 0);
        for field in ["CapEff:", "CapPrm:", "CapAmb:"] {
            let retained = zero.replace(
                &format!("{field}\t0000000000000000"),
                &format!("{field}\t0000000000000080"),
            );
            let error = verify_zero_capabilities(&retained).unwrap_err().to_string();
            assert!(error.contains(field), "{error}");
        }
    }

    #[test]
    fn capability_readback_requires_complete_unambiguous_fields() {
        let zero =
            "CapEff:\t0000000000000000\nCapPrm:\t0000000000000000\nCapAmb:\t0000000000000000\n";
        for field in ["CapEff:", "CapPrm:", "CapAmb:"] {
            let line = format!("{field}\t0000000000000000\n");
            assert!(verify_zero_capabilities(&zero.replace(&line, "")).is_err());
            assert!(verify_zero_capabilities(&format!("{zero}{line}")).is_err());
            for bad in ["", "0", "00000000000000000", "00000000000000zz"] {
                assert!(verify_zero_capabilities(
                    &zero.replace(&line, &format!("{field}\t{bad}\n"))
                )
                .is_err());
            }
        }
    }

    #[test]
    fn off_linux_it_refuses() {
        if !cfg!(target_os = "linux") {
            let e = Firecracker::new(Config::from_env(), 1).err().unwrap().to_string();
            assert_eq!(e, "the firecracker provider needs Linux with KVM (docs/SANDBOXES.md): use apple on macOS");
        }
    }
}
