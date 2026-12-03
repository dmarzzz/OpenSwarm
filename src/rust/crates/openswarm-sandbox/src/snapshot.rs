//! Pristine Firecracker templates and their restore (`docs/RUST_SNAPSHOTS.md` §1–§2, C11).
//!
//! The lifecycle helper owns every mutation; this module is its mechanism: the Firecracker API
//! calls over a jail's API socket, the checks on the build outputs through opened descriptors,
//! publication into the root template store (state and memory root 0400, manifest root:witness
//! 0440, written temp + fsync + rename + directory fsync), the per-restore verification and
//! staging from those descriptors, the host half of the one `RestoreBind` message, and the checks
//! on the guest's `sealed`, `restored` and `bound` facts. VMGenID is required: a template whose
//! guest did not bind the driver, or a restore with no fork notification, is refused outright.
//!
//! Self-contained (only external crates), so it compiles both as `openswarm_sandbox::snapshot` and
//! through `#[path]` from `tests/snapshot.rs` before the wiring lands.
#![allow(dead_code)] // the helper (openswarm-lifecycle) is the consumer; wiring in notes/c11-wiring.patch

use std::{
    collections::{BTreeMap, HashMap},
    fmt,
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    os::unix::fs::{fchown, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
    time::Duration,
};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{UnixListener, UnixStream},
};

/// Host→guest bind port (`VSOCK_RESTORE_PORT`; edge 4000, facts 4001, world stdio 4002). The guest
/// dials CID 2 on it; Firecracker forwards to `<uds_path>_4003` in the clone's jail.
pub const VSOCK_RESTORE_PORT: u32 = 4003;
/// `template.state` at most (`snapshot.py:87-93`).
pub const STATE_MAX: u64 = 16 << 20;
/// A `RestoreBind` frame's JSON at most.
pub const BIND_MAX: usize = 4096;
/// Restores in flight at most (`snapshot.py:119-120`; 50 agents = seven waves).
pub const MAX_RESTORES_IN_FLIGHT: usize = 8;
/// Firecracker API reply bytes at most (`snapshot.py:46` read 4097).
const API_REPLY_MAX: usize = 64 * 1024;
const API_TIMEOUT: Duration = Duration::from_secs(30);
/// Names inside a jail, as the VMM sees them (chroot-relative).
pub const STATE_FILE: &str = "template.state";
pub const MEMORY_FILE: &str = "template.memory";
pub const MANIFEST_FILE: &str = "manifest.json";
/// The clone's vsock base; the bind listener is `v.sock_4003` beside it.
pub const VSOCK_UDS: &str = "v.sock";
/// `templates/` root 0700, `templates/<id>/` root:witness 0710, files 0400, manifest 0440, staged
/// copies 0444 to the VMM.
pub const STORE_MODE: u32 = 0o700;
pub const DIR_MODE: u32 = 0o710;
pub const FILE_MODE: u32 = 0o400;
pub const MANIFEST_MODE: u32 = 0o440;
pub const STAGED_MODE: u32 = 0o444;

/// Where a template build or restore failed; recorded on the `Failed` record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Step {
    Seal,
    FreeSpace,
    Pause,
    Collision,
    Create,
    SourceStop,
    Outputs,
    Publish,
    Hash,
    Manifest,
    Verify,
    Stage,
    Load,
    Bind,
    Restored,
    Bound,
}

/// Typed refusal or failure; callers decide on it, never by parsing text.
#[derive(Debug)]
pub enum SnapshotError {
    /// A check failed: the template or restore is refused.
    Refused { step: Step, why: String },
    /// The VMM answered with an error status.
    Api { step: Step, status: u16, body: String },
    /// An I/O failure; the outcome is unknown and the record stays owned.
    Io { step: Step, source: io::Error },
}

impl fmt::Display for SnapshotError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Refused { step, why } => write!(f, "{step:?}: refused: {why}"),
            Self::Api { step, status, body } => write!(f, "{step:?}: VMM status {status}: {body}"),
            Self::Io { step, source } => write!(f, "{step:?}: {source}"),
        }
    }
}

impl std::error::Error for SnapshotError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

pub type Result<T, E = SnapshotError> = std::result::Result<T, E>;

fn refuse<T>(step: Step, why: impl Into<String>) -> Result<T> {
    Err(SnapshotError::Refused { step, why: why.into() })
}

fn io_at(step: Step) -> impl FnOnce(io::Error) -> SnapshotError {
    move |source| SnapshotError::Io { step, source }
}

// ---- Firecracker API
// -----------------------------------------------------------------------------

/// The VMM's API socket in one jail. Each call is one bounded HTTP/1.1 exchange on a fresh
/// connection.
#[derive(Debug, Clone)]
pub struct Api {
    socket: PathBuf,
}

/// `GET /` as far as a snapshot needs it.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Instance {
    pub id: String,
    pub state: String,
    #[serde(default)]
    pub vmm_version: String,
}

impl Api {
    pub fn new(socket: impl Into<PathBuf>) -> Self {
        Self { socket: socket.into() }
    }

    async fn call(
        &self,
        step: Step,
        method: &str,
        path: &str,
        body: Option<&Value>,
    ) -> Result<(u16, Vec<u8>)> {
        let exchange = async {
            let mut s = UnixStream::connect(&self.socket).await?;
            let body = body.map(|b| b.to_string()).unwrap_or_default();
            let head = format!(
                "{method} {path} HTTP/1.1\r\nHost: localhost\r\nAccept: application/json\r\n\
                 Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            s.write_all(head.as_bytes()).await?;
            s.write_all(body.as_bytes()).await?;
            read_response(&mut s).await
        };
        match tokio::time::timeout(API_TIMEOUT, exchange).await {
            Ok(r) => r.map_err(io_at(step)),
            Err(_) => Err(SnapshotError::Io {
                step,
                source: io::Error::new(io::ErrorKind::TimedOut, "VMM API deadline"),
            }),
        }
    }

    async fn expect_ok(&self, step: Step, method: &str, path: &str, body: &Value) -> Result<()> {
        let (status, reply) = self.call(step, method, path, Some(body)).await?;
        if !(200..300).contains(&status) {
            return Err(SnapshotError::Api {
                step,
                status,
                body: String::from_utf8_lossy(&reply).chars().take(512).collect(),
            });
        }
        Ok(())
    }

    /// `GET /`, refused unless the VM is `expect` with the expected id (`snapshot.py:41-54`).
    pub async fn instance(&self, step: Step, id: &str, expect: &str) -> Result<Instance> {
        let (status, body) = self.call(step, "GET", "/", None).await?;
        if status != 200 {
            return Err(SnapshotError::Api { step, status, body: String::new() });
        }
        let inst: Instance = serde_json::from_slice(&body)
            .map_err(|e| SnapshotError::Refused { step, why: format!("instance reply: {e}") })?;
        if inst.state != expect || inst.id != id {
            return refuse(
                step,
                format!("instance {:?} {:?}, want {id:?} {expect}", inst.id, inst.state),
            );
        }
        Ok(inst)
    }

    /// Step 5: `PATCH /vm Paused`, then read back `Paused` with the expected id.
    pub async fn pause(&self, id: &str) -> Result<Instance> {
        self.expect_ok(Step::Pause, "PATCH", "/vm", &json!({"state": "Paused"})).await?;
        self.instance(Step::Pause, id, "Paused").await
    }

    /// Step 7: a `Full` snapshot with synced files, at the fixed jail-relative names. Call only
    /// after [`refuse_preexisting`]: Firecracker truncates unconditionally.
    pub async fn create_full(&self) -> Result<()> {
        let body = json!({
            "snapshot_type": "Full",
            "snapshot_path": format!("/{STATE_FILE}"),
            "mem_file_path": format!("/{MEMORY_FILE}"),
            "sync_snapshot_files": true,
        });
        self.expect_ok(Step::Create, "PUT", "/snapshot/create", &body).await
    }

    /// Restore step 3: load the staged copies with a `File` backend (mapped private, so a clone
    /// never writes the template), the clone's own vsock socket, resumed; then read back
    /// `Running`. No NIC exists, so there are no network overrides.
    pub async fn load_and_resume(&self, id: &str) -> Result<Instance> {
        let body = json!({
            "snapshot_path": format!("/{STATE_FILE}"),
            "mem_backend": {"backend_type": "File", "backend_path": format!("/{MEMORY_FILE}")},
            "vsock_override": {"uds_path": format!("/{VSOCK_UDS}")},
            "resume_vm": true,
        });
        self.expect_ok(Step::Load, "PUT", "/snapshot/load", &body).await?;
        self.instance(Step::Load, id, "Running").await
    }

    /// `GET /version`: the text the manifest records as `vmm_version`.
    pub async fn version(&self) -> Result<String> {
        let (status, body) = self.call(Step::Manifest, "GET", "/version", None).await?;
        let v: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
        match (status, v.get("firecracker_version").and_then(Value::as_str)) {
            (200, Some(s)) if !s.is_empty() && s.len() <= 64 => Ok(s.to_string()),
            _ => refuse(Step::Manifest, "VMM version unreadable"),
        }
    }
}

/// One HTTP/1.1 response: status line, headers to a blank line, then `Content-Length` bytes, all
/// within [`API_REPLY_MAX`]. Chunked encoding is refused (Firecracker never uses it).
async fn read_response(s: &mut UnixStream) -> io::Result<(u16, Vec<u8>)> {
    let bad = |m: &str| io::Error::new(io::ErrorKind::InvalidData, m.to_string());
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 4096];
    let head_end = loop {
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i + 4;
        }
        if buf.len() > API_REPLY_MAX {
            return Err(bad("VMM reply headers too large"));
        }
        let n = s.read(&mut chunk).await?;
        if n == 0 {
            return Err(bad("VMM closed before headers"));
        }
        buf.extend_from_slice(&chunk[..n]);
    };
    let head = std::str::from_utf8(&buf[..head_end]).map_err(|_| bad("non-UTF-8 headers"))?;
    let mut lines = head.split("\r\n");
    let status = lines
        .next()
        .and_then(|l| l.strip_prefix("HTTP/1.1 "))
        .and_then(|l| l.get(..3))
        .and_then(|c| c.parse::<u16>().ok())
        .ok_or_else(|| bad("bad status line"))?;
    let mut length = 0usize;
    for l in lines {
        let Some((k, v)) = l.split_once(':') else { continue };
        if k.eq_ignore_ascii_case("content-length") {
            length = v.trim().parse().map_err(|_| bad("bad content-length"))?;
        } else if k.eq_ignore_ascii_case("transfer-encoding") {
            return Err(bad("chunked VMM reply"));
        }
    }
    if length > API_REPLY_MAX {
        return Err(bad("VMM reply too large"));
    }
    let mut body = buf.split_off(head_end);
    while body.len() < length {
        let n = s.read(&mut chunk).await?;
        if n == 0 {
            return Err(bad("VMM reply truncated"));
        }
        body.extend_from_slice(&chunk[..n]);
    }
    if body.len() != length {
        return Err(bad("VMM reply longer than its length"));
    }
    Ok((status, body))
}

