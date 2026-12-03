//! The root-owned public deployment descriptor (RUST_SERVICE_COMPOSITION.md "Registered
//! deployment"): protocol version, pinned run id, spec digest, artifact digests, role identities,
//! edge slots, frozen recipes, cgroup caps, the socket map and the sealed secret *paths*. No secret
//! bytes ever appear here. Parsing is strict (unknown or duplicate fields, trailing data and deep
//! nesting refuse); validation is pure and portable so the controller and the registration step
//! share one admission predicate.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

use openswarm_service_auth::{
    sealed::{SealedError, SealedProfile, SealedReader, TrustedDir},
    AuthError, NativeRoleUids, ServiceRole,
};
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// The only descriptor version this controller admits.
pub const VERSION: &str = "openswarm.deployment.v1";
/// A descriptor larger than this is refused before parsing.
pub const MAX_BYTES: u64 = 256 * 1024;
/// Every host service that gets a unit, a slice and a cgroup cap.
pub const SERVICES: [&str; 5] = ["edge", "world", "gateway", "witness", "helper"];
/// Every role charged a cgroup cap (C8 charges the coordinator and the observer too).
pub const CHARGED: [&str; 7] =
    ["edge", "world", "gateway", "witness", "helper", "coordinator", "observer"];
/// The endpoints other services reach (never probed by the controller), with the serving role.
pub const SERVICE_ENDPOINTS: [(&str, ServerRole); 6] = [
    ("world-agent", ServerRole::Service(ServiceRole::World)),
    ("world-live", ServerRole::Service(ServiceRole::World)),
    ("gateway-model", ServerRole::Service(ServiceRole::Gateway)),
    ("witness-input", ServerRole::Service(ServiceRole::Witness)),
    ("witness-observe", ServerRole::Service(ServiceRole::Witness)),
    ("world-replay", ServerRole::Service(ServiceRole::Witness)),
];
/// Every endpoint the controller may be registered to reach, with the role that serves it.
pub const ENDPOINTS: [(&str, ServerRole); 6] = [
    ("lifecycle-control", ServerRole::Helper),
    ("lifecycle-stop", ServerRole::Helper),
    ("world-control", ServerRole::Service(ServiceRole::World)),
    ("gateway-admin", ServerRole::Service(ServiceRole::Gateway)),
    ("witness-verify", ServerRole::Service(ServiceRole::Witness)),
    ("observer", ServerRole::Service(ServiceRole::World)),
];
const MAX_RUN_ID: usize = 64;
const MAX_LIMIT_S: u64 = 24 * 3600;
const MAX_VMS: u32 = 1000;

/// Who serves an endpoint: the root helper or one registered nonroot service.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ServerRole {
    Helper,
    Service(ServiceRole),
}

/// `sha256:<64 lowercase hex>`; the only digest form the descriptor carries.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Digest(String);

impl Digest {
    /// Parse and check the form; the value is otherwise opaque.
    pub fn parse(s: &str) -> Result<Self, DescriptorError> {
        let hex = s.strip_prefix("sha256:").ok_or_else(|| DescriptorError::Digest(s.into()))?;
        if hex.len() != 64 || !hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
            return Err(DescriptorError::Digest(s.into()));
        }
        Ok(Self(s.to_owned()))
    }

    /// The digest of `bytes`, in descriptor form.
    pub fn of(bytes: &[u8]) -> Self {
        use sha2::Digest as _;
        Self(format!("sha256:{}", hex::encode(sha2::Sha256::digest(bytes))))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    fn check(&self) -> Result<(), DescriptorError> {
        Self::parse(&self.0).map(|_| ())
    }
}

/// A pinned installed file: its fixed absolute path and the digest registration verified.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Artifact {
    pub path: PathBuf,
    pub sha256: Digest,
}

/// One registered host identity: a dedicated user and its primary group.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Identity {
    pub uid: u32,
    pub gid: u32,
}

/// Every host role's identity. The helper is root and is not listed.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Roles {
    pub coordinator: Identity,
    pub edge: Identity,
    pub world: Identity,
    pub gateway: Identity,
    pub witness: Identity,
    pub observer: Identity,
}

impl Roles {
    pub fn get(&self, role: ServiceRole) -> Identity {
        match role {
            ServiceRole::Coordinator => self.coordinator,
            ServiceRole::Edge => self.edge,
            ServiceRole::World => self.world,
            ServiceRole::Gateway => self.gateway,
            ServiceRole::Witness => self.witness,
            ServiceRole::Observer => self.observer,
        }
    }

    /// The validated, pairwise distinct nonroot role map (service-auth owns the rule).
    pub fn uids(&self) -> Result<NativeRoleUids, AuthError> {
        NativeRoleUids::new(ServiceRole::ALL.map(|r| (r, self.get(r).uid)))
    }
}