// ---- guest seal facts (proto mirrors until `Fact::{Sealed, Restored, Bound}` land)
// ---------------

/// `Fact::Sealed`: init's own seal on entering `template-wait` (`runtime_init.c:288-291`,
/// `guest_snapshot.h:23-35`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Sealed {
    pub cohort_empty: bool,
    pub no_workload_started: bool,
    pub vmgenid_bound: bool,
    pub vmfork_notifications: u64,
    pub facts_reset: bool,
}

/// `Fact::Restored`: fork notifications beyond the sealed count.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Restored {
    pub generation: u64,
}

/// `Fact::Bound`: the fresh identity's evidence after the reseed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Bound {
    pub boot_id: String,
    pub random_sample: String,
    pub realtime_s: i64,
}

/// Step 3 and the VMGenID ruling: a seal without every proof, or without a bound VMGenID driver,
/// is refused outright; there is no seed-only template under M5/M7.
pub fn check_sealed(s: &Sealed) -> Result<()> {
    if !s.vmgenid_bound {
        return refuse(Step::Seal, "VMGenID not bound in the guest: template refused");
    }
    if !(s.cohort_empty && s.no_workload_started && s.facts_reset) {
        return refuse(Step::Seal, format!("seal incomplete: {s:?}"));
    }
    Ok(())
}

/// The VMM side of the VMGenID requirement: Firecracker exposes VMGenID on x86-64 from 1.9; the
/// pinned build is 1.17. Anything below, or unparsable, is a hard refusal.
pub fn check_vmm_vmgenid(vmm_version: &str) -> Result<()> {
    let v = vmm_version.trim_start_matches('v');
    let mut parts = v.split('.').map(|p| p.parse::<u32>().ok());
    match (parts.next().flatten(), parts.next().flatten()) {
        (Some(1), Some(minor)) if minor >= 9 => Ok(()),
        (Some(major), Some(_)) if major > 1 => Ok(()),
        _ => refuse(Step::Seal, format!("VMM {vmm_version:?} lacks VMGenID: template refused")),
    }
}

/// The ACPI id the guest's `vmgenid` driver matches; present in an uncompressed guest kernel only
/// when `CONFIG_VMGENID=y` (a module or an absent driver cannot reseed a clone at resume).
const VMGENID_HID: &[u8] = b"VMGENCTR";
/// Guest kernel bytes scanned at most.
const KERNEL_SCAN_MAX: u64 = 512 << 20;

/// Whether VMGenID can work for this VMM and guest kernel, probed before a template is built and
/// before every restore loads (the guest's own `sealed.vmgenid_bound` and `restored.generation`
/// remain the proofs; this refuses early and never replaces them).
pub fn probe_vmgenid(vmm_version: &str, kernel: &Path) -> Result<()> {
    check_vmm_vmgenid(vmm_version)?;
    let f = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(kernel)
        .map_err(io_at(Step::Seal))?;
    let m = f.metadata().map_err(io_at(Step::Seal))?;
    if !m.file_type().is_file() {
        return refuse(Step::Seal, "guest kernel is not a regular file");
    }
    let mut r = io::BufReader::with_capacity(1 << 20, f.take(KERNEL_SCAN_MAX));
    let keep = VMGENID_HID.len() - 1;
    let mut window: Vec<u8> = Vec::with_capacity((1 << 20) + keep);
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = r.read(&mut buf).map_err(io_at(Step::Seal))?;
        if n == 0 {
            return refuse(Step::Seal, "guest kernel lacks a built-in VMGenID driver: refused");
        }
        window.extend_from_slice(&buf[..n]);
        if window.windows(VMGENID_HID.len()).any(|w| w == VMGENID_HID) {
            return Ok(());
        }
        let cut = window.len().saturating_sub(keep);
        window.drain(..cut);
    }
}

/// Step 4: free space in the jail at least twice guest memory (`snapshot.py:71-72`). The caller
/// measures `free_bytes` (statvfs on the jail) at the moment of the check.
pub fn check_free_space(free_bytes: u64, guest_memory_bytes: u64) -> Result<()> {
    match guest_memory_bytes.checked_mul(2) {
        Some(need) if free_bytes >= need => Ok(()),
        _ => refuse(Step::FreeSpace, format!("{free_bytes} free < 2 x {guest_memory_bytes}")),
    }
}

/// Free bytes on the jail's filesystem, for [`check_free_space`].
pub fn free_bytes(path: &Path) -> io::Result<u64> {
    crate::sys::free_bytes(path)
}

/// Step 6: refuse if either output exists (or is a dangling link) before `/snapshot/create`.
pub fn refuse_preexisting(jail_root: &Path) -> Result<()> {
    for name in [STATE_FILE, MEMORY_FILE] {
        match fs::symlink_metadata(jail_root.join(name)) {
            Ok(_) => return refuse(Step::Collision, format!("{name} preexists")),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(SnapshotError::Io { step: Step::Collision, source: e }),
        }
    }
    Ok(())
}

/// Step 8's proof: the source VM's STOP passed `HostReadback::complete`. Outputs are never trusted,
/// hashed or published without it.
#[derive(Debug)]
pub struct SourceStopped(());

impl SourceStopped {
    pub fn attest(readback_complete: bool) -> Result<Self> {
        if !readback_complete {
            return refuse(Step::SourceStop, "source STOP readback incomplete");
        }
        Ok(Self(()))
    }
}

// ---- the template store
// --------------------------------------------------------------------------

/// `{sha256, bytes, st_dev, st_ino}` of one template file, read through its descriptor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileIdentity {
    pub sha256: String,
    pub bytes: u64,
    pub st_dev: u64,
    pub st_ino: u64,
}

/// The host a snapshot restores on (only the one that built it).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostBinding {
    pub kernel_release: String,
    pub cpu_model: String,
}

/// One immutable template, strict typed JSON (`RUST_SNAPSHOTS.md` §1 "Manifest").
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TemplateManifest {
    pub template_id: String,
    pub image_digest: String,
    pub kernel_digest: String,
    pub vmm_digest: String,
    pub jailer_digest: String,
    pub vmm_version: String,
    pub snapshot_data_version: String,
    pub recipe_limits_digest: String,
    pub launches_digest: String,
    pub guest_cid: u32,
    pub state: FileIdentity,
    pub memory: FileIdentity,
    pub host: HostBinding,
    pub sealed: Sealed,
    pub build_record: String,
    pub built_at: String,
}

/// What the helper knows about a build before publication.
#[derive(Debug, Clone)]
pub struct BuildInputs {
    pub image_digest: String,
    pub kernel_digest: String,
    pub vmm_digest: String,
    pub jailer_digest: String,
    pub vmm_version: String,
    pub snapshot_data_version: String,
    pub recipe_limits_digest: String,
    pub launches_digest: String,
    pub guest_cid: u32,
    pub guest_memory_bytes: u64,
    /// The source VMM's jailed uid: the only owner the outputs may have before publication.
    pub vmm_uid: u32,
    pub host: HostBinding,
    pub sealed: Sealed,
    pub build_record: String,
    pub built_at: String,
}

/// What a restore must match (`snapshot.py:35-38`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoreExpect {
    pub vmm_digest: String,
    pub vmm_version: String,
    pub recipe_limits_digest: String,
    pub host: HostBinding,
}

/// The root template store. Production owner is root (`TemplateStore::root`); the owner is a
/// field only so portable tests can run unprivileged with the same checks.
#[derive(Debug, Clone)]
pub struct TemplateStore {
    root: PathBuf,
    owner_uid: u32,
    owner_gid: u32,
    witness_gid: u32,
}

/// Three verified descriptors and the manifest they matched.
#[derive(Debug)]
pub struct VerifiedTemplate {
    pub manifest: TemplateManifest,
    /// sha256 of the manifest's bytes, recorded on the restore's ownership record and receipt.
    pub manifest_digest: String,
    state: File,
    memory: File,
    /// Whether the memory file was hashed for this restore (`pool.verify_memory_digest`, the first
    /// restore of an unchanged inode in this process; later ones compare its identity).
    pub memory_rehashed: bool,
}

/// Paths staged into one clone's jail (recorded as `staged {paths}` before creation).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Staged {
    pub state: PathBuf,
    pub memory: PathBuf,
}

impl TemplateStore {
    /// The production store: root-owned, the Witness group reads manifests only.
    pub fn root(root: impl Into<PathBuf>, witness_gid: u32) -> Self {
        Self { root: root.into(), owner_uid: 0, owner_gid: 0, witness_gid }
    }

    /// A store owned by an explicit uid/gid: for unprivileged portable tests only.
    pub fn owned_by(root: impl Into<PathBuf>, uid: u32, gid: u32, witness_gid: u32) -> Self {
        Self { root: root.into(), owner_uid: uid, owner_gid: gid, witness_gid }
    }

    pub fn path(&self) -> &Path {
        &self.root
    }

    pub fn dir(&self, template_id: &str) -> Result<PathBuf> {
        check_template_id(template_id)?;
        Ok(self.root.join(template_id))
    }

    /// Create `templates/` 0700 if missing; refuse an existing one with another owner or mode.
    pub fn ensure(&self) -> Result<()> {
        match fs::create_dir(&self.root) {
            Ok(()) => {
                fs::set_permissions(&self.root, fs::Permissions::from_mode(STORE_MODE))
                    .map_err(io_at(Step::Publish))?;
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(SnapshotError::Io { step: Step::Publish, source: e }),
        }
        let m = fs::symlink_metadata(&self.root).map_err(io_at(Step::Publish))?;
        if !m.is_dir() || m.uid() != self.owner_uid || m.mode() & 0o7777 != STORE_MODE {
            return refuse(Step::Publish, "template store owner or mode");
        }
        Ok(())
    }

    /// Steps 9–12, after [`SourceStopped`]: check both outputs through opened descriptors, chown
    /// and chmod them, rename into `templates/<template_id>/`, hash through the descriptors and
    /// publish the manifest. A template exists only once its manifest does; on any refusal the
    /// partial directory is the build record's residue.
    pub fn publish(
        &self,
        _stopped: SourceStopped,
        jail_root: &Path,
        template_id: &str,
        inputs: &BuildInputs,
    ) -> Result<TemplateManifest> {
        check_sealed(&inputs.sealed)?;
        check_vmm_vmgenid(&inputs.vmm_version)?;
        self.ensure()?;
        let dir = self.dir(template_id)?;
        let state = self.open_output(&jail_root.join(STATE_FILE), inputs.vmm_uid, |n| {
            n <= STATE_MAX && n > 0
        })?;
        let memory = self.open_output(&jail_root.join(MEMORY_FILE), inputs.vmm_uid, |n| {
            n == inputs.guest_memory_bytes
        })?;
        // Step 10: outside any jail, named by a root token the coordinator never sees.
        fs::create_dir(&dir).map_err(io_at(Step::Publish))?;
        fs::set_permissions(&dir, fs::Permissions::from_mode(DIR_MODE))
            .map_err(io_at(Step::Publish))?;
        std::os::unix::fs::chown(&dir, Some(self.owner_uid), Some(self.witness_gid))
            .map_err(io_at(Step::Publish))?;
        for (name, f) in [(STATE_FILE, &state), (MEMORY_FILE, &memory)] {
            let before = f.metadata().map_err(io_at(Step::Publish))?;
            fs::rename(jail_root.join(name), dir.join(name)).map_err(io_at(Step::Publish))?;
            let after = fs::symlink_metadata(dir.join(name)).map_err(io_at(Step::Publish))?;
            if (after.dev(), after.ino()) != (before.dev(), before.ino()) {
                return refuse(Step::Publish, format!("{name} replaced during rename"));
            }
        }
        // Step 11: hash through the same descriptors.
        let state_id = identity(&state, Step::Hash)?;
        let memory_id = identity(&memory, Step::Hash)?;
        let manifest = TemplateManifest {
            template_id: template_id.to_string(),
            image_digest: inputs.image_digest.clone(),
            kernel_digest: inputs.kernel_digest.clone(),
            vmm_digest: inputs.vmm_digest.clone(),
            jailer_digest: inputs.jailer_digest.clone(),
            vmm_version: inputs.vmm_version.clone(),
            snapshot_data_version: inputs.snapshot_data_version.clone(),
            recipe_limits_digest: inputs.recipe_limits_digest.clone(),
            launches_digest: inputs.launches_digest.clone(),
            guest_cid: inputs.guest_cid,
            state: state_id,
            memory: memory_id,
            host: inputs.host.clone(),
            sealed: inputs.sealed,
            build_record: inputs.build_record.clone(),
            built_at: inputs.built_at.clone(),
        };
        // Step 12: temp, fsync, rename, fsync the directory.
        let bytes = serde_json::to_vec(&manifest)
            .map_err(|e| SnapshotError::Refused { step: Step::Manifest, why: e.to_string() })?;
        let tmp = dir.join(".manifest.json.tmp");
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(MANIFEST_MODE)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&tmp)
            .map_err(io_at(Step::Manifest))?;
        fchown(&f, Some(self.owner_uid), Some(self.witness_gid)).map_err(io_at(Step::Manifest))?;
        f.set_permissions(fs::Permissions::from_mode(MANIFEST_MODE))
            .map_err(io_at(Step::Manifest))?;
        f.write_all(&bytes).map_err(io_at(Step::Manifest))?;
        f.sync_all().map_err(io_at(Step::Manifest))?;
        fs::rename(&tmp, dir.join(MANIFEST_FILE)).map_err(io_at(Step::Manifest))?;
        File::open(&dir).and_then(|d| d.sync_all()).map_err(io_at(Step::Manifest))?;
        File::open(&self.root).and_then(|d| d.sync_all()).map_err(io_at(Step::Manifest))?;
        Ok(manifest)
    }