/// One edge slot: the immutable participant it relays, the jail UID the VMM runs under, and the
/// precreated participant socket.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EdgeSlot {
    pub slot: u32,
    pub participant: String,
    pub jail_uid: u32,
    pub socket: PathBuf,
}

/// The role a frozen recipe boots; live and replay worlds keep distinct identities.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RecipeRole {
    Agent,
    WorldLive,
    WorldReplay,
}

/// The public part of a frozen VM recipe. The helper holds the full root recipe; the descriptor
/// carries what the controller may select and what the witness binds receipts to.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Recipe {
    pub role: RecipeRole,
    pub participant: String,
    /// Agents relay through one slot; worlds have none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edge_slot: Option<u32>,
    pub cpus: u32,
    pub memory_mib: u32,
    pub pids: u32,
    pub image: Digest,
    /// Registered templated (C11): the controller starts it with `START { warm: true }`. Only an
    /// agent recipe may be; absent means cold, and a cold descriptor serializes as before.
    #[serde(default, skip_serializing_if = "is_false")]
    pub warm: bool,
}

fn is_false(b: &bool) -> bool {
    !*b
}

/// A service's cgroup caps, rendered into its systemd slice.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Caps {
    pub memory_max_mib: u64,
    pub cpu_quota_percent: u32,
    pub tasks_max: u32,
    /// `RLIMIT_NOFILE` for the role's processes (C8 charges descriptors per role).
    pub nofile: u32,
}

/// One registered endpoint: its socket path, the kernel UID that must serve it, and the dedicated
/// group and mode provisioning gives the socket.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Endpoint {
    pub path: PathBuf,
    pub server_uid: u32,
    pub group: String,
    /// The endpoint group's gid (the socket is chgrp'd to it).
    pub gid: u32,
    pub mode: String,
}

/// Where registration sealed the per-run secrets. Paths only; the controller never opens them.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SealedSecrets {
    /// `edge`, `world`, `gateway`: each role's own 0440 copy of the run's tag secret.
    pub tag_secret: BTreeMap<String, PathBuf>,
    /// The gateway's provider key copy.
    pub provider_key: PathBuf,
}

/// Bounds the controller must respect; all in seconds except `max_vms`.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Limits {
    pub max_vms: u32,
    pub control_timeout_s: u64,
    pub start_timeout_s: u64,
    pub ready_timeout_s: u64,
    pub drain_timeout_s: u64,
    pub stop_timeout_s: u64,
}

/// The descriptor itself. See [`Descriptor::validate`] for what admission requires.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Descriptor {
    pub version: String,
    pub run_id: String,
    pub spec_digest: Digest,
    /// Requested agent START window, checked against the root helper's capacity at registration.
    #[serde(default = "legacy_start_parallel")]
    pub start_parallel: u32,
    /// API 2 custom-world declaration bound into the root-owned deployment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub world_manifest: Option<serde_json::Value>,
    /// `openswarm`, `kernel`, `firecracker`, `jailer`, `guest-image`, plus pinned clients by name.
    pub artifacts: BTreeMap<String, Artifact>,
    pub roles: Roles,
    pub edge_slots: Vec<EdgeSlot>,
    /// Keyed by the helper's recipe digest.
    pub recipes: BTreeMap<Digest, Recipe>,
    pub caps: BTreeMap<String, Caps>,
    pub sockets: BTreeMap<String, Endpoint>,
    pub secrets: SealedSecrets,
    pub limits: Limits,
    /// The root-owned directory the helper publishes receipts into; only the witness reads it.
    pub receipts_dir: PathBuf,
}

fn legacy_start_parallel() -> u32 {
    1
}