    /// Step 9 for one output: opened no-follow, regular, link count 1, chowned to the owner and
    /// 0400 through the descriptor, then its size checked.
    /// Opened `O_NONBLOCK|O_NOFOLLOW` (a FIFO or device planted at the path cannot hang root),
    /// then `fstat` must show a regular file, one link, owned by the source VMM's uid and of the
    /// right size; only then is it chowned to the store owner and made 0400.
    fn open_output(
        &self,
        path: &Path,
        vmm_uid: u32,
        size_ok: impl Fn(u64) -> bool,
    ) -> Result<File> {
        let f = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
            .open(path)
            .map_err(io_at(Step::Outputs))?;
        let m = f.metadata().map_err(io_at(Step::Outputs))?;
        if !m.file_type().is_file() || m.nlink() != 1 || m.uid() != vmm_uid {
            return refuse(Step::Outputs, format!("{}: type, links or owner", path.display()));
        }
        if !size_ok(m.len()) {
            return refuse(Step::Outputs, format!("{}: size {}", path.display(), m.len()));
        }
        fchown(&f, Some(self.owner_uid), Some(self.owner_gid)).map_err(io_at(Step::Outputs))?;
        f.set_permissions(fs::Permissions::from_mode(FILE_MODE)).map_err(io_at(Step::Outputs))?;
        let m = f.metadata().map_err(io_at(Step::Outputs))?;
        if m.uid() != self.owner_uid || m.mode() & 0o7777 != FILE_MODE || m.nlink() != 1 {
            return refuse(Step::Outputs, format!("{}: chown/chmod readback", path.display()));
        }
        Ok(f)
    }

    /// Before every restore: open all three no-follow, check `fstat` against the manifest and the
    /// modes, rehash the state file (and the memory file when `verify_memory`), and refuse unless
    /// the VMM digest and version, the recipe's limits digest and the host equal the manifest's.
    pub fn verify(
        &self,
        template_id: &str,
        expect: &RestoreExpect,
        verify_memory: bool,
    ) -> Result<VerifiedTemplate> {
        let dir = self.dir(template_id)?;
        let mf = open_nofollow(&dir.join(MANIFEST_FILE)).map_err(io_at(Step::Verify))?;
        let mm = mf.metadata().map_err(io_at(Step::Verify))?;
        if !mm.file_type().is_file() ||
            mm.nlink() != 1 ||
            mm.uid() != self.owner_uid ||
            mm.gid() != self.witness_gid ||
            mm.mode() & 0o7777 != MANIFEST_MODE ||
            mm.len() > 64 * 1024
        {
            return refuse(Step::Verify, "manifest owner, mode, links or size");
        }
        let mut bytes = Vec::with_capacity(mm.len() as usize);
        (&mf).take(64 * 1024 + 1).read_to_end(&mut bytes).map_err(io_at(Step::Verify))?;
        let manifest: TemplateManifest = serde_json::from_slice(&bytes)
            .map_err(|e| SnapshotError::Refused { step: Step::Verify, why: e.to_string() })?;
        if manifest.template_id != template_id {
            return refuse(Step::Verify, "manifest names another template");
        }
        if manifest.vmm_digest != expect.vmm_digest ||
            manifest.vmm_version != expect.vmm_version ||
            manifest.recipe_limits_digest != expect.recipe_limits_digest ||
            manifest.host != expect.host
        {
            return refuse(Step::Verify, "VMM, recipe limits or host differ from the manifest");
        }
        check_sealed(&manifest.sealed)?;
        let state = self.open_template_file(&dir.join(STATE_FILE), &manifest.state)?;
        let memory = self.open_template_file(&dir.join(MEMORY_FILE), &manifest.memory)?;
        if identity(&state, Step::Verify)?.sha256 != manifest.state.sha256 {
            return refuse(Step::Verify, "state digest");
        }
        let memory_rehashed = verify_memory &&
            memory_hashed(&dir.join(MEMORY_FILE), &memory, &manifest.memory.sha256)?;
        Ok(VerifiedTemplate {
            manifest,
            manifest_digest: hex::encode(Sha256::digest(&bytes)),
            state,
            memory,
            memory_rehashed,
        })
    }

    fn open_template_file(&self, path: &Path, want: &FileIdentity) -> Result<File> {
        let f = open_nofollow(path).map_err(io_at(Step::Verify))?;
        let m = f.metadata().map_err(io_at(Step::Verify))?;
        if !m.file_type().is_file() ||
            m.uid() != self.owner_uid ||
            m.mode() & 0o7777 != FILE_MODE ||
            m.nlink() != 1 ||
            m.len() != want.bytes ||
            m.dev() != want.st_dev ||
            m.ino() != want.st_ino
        {
            return refuse(Step::Verify, format!("{}: fstat differs from manifest", path.display()));
        }
        Ok(f)
    }

    /// Published template ids (directories holding a manifest); anything else is residue.
    pub fn list(&self) -> Result<Vec<String>> {
        let mut out = Vec::new();
        let entries = match fs::read_dir(&self.root) {
            Ok(e) => e,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(out),
            Err(e) => return Err(SnapshotError::Io { step: Step::Verify, source: e }),
        };
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if check_template_id(&name).is_ok() && e.path().join(MANIFEST_FILE).exists() {
                out.push(name);
            }
        }
        out.sort();
        Ok(out)
    }

    /// A published manifest, read through the same no-follow, owner and mode checks as
    /// [`TemplateStore::verify`] (its files are checked by `verify` before any use).
    pub fn manifest(&self, template_id: &str) -> Result<TemplateManifest> {
        let dir = self.dir(template_id)?;
        let mf = open_nofollow(&dir.join(MANIFEST_FILE)).map_err(io_at(Step::Verify))?;
        let mm = mf.metadata().map_err(io_at(Step::Verify))?;
        if !mm.file_type().is_file() ||
            mm.nlink() != 1 ||
            mm.uid() != self.owner_uid ||
            mm.mode() & 0o7777 != MANIFEST_MODE ||
            mm.len() > 64 * 1024
        {
            return refuse(Step::Verify, "manifest owner, mode, links or size");
        }
        let mut bytes = Vec::new();
        (&mf).take(64 * 1024 + 1).read_to_end(&mut bytes).map_err(io_at(Step::Verify))?;
        serde_json::from_slice(&bytes)
            .map_err(|e| SnapshotError::Refused { step: Step::Verify, why: e.to_string() })
    }

    /// Retirement: remove the three files and the directory by recorded path, then read back
    /// `Absent`. The caller has already waited for no live restore record referencing it.
    pub fn remove(&self, template_id: &str) -> Result<()> {
        let dir = self.dir(template_id)?;
        for name in [MANIFEST_FILE, STATE_FILE, MEMORY_FILE] {
            match fs::remove_file(dir.join(name)) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(SnapshotError::Io { step: Step::Publish, source: e }),
            }
        }
        match fs::remove_dir(&dir) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(SnapshotError::Io { step: Step::Publish, source: e }),
        }
        match fs::symlink_metadata(&dir) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            _ => refuse(Step::Publish, "retired template still present"),
        }
    }
}

impl VerifiedTemplate {
    /// Restore step 1: copy from the verified descriptors into the new jail (never a hard link),
    /// created exclusively, 0444 to the VMM, byte counts read back.
    pub fn stage(&mut self, jail_root: &Path) -> Result<Staged> {
        let staged =
            Staged { state: jail_root.join(STATE_FILE), memory: jail_root.join(MEMORY_FILE) };
        for (src, dst, want) in [
            (&mut self.state, &staged.state, self.manifest.state.bytes),
            (&mut self.memory, &staged.memory, self.manifest.memory.bytes),
        ] {
            src.seek(SeekFrom::Start(0)).map_err(io_at(Step::Stage))?;
            let mut out = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(STAGED_MODE)
                .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
                .open(dst)
                .map_err(io_at(Step::Stage))?;
            // std::io::copy uses copy_file_range on Linux when both are files.
            let n = io::copy(&mut src.take(want + 1), &mut out).map_err(io_at(Step::Stage))?;
            out.set_permissions(fs::Permissions::from_mode(STAGED_MODE))
                .map_err(io_at(Step::Stage))?;
            out.sync_all().map_err(io_at(Step::Stage))?;
            if n != want {
                return refuse(Step::Stage, format!("{}: copied {n} of {want}", dst.display()));
            }
        }
        Ok(staged)
    }
}

/// A root 128-bit token naming a template directory.
pub fn new_template_id() -> io::Result<String> {
    Ok(hex::encode(urandom::<16>()?))
}

fn check_template_id(id: &str) -> Result<()> {
    if id.len() != 32 || !id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return refuse(Step::Verify, "template id is not a 128-bit hex token");
    }
    Ok(())
}

/// A memory file's full inode identity: device, inode, size, mode, owner, link count, mtime and
/// ctime to the nanosecond. Any write, chmod or replacement changes ctime or the inode.
type Inode = (u64, u64, u64, u32, u32, u64, (i64, i64), (i64, i64));

fn inode(m: &fs::Metadata) -> Inode {
    (
        m.dev(),
        m.ino(),
        m.len(),
        m.mode(),
        m.uid(),
        m.nlink(),
        (m.mtime(), m.mtime_nsec()),
        (m.ctime(), m.ctime_nsec()),
    )
}

/// Memory files this process has hashed to their manifest digest, by path: the inode it hashed.
fn memory_seen() -> &'static Mutex<HashMap<PathBuf, (Inode, String)>> {
    static SEEN: OnceLock<Mutex<HashMap<PathBuf, (Inode, String)>>> = OnceLock::new();
    SEEN.get_or_init(Default::default)
}

/// Check a template's memory file against `want` (its manifest digest). The first check per
/// process hashes it; later restores of the same unchanged inode compare its identity only, as
/// `firecracker/stage.rs` does for the base drive, instead of reading hundreds of MiB per clone.
/// Returns whether this call hashed.
fn memory_hashed(path: &Path, f: &File, want: &str) -> Result<bool> {
    let now = inode(&f.metadata().map_err(io_at(Step::Verify))?);
    let mut seen = memory_seen().lock().unwrap_or_else(|e| e.into_inner());
    if seen.get(path).is_some_and(|(i, sha)| *i == now && sha == want) {
        return Ok(false);
    }
    seen.remove(path);
    if identity(f, Step::Verify)?.sha256 != want {
        return refuse(Step::Verify, "memory digest");
    }
    // only an inode that did not change while it was read is remembered
    if inode(&f.metadata().map_err(io_at(Step::Verify))?) == now {
        seen.insert(path.to_path_buf(), (now, want.to_string()));
    }
    Ok(true)
}

fn open_nofollow(p: &Path) -> io::Result<File> {
    OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC).open(p)
}

/// Hash from offset 0 through the descriptor, with its `fstat` identity.
fn identity(f: &File, step: Step) -> Result<FileIdentity> {
    let m = f.metadata().map_err(io_at(step))?;
    let mut r = f;
    r.seek(SeekFrom::Start(0)).map_err(io_at(step))?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    let mut total = 0u64;
    loop {
        let n = r.read(&mut buf).map_err(io_at(step))?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
        total += n as u64;
    }
    if total != m.len() {
        return refuse(step, "file changed while hashing");
    }
    Ok(FileIdentity {
        sha256: hex::encode(h.finalize()),
        bytes: total,
        st_dev: m.dev(),
        st_ino: m.ino(),
    })
}

fn urandom<const N: usize>() -> io::Result<[u8; N]> {
    let mut b = [0u8; N];
    File::open("/dev/urandom")?.read_exact(&mut b)?;
    Ok(b)
}

// ---- RestoreBind (host half)
// ---------------------------------------------------------------------

/// The one host→guest message (`RUST_GUEST.md` §10). The seed never enters Debug, facts, receipts,
/// argv, environment or files; it is dropped (zeroed) after the frame is written.
#[derive(PartialEq, Eq, Serialize)]
pub struct RestoreBind {
    pub v: u32,
    pub agent: String,
    pub settings: BTreeMap<String, String>,
    seed: String,
    pub realtime_ns: u64,
}

impl fmt::Debug for RestoreBind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RestoreBind")
            .field("v", &self.v)
            .field("agent", &self.agent)
            .field("settings", &self.settings)
            .field("seed", &"<redacted>")
            .field("realtime_ns", &self.realtime_ns)
            .finish()
    }
}

impl Drop for RestoreBind {
    fn drop(&mut self) {
        // Best effort: overwrite in place before the allocation is freed.
        let zeros = "0".repeat(self.seed.len());
        self.seed.replace_range(.., &zeros);
    }
}

impl RestoreBind {
    /// A fresh 32-byte seed from the host's CSPRNG and the host wall clock now.
    pub fn new(agent: &str, settings: BTreeMap<String, String>) -> Result<Self> {
        let seed = hex::encode(urandom::<32>().map_err(io_at(Step::Bind))?);
        let realtime_ns = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(|_| SnapshotError::Refused {
                step: Step::Bind,
                why: "clock before epoch".into(),
            })?
            .as_nanos() as u64;
        let b = Self { v: 1, agent: agent.to_string(), settings, seed, realtime_ns };
        b.frame()?;
        Ok(b)
    }

    pub fn realtime_s(&self) -> i64 {
        (self.realtime_ns / 1_000_000_000) as i64
    }

    /// The §2 frame: 4-byte big-endian length then compact JSON, at most [`BIND_MAX`].
    pub fn frame(&self) -> Result<Vec<u8>> {
        let body = serde_json::to_vec(self)
            .map_err(|e| SnapshotError::Refused { step: Step::Bind, why: e.to_string() })?;
        if body.len() > BIND_MAX {
            return refuse(Step::Bind, "RestoreBind over 4 KiB");
        }
        let mut out = (body.len() as u32).to_be_bytes().to_vec();
        out.extend_from_slice(&body);
        Ok(out)
    }
}

/// Bind: listen on the clone's `v.sock_4003`, answer the first dial with exactly one frame, close.
/// The parked guest redials every `bind_retry_ms`, so the deadline covers one retry interval plus
/// slack. Consumes the message: it cannot be sent twice.
pub async fn serve_bind(
    listener: &UnixListener,
    bind: RestoreBind,
    deadline: Duration,
) -> Result<()> {
    let mut frame = bind.frame()?;
    drop(bind);
    let r = tokio::time::timeout(deadline, async {
        let (mut s, _) = listener.accept().await?;
        s.write_all(&frame).await?;
        s.shutdown().await
    })
    .await;
    frame.fill(0);
    match r {
        Ok(r) => r.map_err(io_at(Step::Bind)),
        Err(_) => refuse(Step::Bind, "guest did not dial 4003 before the bind deadline"),
    }
}

/// The bind listener's path in a clone's jail (Firecracker's guest-initiated `<uds>_<port>`).
pub fn bind_socket(jail_root: &Path) -> PathBuf {
    jail_root.join(format!("{VSOCK_UDS}_{VSOCK_RESTORE_PORT}"))
}

// ---- restore fact checks
// -------------------------------------------------------------------------

/// How a handle started; decides the first-facts rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HandleKind {
    Cold,
    Template,
    Restored,
}