/// Typed refusals: the controller's evidence records the variant, never a guessed string.
#[derive(Debug, Error)]
pub enum DescriptorError {
    #[error("descriptor version {0:?} is not {VERSION}")]
    Version(String),
    #[error("run id must be 1..={MAX_RUN_ID} of [a-z0-9-]")]
    RunId,
    #[error("malformed digest {0:?}")]
    Digest(String),
    #[error("artifact {0} is missing")]
    MissingArtifact(&'static str),
    #[error("artifact {0:?} path is not absolute")]
    ArtifactPath(String),
    #[error("role identities: {0}")]
    Roles(#[from] AuthError),
    #[error("role {0:?} has gid 0")]
    RootGid(ServiceRole),
    #[error("edge slot {slot}: {why}")]
    EdgeSlot { slot: u32, why: &'static str },
    #[error("coordinator uid {0} collides with an edge slot jail uid")]
    CoordinatorIsJailUid(u32),
    #[error("recipe {0}: {1}")]
    Recipe(String, &'static str),
    #[error("recipes: {0}")]
    Recipes(&'static str),
    #[error("caps for {0:?} are missing or zero")]
    Caps(String),
    #[error("endpoint {0:?}: {1}")]
    Endpoint(String, &'static str),
    #[error("secrets: {0}")]
    Secrets(&'static str),
    #[error("limits: {0}")]
    Limits(&'static str),
    #[error("receipts dir is not absolute")]
    ReceiptsDir,
    #[error("descriptor is not strict JSON: {0}")]
    Json(#[from] serde_json::Error),
    #[error("descriptor {path}: {why}")]
    File { path: PathBuf, why: String },
    /// The sealed read refused: an ancestor, the directory or the file failed a check on its
    /// opened descriptor (`openswarm_service_auth::sealed`).
    #[error("descriptor: {0}")]
    Sealed(#[from] SealedError),
}

/// Which sealed policy a descriptor read enforces. The native controller always uses
/// [`FileTrust::RootOwned`]; tests and `native inspect --development` select
/// [`FileTrust::Development`] explicitly and that choice is recorded in the evidence.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FileTrust {
    /// `SealedReader::public_descriptor`: every ancestor from `/` root-owned and not group/other
    /// writable, walked through directory descriptors; the file `root:root`, mode exactly `0444`,
    /// one link; the directory retained as a [`TrustedDir`] whose identity is re-verified before
    /// every later use.
    RootOwned,
    /// `SealedReader::development_current`: the declared directory and the file owned by this
    /// UID, the file mode exactly `0600`, one link. Never native.
    Development,
}

/// What the read observed, for the evidence.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct FileFacts {
    pub path: PathBuf,
    pub bytes: u64,
    pub trust: &'static str,
    pub digest: Digest,
}

/// A descriptor read through the sealed boundary, with the directory descriptor the native read
/// retained (none under the development policy).
#[derive(Debug)]
pub struct SealedDescriptor {
    pub descriptor: Descriptor,
    pub facts: FileFacts,
    pub dir: Option<TrustedDir>,
}

impl SealedDescriptor {
    /// Re-verify that the registry directory still is the inode the read walked to. Called before
    /// every use of what the read established (attach, drive).
    pub fn verify(&self) -> Result<(), DescriptorError> {
        if let Some(dir) = &self.dir {
            dir.verify_identity()?;
        }
        Ok(())
    }
}

impl Descriptor {
    /// Strict parse from bytes, then [`Descriptor::validate`].
    pub fn parse(bytes: &[u8]) -> Result<Self, DescriptorError> {
        let d: Descriptor = serde_json::from_slice(bytes)?;
        d.validate()?;
        Ok(d)
    }

    /// Read the descriptor through the sealed boundary: the directory is walked from `/` with
    /// `openat(O_NOFOLLOW|O_DIRECTORY)` per component and each opened inode checked, the final
    /// name opened no-follow and checked on its descriptor (regular, one link, owner, group, exact
    /// mode, at most [`MAX_BYTES`]), then parsed strictly and validated. Under
    /// [`FileTrust::RootOwned`] the directory descriptor is retained for identity re-verification.
    pub fn read(path: &Path, trust: FileTrust) -> Result<SealedDescriptor, DescriptorError> {
        let file = |why: String| DescriptorError::File { path: path.to_path_buf(), why };
        let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
            return Err(file("no directory and file name".into()));
        };
        if !path.is_absolute() {
            return Err(file("path is not absolute".into()));
        }
        let (reader, dir) = match trust {
            FileTrust::RootOwned => (
                SealedReader::public_descriptor(parent)?,
                Some(TrustedDir::public_registry(parent)?),
            ),
            FileTrust::Development => (SealedReader::development_current(parent)?, None),
        };
        let bytes = reader.read(Path::new(name), MAX_BYTES as usize)?;
        let d = Self::parse(bytes.expose())?;
        if let Some(dir) = &dir {
            dir.verify_identity()?;
        }
        let facts = FileFacts {
            path: path.to_path_buf(),
            bytes: bytes.len() as u64,
            trust: match reader.profile() {
                SealedProfile::Native => "root-owned",
                SealedProfile::Development => "development",
            },
            digest: Digest::of(bytes.expose()),
        };
        Ok(SealedDescriptor { descriptor: d, facts, dir })
    }

    /// The admission predicate, pure: version; run id; digests; required artifacts at absolute
    /// paths; six distinct nonroot role uids with nonroot gids; edge slots unique in number,
    /// participant and jail uid, none colliding with a role or root; the coordinator uid outside
    /// {0, every service uid, every jail uid}; recipes bounded by `max_vms`, exactly one live and
    /// one replay world, every agent recipe on exactly one slot naming that slot's participant;
    /// caps for every service; every endpoint at an absolute path served by the role the matrix
    /// names with mode 0660; secrets sealed per role; bounded limits.
    pub fn validate(&self) -> Result<(), DescriptorError> {
        if self.version != VERSION {
            return Err(DescriptorError::Version(self.version.clone()));
        }
        if self.run_id.is_empty() ||
            self.run_id.len() > MAX_RUN_ID ||
            !self.run_id.bytes().all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'-'))
        {
            return Err(DescriptorError::RunId);
        }
        self.spec_digest.check()?;
        for name in ["openswarm", "kernel", "firecracker", "jailer", "guest-image"] {
            if !self.artifacts.contains_key(name) {
                return Err(DescriptorError::MissingArtifact(name));
            }
        }
        for (name, a) in &self.artifacts {
            a.sha256.check()?;
            if !a.path.is_absolute() {
                return Err(DescriptorError::ArtifactPath(name.clone()));
            }
        }
        let uids = self.roles.uids()?;
        for role in ServiceRole::ALL {
            if self.roles.get(role).gid == 0 {
                return Err(DescriptorError::RootGid(role));
            }
        }
        let service_uids: BTreeSet<u32> = ServiceRole::ALL.iter().map(|r| uids.uid(*r)).collect();
        let coordinator = uids.uid(ServiceRole::Coordinator);
        let (mut slots, mut participants, mut jails) =
            (BTreeSet::new(), BTreeSet::new(), BTreeSet::new());
        for s in &self.edge_slots {
            let bad = |why| DescriptorError::EdgeSlot { slot: s.slot, why };
            if s.jail_uid == 0 {
                return Err(bad("jail uid is root"));
            }
            if service_uids.contains(&s.jail_uid) {
                return Err(bad("jail uid is a service or coordinator uid"));
            }
            if !jails.insert(s.jail_uid) {
                return Err(bad("jail uid is shared with another slot"));
            }
            if !slots.insert(s.slot) {
                return Err(bad("slot number repeats"));
            }
            if s.participant.is_empty() || !participants.insert(s.participant.as_str()) {
                return Err(bad("participant is empty or repeats"));
            }
            if !s.socket.is_absolute() {
                return Err(bad("socket path is not absolute"));
            }
        }
        if jails.contains(&coordinator) {
            return Err(DescriptorError::CoordinatorIsJailUid(coordinator));
        }
        if !(1..=8).contains(&self.start_parallel) {
            return Err(DescriptorError::Limits("start_parallel must fit the helper's 1..=8 bound"));
        }
        if self.recipes.is_empty() {
            return Err(DescriptorError::Recipes("none registered"));
        }
        if self.recipes.len() > self.limits.max_vms as usize {
            return Err(DescriptorError::Recipes("more recipes than max_vms"));
        }
        let (mut live, mut replay, mut used_slots) = (0, 0, BTreeSet::new());
        for (digest, r) in &self.recipes {
            let bad = |why| DescriptorError::Recipe(digest.as_str().to_owned(), why);
            digest.check()?;
            r.image.check()?;
            if r.cpus == 0 || r.memory_mib == 0 || r.pids == 0 {
                return Err(bad("cpus, memory_mib and pids must be nonzero"));
            }
            if r.participant.is_empty() {
                return Err(bad("participant is empty"));
            }
            if r.warm && r.role != RecipeRole::Agent {
                return Err(bad("only an agent recipe can be warm"));
            }
            match (r.role, r.edge_slot) {
                (RecipeRole::Agent, Some(slot)) => {
                    let Some(s) = self.edge_slots.iter().find(|s| s.slot == slot) else {
                        return Err(bad("edge slot is not registered"));
                    };
                    if s.participant != r.participant {
                        return Err(bad("participant differs from its edge slot's"));
                    }
                    if !used_slots.insert(slot) {
                        return Err(bad("edge slot is used by another recipe"));
                    }
                }
                (RecipeRole::Agent, None) => return Err(bad("agent recipe has no edge slot")),
                (RecipeRole::WorldLive, None) => live += 1,
                (RecipeRole::WorldReplay, None) => replay += 1,
                (_, Some(_)) => return Err(bad("a world recipe has no edge slot")),
            }
        }
        if live != 1 || replay != 1 {
            return Err(DescriptorError::Recipes("exactly one live and one replay world recipe"));
        }
        for s in CHARGED {
            match self.caps.get(s) {
                Some(c)
                    if c.memory_max_mib > 0 &&
                        c.cpu_quota_percent > 0 &&
                        c.tasks_max > 0 &&
                        c.nofile > 0 => {}
                _ => return Err(DescriptorError::Caps(s.into())),
            }
        }
        for (name, who) in ENDPOINTS {
            let Some(e) = self.sockets.get(name) else {
                return Err(DescriptorError::Endpoint(name.into(), "missing"));
            };
            let bad = |why| DescriptorError::Endpoint(name.into(), why);
            if !e.path.is_absolute() {
                return Err(bad("path is not absolute"));
            }
            let expect = match who {
                ServerRole::Helper => 0,
                ServerRole::Service(r) => uids.uid(r),
            };
            if e.server_uid != expect {
                return Err(bad("server uid is not the role the matrix names"));
            }
            if e.mode != "0660" {
                return Err(bad("mode is not 0660"));
            }
            if e.group.is_empty() {
                return Err(bad("group is empty"));
            }
        }
        for (name, e) in &self.sockets {
            if ENDPOINTS.iter().any(|(n, _)| n == name) {
                continue;
            }
            let Some((_, who)) = SERVICE_ENDPOINTS.iter().find(|(n, _)| n == name) else {
                return Err(DescriptorError::Endpoint(
                    name.clone(),
                    "not an endpoint of the matrix",
                ));
            };
            let expect = match who {
                ServerRole::Helper => 0,
                ServerRole::Service(r) => uids.uid(*r),
            };
            if e.server_uid != expect || !e.path.is_absolute() || e.gid == 0 {
                return Err(DescriptorError::Endpoint(
                    name.clone(),
                    "server uid, path or gid is wrong",
                ));
            }
        }
        for role in ["edge", "world", "gateway"] {
            match self.secrets.tag_secret.get(role) {
                Some(p) if p.is_absolute() => {}
                _ => {
                    return Err(DescriptorError::Secrets(
                        "tag secret copy missing for edge, world and gateway",
                    ))
                }
            }
        }
        if self.secrets.tag_secret.len() != 3 {
            return Err(DescriptorError::Secrets(
                "tag secret copies are exactly edge, world and gateway",
            ));
        }
        if !self.secrets.provider_key.is_absolute() {
            return Err(DescriptorError::Secrets("provider key path is not absolute"));
        }
        let l = &self.limits;
        if l.max_vms == 0 || l.max_vms > MAX_VMS {
            return Err(DescriptorError::Limits("max_vms must be 1..=1000"));
        }
        for s in [
            l.control_timeout_s,
            l.start_timeout_s,
            l.ready_timeout_s,
            l.drain_timeout_s,
            l.stop_timeout_s,
        ] {
            if s == 0 || s > MAX_LIMIT_S {
                return Err(DescriptorError::Limits("every timeout must be 1..=86400 s"));
            }
        }
        if !self.receipts_dir.is_absolute() {
            return Err(DescriptorError::ReceiptsDir);
        }
        Ok(())
    }

    /// The registered recipe for `participant` in `role`, if any.
    pub fn recipe_for(&self, role: RecipeRole, participant: &str) -> Option<(&Digest, &Recipe)> {
        self.recipes.iter().find(|(_, r)| r.role == role && r.participant == participant)
    }
}

#[cfg(test)]
pub(crate) mod fixture {
    //! A valid descriptor every test starts from and then breaks one field of.

    use super::*;

    pub const ZERO: &str =
        "sha256:0000000000000000000000000000000000000000000000000000000000000000";

    pub fn digest(n: u8) -> Digest {
        Digest::parse(&format!("sha256:{}", hex::encode([n; 32]))).unwrap()
    }

    pub fn artifact(n: u8, path: &str) -> Artifact {
        Artifact { path: PathBuf::from(path), sha256: digest(n) }
    }

    pub fn endpoint(path: &str, uid: u32, group: &str) -> Endpoint {
        Endpoint {
            path: PathBuf::from(path),
            server_uid: uid,
            group: group.into(),
            gid: 2100,
            mode: "0660".into(),
        }
    }

    /// Roles 2001..=2006, two agents on slots 1 and 2 with jail uids 3001 and 3002.
    pub fn descriptor() -> Descriptor {
        let ids = |uid| Identity { uid, gid: uid };
        let mut artifacts = BTreeMap::new();
        for (i, (name, path)) in [
            ("openswarm", "/usr/libexec/openswarm/openswarm"),
            ("kernel", "/usr/libexec/openswarm/vmlinux"),
            ("firecracker", "/usr/libexec/openswarm/firecracker"),
            ("jailer", "/usr/libexec/openswarm/jailer"),
            ("guest-image", "/usr/libexec/openswarm/guest.img"),
            ("nanocodex", "/opt/openswarm-rust/build/pinned-clients/nanocodex-30b36413"),
        ]
        .into_iter()
        .enumerate()
        {
            artifacts.insert(name.into(), artifact(10 + i as u8, path));
        }
        let mut recipes = BTreeMap::new();
        for n in 1..=2u8 {
            recipes.insert(
                digest(0x40 + n),
                Recipe {
                    role: RecipeRole::Agent,
                    participant: format!("local/agent-{n}"),
                    edge_slot: Some(n as u32),
                    cpus: 1,
                    memory_mib: 512,
                    pids: 256,
                    image: digest(14),
                    warm: false,
                },
            );
        }
        for (n, role) in [(0x50, RecipeRole::WorldLive), (0x51, RecipeRole::WorldReplay)] {
            recipes.insert(
                digest(n),
                Recipe {
                    role,
                    participant: "world".into(),
                    edge_slot: None,
                    cpus: 1,
                    memory_mib: 512,
                    pids: 256,
                    image: digest(14),
                    warm: false,
                },
            );
        }
        let caps = CHARGED
            .iter()
            .map(|s| {
                (
                    s.to_string(),
                    Caps {
                        memory_max_mib: 512,
                        cpu_quota_percent: 100,
                        tasks_max: 256,
                        nofile: 1024,
                    },
                )
            })
            .collect();
        let run = "/run/openswarm/run-1";
        let sockets = BTreeMap::from([
            (
                "lifecycle-control".to_string(),
                endpoint(&format!("{run}/lifecycle/control.sock"), 0, "os-r1-lc"),
            ),
            (
                "lifecycle-stop".to_string(),
                endpoint(&format!("{run}/lifecycle/stop.sock"), 0, "os-r1-ls"),
            ),
            (
                "world-control".to_string(),
                endpoint(&format!("{run}/world/control.sock"), 2003, "os-r1-wc"),
            ),
            (
                "gateway-admin".to_string(),
                endpoint(&format!("{run}/gateway/admin.sock"), 2004, "os-r1-ga"),
            ),
            (
                "witness-verify".to_string(),
                endpoint(&format!("{run}/witness/verify.sock"), 2005, "os-r1-wv"),
            ),
            (
                "observer".to_string(),
                endpoint(&format!("{run}/world/observer.sock"), 2003, "os-r1-ob"),
            ),
        ]);
        Descriptor {
            version: VERSION.into(),
            run_id: "run-1".into(),
            spec_digest: digest(1),
            start_parallel: 1,
            world_manifest: None,
            artifacts,
            roles: Roles {
                coordinator: ids(2001),
                edge: ids(2002),
                world: ids(2003),
                gateway: ids(2004),
                witness: ids(2005),
                observer: ids(2006),
            },
            edge_slots: (1..=2)
                .map(|n| EdgeSlot {
                    slot: n,
                    participant: format!("local/agent-{n}"),
                    jail_uid: 3000 + n,
                    socket: PathBuf::from(format!("{run}/edge/slot-{n}/edge.sock")),
                })
                .collect(),
            recipes,
            caps,
            sockets,
            secrets: SealedSecrets {
                tag_secret: ["edge", "world", "gateway"]
                    .iter()
                    .map(|r| {
                        (
                            r.to_string(),
                            PathBuf::from(format!("/var/lib/openswarm/run-1/secrets/tag.{r}")),
                        )
                    })
                    .collect(),
                provider_key: PathBuf::from("/var/lib/openswarm/run-1/secrets/provider.key"),
            },
            limits: Limits {
                max_vms: 8,
                control_timeout_s: 10,
                start_timeout_s: 180,
                ready_timeout_s: 180,
                drain_timeout_s: 60,
                stop_timeout_s: 60,
            },
            receipts_dir: PathBuf::from("/var/lib/openswarm/run-1/receipts"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{fixture::*, *};

    fn roundtrip(d: &Descriptor) -> Result<Descriptor, DescriptorError> {
        Descriptor::parse(&serde_json::to_vec(d).unwrap())
    }

    #[test]
    fn fixture_is_admitted_and_roundtrips() {
        let d = descriptor();
        assert_eq!(roundtrip(&d).unwrap(), d);
        assert_eq!(d.roles.uids().unwrap().uid(ServiceRole::Witness), 2005);
        assert_eq!(
            d.recipe_for(RecipeRole::WorldReplay, "world").unwrap().1.role,
            RecipeRole::WorldReplay
        );
        assert!(d.recipe_for(RecipeRole::Agent, "local/agent-9").is_none());
    }

    #[test]
    fn strict_json() {
        let d = descriptor();
        let text = serde_json::to_string(&d).unwrap();
        assert!(matches!(
            Descriptor::parse(format!("{text} {{}}").as_bytes()),
            Err(DescriptorError::Json(_))
        ));
        let unknown = text.replacen("\"run_id\"", "\"extra\":1,\"run_id\"", 1);
        assert!(matches!(Descriptor::parse(unknown.as_bytes()), Err(DescriptorError::Json(_))));
        let dup = text.replacen("\"run_id\"", "\"run_id\":\"x\",\"run_id\"", 1);
        assert!(matches!(Descriptor::parse(dup.as_bytes()), Err(DescriptorError::Json(_))));
        let deep = format!("{}{}", "[".repeat(200), "]".repeat(200));
        assert!(matches!(Descriptor::parse(deep.as_bytes()), Err(DescriptorError::Json(_))));
        assert!(matches!(Descriptor::parse(b""), Err(DescriptorError::Json(_))));
    }

    #[test]
    fn version_run_id_and_digests() {
        let mut d = descriptor();
        d.version = "openswarm.deployment.v2".into();
        assert!(matches!(roundtrip(&d), Err(DescriptorError::Version(_))));
        for id in ["", "Run-1", "a".repeat(65).as_str(), "run 1"] {
            let mut d = descriptor();
            d.run_id = id.into();
            assert!(matches!(roundtrip(&d), Err(DescriptorError::RunId)), "{id:?}");
        }
        for bad in ["", "sha256:", "sha256:abc", "md5:00", ZERO.to_uppercase().as_str()] {
            assert!(matches!(Digest::parse(bad), Err(DescriptorError::Digest(_))), "{bad:?}");
        }
        assert_eq!(
            Digest::of(b"").as_str(),
            "sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        let mut d = descriptor();
        d.artifacts.get_mut("kernel").unwrap().sha256 = Digest("sha256:zz".into());
        assert!(matches!(roundtrip(&d), Err(DescriptorError::Digest(_))));
    }

    #[test]
    fn artifacts_are_required_and_absolute() {
        let mut d = descriptor();
        d.artifacts.remove("jailer");
        assert!(matches!(roundtrip(&d), Err(DescriptorError::MissingArtifact("jailer"))));
        let mut d = descriptor();
        d.artifacts.get_mut("openswarm").unwrap().path = "openswarm".into();
        assert!(matches!(roundtrip(&d), Err(DescriptorError::ArtifactPath(n)) if n == "openswarm"));
    }

    #[test]
    fn uid_distinctness() {
        let mut d = descriptor();
        d.roles.coordinator.uid = 0;
        assert!(matches!(
            roundtrip(&d),
            Err(DescriptorError::Roles(AuthError::RoleUsesRoot { .. }))
        ));
        let mut d = descriptor();
        d.roles.coordinator.uid = d.roles.edge.uid;
        assert!(matches!(
            roundtrip(&d),
            Err(DescriptorError::Roles(AuthError::SharedRoleUid { .. }))
        ));
        let mut d = descriptor();
        d.roles.coordinator.uid = 3002;
        assert!(matches!(roundtrip(&d), Err(DescriptorError::EdgeSlot { slot: 2, .. })));
        let mut d = descriptor();
        d.roles.witness.gid = 0;
        assert!(matches!(roundtrip(&d), Err(DescriptorError::RootGid(ServiceRole::Witness))));
        let mut d = descriptor();
        d.edge_slots[0].jail_uid = 0;
        assert!(matches!(roundtrip(&d), Err(DescriptorError::EdgeSlot { slot: 1, .. })));
        let mut d = descriptor();
        d.edge_slots[1].jail_uid = 3001;
        assert!(matches!(roundtrip(&d), Err(DescriptorError::EdgeSlot { slot: 2, .. })));
        let mut d = descriptor();
        d.edge_slots[1].slot = 1;
        assert!(matches!(roundtrip(&d), Err(DescriptorError::EdgeSlot { slot: 1, .. })));
    }

    #[test]
    fn recipes_bind_slots_and_worlds() {
        let mut d = descriptor();
        d.recipes.clear();
        assert!(matches!(roundtrip(&d), Err(DescriptorError::Recipes(_))));
        let mut d = descriptor();
        d.limits.max_vms = 3;
        assert!(matches!(
            roundtrip(&d),
            Err(DescriptorError::Recipes("more recipes than max_vms"))
        ));
        let mut d = descriptor();
        d.recipes.get_mut(&digest(0x41)).unwrap().edge_slot = Some(2);
        assert!(matches!(roundtrip(&d), Err(DescriptorError::Recipe(..))));
        let mut d = descriptor();
        d.recipes.get_mut(&digest(0x41)).unwrap().edge_slot = Some(9);
        assert!(matches!(roundtrip(&d), Err(DescriptorError::Recipe(..))));
        let mut d = descriptor();
        d.recipes.get_mut(&digest(0x41)).unwrap().edge_slot = None;
        assert!(matches!(roundtrip(&d), Err(DescriptorError::Recipe(..))));
        let mut d = descriptor();
        d.recipes.get_mut(&digest(0x50)).unwrap().edge_slot = Some(1);
        assert!(matches!(roundtrip(&d), Err(DescriptorError::Recipe(..))));
        let mut d = descriptor();
        d.recipes.remove(&digest(0x51));
        assert!(matches!(roundtrip(&d), Err(DescriptorError::Recipes(_))));
        let mut d = descriptor();
        d.recipes.get_mut(&digest(0x42)).unwrap().memory_mib = 0;
        assert!(matches!(roundtrip(&d), Err(DescriptorError::Recipe(..))));
    }

    #[test]
    fn caps_endpoints_secrets_limits() {
        let mut d = descriptor();
        d.caps.remove("witness");
        assert!(matches!(roundtrip(&d), Err(DescriptorError::Caps(s)) if s == "witness"));
        let mut d = descriptor();
        d.caps.get_mut("helper").unwrap().tasks_max = 0;
        assert!(matches!(roundtrip(&d), Err(DescriptorError::Caps(_))));
        let mut d = descriptor();
        d.sockets.remove("witness-verify");
        assert!(
            matches!(roundtrip(&d), Err(DescriptorError::Endpoint(n, "missing")) if n == "witness-verify")
        );
        let mut d = descriptor();
        d.sockets.get_mut("lifecycle-control").unwrap().server_uid = 2003;
        assert!(matches!(roundtrip(&d), Err(DescriptorError::Endpoint(..))));
        let mut d = descriptor();
        d.sockets.get_mut("world-control").unwrap().server_uid = 0;
        assert!(matches!(roundtrip(&d), Err(DescriptorError::Endpoint(..))));
        let mut d = descriptor();
        d.sockets.get_mut("world-control").unwrap().mode = "0666".into();
        assert!(matches!(roundtrip(&d), Err(DescriptorError::Endpoint(_, "mode is not 0660"))));
        let mut d = descriptor();
        d.sockets.insert("shell".into(), endpoint("/run/x", 0, "g"));
        assert!(matches!(roundtrip(&d), Err(DescriptorError::Endpoint(..))));
        let mut d = descriptor();
        d.secrets.tag_secret.remove("world");
        assert!(matches!(roundtrip(&d), Err(DescriptorError::Secrets(_))));
        let mut d = descriptor();
        d.secrets.tag_secret.insert("coordinator".into(), "/x".into());
        assert!(matches!(roundtrip(&d), Err(DescriptorError::Secrets(_))));
        let mut d = descriptor();
        d.limits.start_timeout_s = 0;
        assert!(matches!(roundtrip(&d), Err(DescriptorError::Limits(_))));
        let mut d = descriptor();
        d.limits.max_vms = 1001;
        assert!(matches!(roundtrip(&d), Err(DescriptorError::Limits(_))));
        let mut d = descriptor();
        d.receipts_dir = "receipts".into();
        assert!(matches!(roundtrip(&d), Err(DescriptorError::ReceiptsDir)));
    }

    #[test]
    fn sealed_read_refuses_links_modes_sizes_and_the_wrong_policy() {
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
        let dir = std::env::temp_dir().join(format!("osw-desc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = dir.join("deployment.json");
        std::fs::write(&path, serde_json::to_vec(&descriptor()).unwrap()).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let read = Descriptor::read(&path, FileTrust::Development).unwrap();
        assert_eq!(read.descriptor, descriptor());
        assert_eq!(read.facts.trust, "development");
        assert!(read.dir.is_none());
        read.verify().unwrap();
        // relative path
        assert!(matches!(
            Descriptor::read(Path::new("deployment.json"), FileTrust::Development),
            Err(DescriptorError::File { .. })
        ));
        // a symlink is not followed
        let link = dir.join("link.json");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        assert!(matches!(
            Descriptor::read(&link, FileTrust::Development),
            Err(DescriptorError::Sealed(SealedError::Symlink { .. }))
        ));
        // a second hard link
        let hard = dir.join("hard.json");
        std::fs::hard_link(&path, &hard).unwrap();
        assert!(matches!(
            Descriptor::read(&path, FileTrust::Development),
            Err(DescriptorError::Sealed(SealedError::Links { .. }))
        ));
        std::fs::remove_file(&hard).unwrap();
        // not exactly the policy's mode
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(matches!(
            Descriptor::read(&path, FileTrust::Development),
            Err(DescriptorError::Sealed(SealedError::Mode { .. }))
        ));
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        // too large
        let big = dir.join("big.json");
        std::fs::write(&big, vec![b' '; MAX_BYTES as usize + 1]).unwrap();
        std::fs::set_permissions(&big, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(matches!(
            Descriptor::read(&big, FileTrust::Development),
            Err(DescriptorError::Sealed(SealedError::TooLarge { .. }))
        ));
        // the native policy on this user-owned file: refused on ownership or mode, never admitted
        let native = Descriptor::read(&path, FileTrust::RootOwned);
        if std::fs::metadata(&path).unwrap().uid() == 0 {
            assert!(
                matches!(native, Err(DescriptorError::Sealed(SealedError::Mode { .. }))),
                "root-owned 0600 is not 0444"
            );
        } else {
            assert!(matches!(native, Err(DescriptorError::Sealed(_))), "{native:?}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