/// The first-facts rule per handle kind (`RUST_GUEST.md` §4 extended by §2.5): cold `facts,
/// launches, …`; restored `facts, restored, bound, launches, …`; a cold handle receiving
/// `restored`/`bound`/`sealed`, a template handle receiving `ready`, `restored` or `bound`, or a
/// restored handle receiving a second `restored`/`bound` or `sealed`, refuses. Returns the index of
/// the first violation.
pub fn check_fact_order(kind: HandleKind, kinds: &[&str]) -> std::result::Result<(), usize> {
    let lead: &[&str] = match kind {
        HandleKind::Cold | HandleKind::Template => &["facts", "launches"],
        HandleKind::Restored => &["facts", "restored", "bound", "launches"],
    };
    for (i, k) in kinds.iter().enumerate() {
        if let Some(want) = lead.get(i) {
            if k != want {
                return Err(i);
            }
            continue;
        }
        let bad = match kind {
            HandleKind::Cold => matches!(*k, "restored" | "bound" | "sealed"),
            HandleKind::Template => matches!(*k, "ready" | "restored" | "bound"),
            HandleKind::Restored => matches!(*k, "restored" | "bound" | "sealed"),
        };
        if bad {
            return Err(i);
        }
    }
    Ok(())
}

/// The helper's checks on a clone's `restored` and `bound` (`snapshot.py:133-138`): generation at
/// least 1, the sample 64 lowercase hex, the boot id a v4 UUID, the clock within 1 s of what was
/// sent, and the sample different from every other clone's.
pub fn check_restore_facts<'a>(
    restored: &Restored,
    bound: &Bound,
    sent_realtime_s: i64,
    other_samples: impl IntoIterator<Item = &'a str>,
) -> Result<()> {
    if restored.generation < 1 {
        return refuse(Step::Restored, "no VMGenID fork notification");
    }
    let hex64 = bound.random_sample.len() == 64 &&
        bound.random_sample.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    if !hex64 {
        return refuse(Step::Bound, "random_sample shape");
    }
    if !is_uuid_v4(&bound.boot_id) {
        return refuse(Step::Bound, "boot_id shape");
    }
    // Reject non-positive values first; abs_diff cannot overflow on i64::MIN/MAX.
    if bound.realtime_s <= 0 ||
        sent_realtime_s <= 0 ||
        bound.realtime_s.abs_diff(sent_realtime_s) > 1
    {
        return refuse(Step::Bound, "guest clock not set within 1 s");
    }
    if other_samples.into_iter().any(|s| s == bound.random_sample) {
        return refuse(Step::Bound, "random_sample repeats another clone's");
    }
    Ok(())
}

fn is_uuid_v4(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 36 &&
        b.iter().enumerate().all(|(i, c)| match i {
            8 | 13 | 18 | 23 => *c == b'-',
            _ => matches!(c, b'0'..=b'9' | b'a'..=b'f'),
        }) &&
        b[14] == b'4' &&
        matches!(b[19], b'8' | b'9' | b'a' | b'b')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "os-snap-{tag}-{}-{}",
            std::process::id(),
            hex::encode(urandom::<4>().unwrap())
        ));
        fs::create_dir(&d).unwrap();
        d
    }

    fn test_uid() -> u32 {
        let d = tmp("uid");
        let uid = fs::metadata(&d).unwrap().uid();
        fs::remove_dir(&d).unwrap();
        uid
    }

    /// The unprivileged store: same checks, the test user as owner and witness group.
    fn store(base: &Path) -> TemplateStore {
        let m = fs::metadata(base).unwrap();
        TemplateStore::owned_by(base.join("templates"), m.uid(), m.gid(), m.gid())
    }

    fn sealed() -> Sealed {
        Sealed {
            cohort_empty: true,
            no_workload_started: true,
            vmgenid_bound: true,
            vmfork_notifications: 0,
            facts_reset: true,
        }
    }

    fn inputs(mem: u64) -> BuildInputs {
        BuildInputs {
            image_digest: "i".repeat(64),
            kernel_digest: "k".repeat(64),
            vmm_digest: "f".repeat(64),
            jailer_digest: "j".repeat(64),
            vmm_version: "1.17.0".into(),
            snapshot_data_version: "v7.0.0".into(),
            recipe_limits_digest: "r".repeat(64),
            launches_digest: "l".repeat(64),
            guest_cid: 3,
            guest_memory_bytes: mem,
            vmm_uid: test_uid(),
            host: HostBinding { kernel_release: "6.1".into(), cpu_model: "test".into() },
            sealed: sealed(),
            build_record: "build-1".into(),
            built_at: "2026-10-14T00:00:00Z".into(),
        }
    }

    fn expect() -> RestoreExpect {
        RestoreExpect {
            vmm_digest: "f".repeat(64),
            vmm_version: "1.17.0".into(),
            recipe_limits_digest: "r".repeat(64),
            host: HostBinding { kernel_release: "6.1".into(), cpu_model: "test".into() },
        }
    }

    fn outputs(jail: &Path, state: &[u8], mem: &[u8]) {
        fs::write(jail.join(STATE_FILE), state).unwrap();
        fs::write(jail.join(MEMORY_FILE), mem).unwrap();
    }

    fn published(base: &Path) -> (TemplateStore, String) {
        let jail = base.join("jail");
        fs::create_dir(&jail).unwrap();
        outputs(&jail, b"state", &[7u8; 4096]);
        let s = store(base);
        let id = new_template_id().unwrap();
        s.publish(SourceStopped::attest(true).unwrap(), &jail, &id, &inputs(4096)).unwrap();
        (s, id)
    }

    #[test]
    fn publish_sets_modes_and_a_manifest_that_verifies() {
        let base = tmp("pub");
        let (s, id) = published(&base);
        let dir = s.dir(&id).unwrap();
        let mode = |n: &str| fs::symlink_metadata(dir.join(n)).unwrap().mode() & 0o7777;
        assert_eq!(fs::symlink_metadata(s.path()).unwrap().mode() & 0o7777, STORE_MODE);
        assert_eq!(fs::symlink_metadata(&dir).unwrap().mode() & 0o7777, DIR_MODE);
        assert_eq!(mode(STATE_FILE), FILE_MODE);
        assert_eq!(mode(MEMORY_FILE), FILE_MODE);
        assert_eq!(mode(MANIFEST_FILE), MANIFEST_MODE);
        assert!(!base.join("jail").join(STATE_FILE).exists(), "outputs moved out of the jail");
        let v = s.verify(&id, &expect(), true).unwrap();
        assert!(v.memory_rehashed);
        assert_eq!(v.manifest.memory.bytes, 4096);
        assert_eq!(v.manifest_digest.len(), 64);
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn a_short_memory_file_is_a_failed_build() {
        let base = tmp("short");
        let jail = base.join("jail");
        fs::create_dir(&jail).unwrap();
        outputs(&jail, b"state", &[1u8; 100]);
        let r = store(&base).publish(
            SourceStopped::attest(true).unwrap(),
            &jail,
            &new_template_id().unwrap(),
            &inputs(4096),
        );
        assert!(matches!(r, Err(SnapshotError::Refused { step: Step::Outputs, .. })), "{r:?}");
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn a_linked_or_symlinked_output_is_refused() {
        let base = tmp("link");
        let jail = base.join("jail");
        fs::create_dir(&jail).unwrap();
        outputs(&jail, b"state", &[0u8; 64]);
        fs::hard_link(jail.join(STATE_FILE), base.join("other")).unwrap();
        let r = store(&base).publish(
            SourceStopped::attest(true).unwrap(),
            &jail,
            &new_template_id().unwrap(),
            &inputs(64),
        );
        assert!(matches!(r, Err(SnapshotError::Refused { step: Step::Outputs, .. })), "{r:?}");
        fs::remove_file(jail.join(STATE_FILE)).unwrap();
        std::os::unix::fs::symlink(base.join("other"), jail.join(STATE_FILE)).unwrap();
        let r = store(&base).publish(
            SourceStopped::attest(true).unwrap(),
            &jail,
            &new_template_id().unwrap(),
            &inputs(64),
        );
        assert!(matches!(r, Err(SnapshotError::Io { step: Step::Outputs, .. })), "{r:?}");
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn no_vmgenid_no_template() {
        assert!(check_sealed(&Sealed { vmgenid_bound: false, ..sealed() }).is_err());
        assert!(check_sealed(&Sealed { cohort_empty: false, ..sealed() }).is_err());
        assert!(check_sealed(&Sealed { facts_reset: false, ..sealed() }).is_err());
        assert!(check_sealed(&sealed()).is_ok());
        assert!(check_vmm_vmgenid("1.17.1").is_ok());
        assert!(check_vmm_vmgenid("v1.9.0").is_ok());
        assert!(check_vmm_vmgenid("1.8.0").is_err());
        assert!(check_vmm_vmgenid("garbage").is_err());
        let base = tmp("nogen");
        let jail = base.join("jail");
        fs::create_dir(&jail).unwrap();
        outputs(&jail, b"s", &[0u8; 8]);
        let mut i = inputs(8);
        i.sealed.vmgenid_bound = false;
        let r = store(&base).publish(
            SourceStopped::attest(true).unwrap(),
            &jail,
            &new_template_id().unwrap(),
            &i,
        );
        assert!(matches!(r, Err(SnapshotError::Refused { step: Step::Seal, .. })));
        assert!(jail.join(STATE_FILE).exists(), "nothing moved on refusal");
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn vmgenid_probe_needs_vmm_and_kernel_support() {
        let base = tmp("gen");
        let with = base.join("vmlinux");
        let mut bytes = vec![0u8; (1 << 20) - 3];
        bytes.extend_from_slice(b"VMGENCTR"); // straddles the 1 MiB read boundary
        bytes.extend_from_slice(&[0u8; 100]);
        fs::write(&with, &bytes).unwrap();
        let without = base.join("plain");
        fs::write(&without, vec![1u8; 4096]).unwrap();
        assert!(probe_vmgenid("1.17.0", &with).is_ok());
        assert!(probe_vmgenid("1.8.0", &with).is_err(), "VMM too old");
        assert!(matches!(
            probe_vmgenid("1.17.0", &without),
            Err(SnapshotError::Refused { step: Step::Seal, .. })
        ));
        std::os::unix::fs::symlink(&with, base.join("link")).unwrap();
        assert!(probe_vmgenid("1.17.0", &base.join("link")).is_err(), "no symlinks");
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn build_preconditions() {
        assert!(SourceStopped::attest(false).is_err());
        assert!(check_free_space(2 << 30, 1 << 30).is_ok());
        assert!(check_free_space((2 << 30) - 1, 1 << 30).is_err());
        assert!(check_free_space(u64::MAX, u64::MAX).is_err());
        let base = tmp("pre");
        assert!(refuse_preexisting(&base).is_ok());
        std::os::unix::fs::symlink("/nonexistent", base.join(MEMORY_FILE)).unwrap();
        assert!(matches!(
            refuse_preexisting(&base),
            Err(SnapshotError::Refused { step: Step::Collision, .. })
        ));
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn verify_refuses_tamper_mode_and_mismatch() {
        let base = tmp("tamper");
        let (s, id) = published(&base);
        let dir = s.dir(&id).unwrap();
        let mut e = expect();
        e.vmm_version = "1.17.1".into();
        assert!(s.verify(&id, &e, false).is_err());
        let mut e = expect();
        e.host.cpu_model = "other".into();
        assert!(s.verify(&id, &e, false).is_err());
        // Verified once, then only by identity: the second restore reads none of it.
        assert!(s.verify(&id, &expect(), true).unwrap().memory_rehashed);
        assert!(!s.verify(&id, &expect(), true).unwrap().memory_rehashed);
        // A memory byte flipped in place (same inode and size): its ctime moves, so it is hashed
        // again and caught.
        let mem = dir.join(MEMORY_FILE);
        fs::set_permissions(&mem, fs::Permissions::from_mode(0o600)).unwrap();
        let mut f = OpenOptions::new().write(true).open(&mem).unwrap();
        f.write_all(&[8u8]).unwrap();
        drop(f);
        assert!(s.verify(&id, &expect(), true).is_err(), "mode 0600 refused");
        fs::set_permissions(&mem, fs::Permissions::from_mode(FILE_MODE)).unwrap();
        assert!(s.verify(&id, &expect(), false).is_ok(), "no memory rehash: fd identity only");
        assert!(matches!(
            s.verify(&id, &expect(), true),
            Err(SnapshotError::Refused { step: Step::Verify, .. })
        ));
        // A replaced file (new inode) is refused by fstat identity.
        let st = dir.join(STATE_FILE);
        // Keep the old inode allocated so unlink/recreate cannot immediately reuse it.
        let original = File::open(&st).unwrap();
        let before = original.metadata().unwrap();
        let bytes = fs::read(&st).unwrap();
        fs::remove_file(&st).unwrap();
        fs::write(&st, bytes).unwrap();
        fs::set_permissions(&st, fs::Permissions::from_mode(FILE_MODE)).unwrap();
        let after = fs::metadata(&st).unwrap();
        assert_ne!((before.dev(), before.ino()), (after.dev(), after.ino()));
        assert!(matches!(
            s.verify(&id, &expect(), false),
            Err(SnapshotError::Refused { step: Step::Verify, .. })
        ));
        drop(original);
        assert!(s.verify("not-a-token", &expect(), false).is_err());
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn stage_copies_from_descriptors_and_template_is_untouched() {
        let base = tmp("stage");
        let (s, id) = published(&base);
        let before = s.verify(&id, &expect(), true).unwrap().manifest;
        let mut v = s.verify(&id, &expect(), true).unwrap();
        let jail = base.join("clone");
        fs::create_dir(&jail).unwrap();
        let staged = v.stage(&jail).unwrap();
        let m = fs::metadata(&staged.memory).unwrap();
        assert_eq!(m.mode() & 0o7777, STAGED_MODE);
        assert_eq!(m.nlink(), 1, "copy, never a hard link");
        assert_eq!(fs::read(&staged.memory).unwrap(), vec![7u8; 4096]);
        assert!(v.stage(&jail).is_err(), "staging is exclusive");
        assert_eq!(s.verify(&id, &expect(), true).unwrap().manifest, before);
        s.remove(&id).unwrap();
        assert!(!s.dir(&id).unwrap().exists());
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn manifest_is_strict() {
        let base = tmp("strict");
        let (s, id) = published(&base);
        let path = s.dir(&id).unwrap().join(MANIFEST_FILE);
        let mut v: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        v["extra"] = json!(1);
        assert!(serde_json::from_value::<TemplateManifest>(v).is_err());
        fs::remove_dir_all(&base).unwrap();
    }

    /// A one-shot fake Firecracker API: answers each connection from `replies` in order and
    /// records the request lines and bodies.
    async fn fake_api(
        path: PathBuf,
        replies: Vec<(u16, &'static str)>,
    ) -> tokio::task::JoinHandle<Vec<String>> {
        let l = UnixListener::bind(&path).unwrap();
        tokio::spawn(async move {
            let mut seen = Vec::new();
            for (status, body) in replies {
                let (mut s, _) = l.accept().await.unwrap();
                let mut buf = vec![0u8; 8192];
                let mut got = Vec::new();
                loop {
                    let n = s.read(&mut buf).await.unwrap();
                    got.extend_from_slice(&buf[..n]);
                    let text = String::from_utf8_lossy(&got).to_string();
                    if let Some(i) = text.find("\r\n\r\n") {
                        let len: usize = text
                            .lines()
                            .find_map(|l| l.strip_prefix("Content-Length: "))
                            .map(|v| v.trim().parse().unwrap())
                            .unwrap_or(0);
                        if got.len() >= i + 4 + len {
                            let line = text.lines().next().unwrap().to_string();
                            seen.push(format!("{line} {}", &text[i + 4..]));
                            break;
                        }
                    }
                    if n == 0 {
                        break;
                    }
                }
                let reply =
                    format!("HTTP/1.1 {status} X\r\nContent-Length: {}\r\n\r\n{body}", body.len());
                s.write_all(reply.as_bytes()).await.unwrap();
            }
            seen
        })
    }

    #[tokio::test]
    async fn api_pause_create_load_and_readback() {
        let base = tmp("api");
        let sock = base.join("api.sock");
        let h = fake_api(
            sock.clone(),
            vec![
                (204, ""),
                (200, r#"{"id":"vm-1","state":"Paused","vmm_version":"1.17.0","app_name":"Firecracker"}"#),
                (204, ""),
                (204, ""),
                (200, r#"{"id":"vm-1","state":"Running","vmm_version":"1.17.0","app_name":"Firecracker"}"#),
                (200, r#"{"firecracker_version":"1.17.0"}"#),
            ],
        )
        .await;
        let api = Api::new(&sock);
        assert_eq!(api.pause("vm-1").await.unwrap().state, "Paused");
        api.create_full().await.unwrap();
        assert_eq!(api.load_and_resume("vm-1").await.unwrap().state, "Running");
        assert_eq!(api.version().await.unwrap(), "1.17.0");
        let seen = h.await.unwrap();
        assert!(seen[0].starts_with("PATCH /vm ") && seen[0].contains("\"Paused\""));
        assert!(
            seen[2].starts_with("PUT /snapshot/create ") &&
                seen[2].contains("\"sync_snapshot_files\":true")
        );
        assert!(
            seen[3].starts_with("PUT /snapshot/load ") &&
                seen[3].contains("\"backend_type\":\"File\"")
        );
        assert!(seen[3].contains("\"resume_vm\":true") && !seen[3].contains("network_overrides"));
        fs::remove_dir_all(&base).unwrap();
    }

    #[tokio::test]
    async fn api_refuses_wrong_state_id_and_errors() {
        let base = tmp("apibad");
        let sock = base.join("api.sock");
        let h = fake_api(
            sock.clone(),
            vec![
                (204, ""),
                (200, r#"{"id":"vm-2","state":"Paused"}"#),
                (400, r#"{"fault_message":"no"}"#),
            ],
        )
        .await;
        let api = Api::new(&sock);
        assert!(matches!(
            api.pause("vm-1").await,
            Err(SnapshotError::Refused { step: Step::Pause, .. })
        ));
        assert!(matches!(api.create_full().await, Err(SnapshotError::Api { status: 400, .. })));
        h.await.unwrap();
        fs::remove_dir_all(&base).unwrap();
    }

    #[tokio::test]
    async fn bind_is_one_frame_then_close_and_redacted() {
        let base = tmp("bind");
        let path = bind_socket(&base);
        let l = UnixListener::bind(&path).unwrap();
        let b =
            RestoreBind::new("local/agent-1", BTreeMap::from([("episodes".into(), "3".into())]))
                .unwrap();
        let sent_s = b.realtime_s();
        assert!(!format!("{b:?}").contains(&b.seed), "seed never in Debug");
        let client = tokio::spawn(async move {
            let mut s = UnixStream::connect(&path).await.unwrap();
            let mut all = Vec::new();
            s.read_to_end(&mut all).await.unwrap();
            all
        });
        serve_bind(&l, b, Duration::from_secs(5)).await.unwrap();
        let all = client.await.unwrap();
        let n = u32::from_be_bytes(all[..4].try_into().unwrap()) as usize;
        assert_eq!(all.len(), 4 + n, "exactly one frame");
        let v: Value = serde_json::from_slice(&all[4..]).unwrap();
        assert_eq!(v["v"], 1);
        assert_eq!(v["seed"].as_str().unwrap().len(), 64);
        assert_eq!((v["realtime_ns"].as_u64().unwrap() / 1_000_000_000) as i64, sent_s);
        let keys: Vec<_> = v.as_object().unwrap().keys().cloned().collect();
        assert_eq!(keys, ["v", "agent", "settings", "seed", "realtime_ns"]);
        fs::remove_dir_all(&base).unwrap();
    }

    #[tokio::test]
    async fn bind_times_out_without_a_dial() {
        let base = tmp("bindto");
        let l = UnixListener::bind(bind_socket(&base)).unwrap();
        let b = RestoreBind::new("local/agent-1", BTreeMap::new()).unwrap();
        let r = serve_bind(&l, b, Duration::from_millis(50)).await;
        assert!(matches!(r, Err(SnapshotError::Refused { step: Step::Bind, .. })));
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn bind_frame_is_bounded() {
        let big = BTreeMap::from([("k".to_string(), "x".repeat(5000))]);
        assert!(RestoreBind::new("a", big).is_err());
    }

    #[test]
    fn a_fifo_or_foreign_owner_output_is_refused_without_hanging() {
        let base = tmp("fifo");
        let jail = base.join("jail");
        fs::create_dir(&jail).unwrap();
        fs::write(jail.join(MEMORY_FILE), [0u8; 8]).unwrap();
        let st = std::process::Command::new("mkfifo").arg(jail.join(STATE_FILE)).status().unwrap();
        assert!(st.success());
        let r = store(&base).publish(
            SourceStopped::attest(true).unwrap(),
            &jail,
            &new_template_id().unwrap(),
            &inputs(8),
        );
        assert!(matches!(r, Err(SnapshotError::Refused { step: Step::Outputs, .. })), "{r:?}");
        fs::remove_file(jail.join(STATE_FILE)).unwrap();
        fs::write(jail.join(STATE_FILE), b"s").unwrap();
        let mut i = inputs(8);
        i.vmm_uid = i.vmm_uid.wrapping_add(1);
        let r = store(&base).publish(
            SourceStopped::attest(true).unwrap(),
            &jail,
            &new_template_id().unwrap(),
            &i,
        );
        assert!(matches!(r, Err(SnapshotError::Refused { step: Step::Outputs, .. })), "{r:?}");
        let mode = fs::metadata(jail.join(STATE_FILE)).unwrap().mode() & 0o7777;
        assert_ne!(mode, FILE_MODE, "nothing chmodded before the checks");
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn restore_facts_checks() {
        let bound = Bound {
            boot_id: "0123abcd-0000-4000-8000-0123456789ab".into(),
            random_sample: "ab".repeat(32),
            realtime_s: 1000,
        };
        let r = Restored { generation: 1 };
        assert!(check_restore_facts(&r, &bound, 1000, []).is_ok());
        assert!(check_restore_facts(&r, &bound, 1001, []).is_ok());
        assert!(check_restore_facts(&r, &bound, 1002, []).is_err());
        assert!(check_restore_facts(&Restored { generation: 0 }, &bound, 1000, []).is_err());
        let same = "ab".repeat(32);
        assert!(check_restore_facts(&r, &bound, 1000, [same.as_str()]).is_err());
        let bad = Bound { boot_id: "0123abcd-0000-1000-8000-0123456789ab".into(), ..bound.clone() };
        assert!(check_restore_facts(&r, &bad, 1000, []).is_err());
        for t in [i64::MIN, -1, 0] {
            let bad = Bound { realtime_s: t, ..bound.clone() };
            assert!(check_restore_facts(&r, &bad, 1000, []).is_err());
        }
        let bad = Bound { realtime_s: i64::MAX, ..bound.clone() };
        assert!(check_restore_facts(&r, &bad, i64::MAX, []).is_ok());
        assert!(check_restore_facts(&r, &bad, 1, []).is_err());
        let bad = Bound { random_sample: "AB".repeat(32), ..bound };
        assert!(check_restore_facts(&r, &bad, 1000, []).is_err());
    }

    #[test]
    fn fact_order_per_handle_kind() {
        use HandleKind::*;
        assert!(check_fact_order(Restored, &["facts", "restored", "bound", "launches", "ready"])
            .is_ok());
        assert_eq!(check_fact_order(Restored, &["facts", "bound", "restored"]), Err(1));
        assert_eq!(check_fact_order(Restored, &["facts", "launches"]), Err(1));
        assert_eq!(
            check_fact_order(Restored, &["facts", "restored", "bound", "launches", "restored"]),
            Err(4)
        );
        assert!(check_fact_order(Cold, &["facts", "launches", "timing", "ready"]).is_ok());
        assert_eq!(check_fact_order(Cold, &["facts", "launches", "restored"]), Err(2));
        assert!(check_fact_order(Template, &["facts", "launches", "timing", "sealed"]).is_ok());
        assert_eq!(check_fact_order(Template, &["facts", "launches", "ready"]), Err(2));
    }
}
