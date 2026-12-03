//! Root registration: `openswarm native register --input <registration.toml>` (Linux, uid 0 only,
//! no cloud calls, no child processes). It consumes the operator's registration input, pins every
//! artifact by digest, freezes the helper's root configuration (`openswarm-lifecycle`
//! [`Config`]) and derives every recipe digest with the helper's own [`Config::public`], writes the
//! root-owned deployment descriptor, seals the per-run secrets as `root:<role gid>` 0440 copies
//! without printing or logging them, and renders the fixed systemd units, slices, target and
//! tmpfiles entries from `src/native/units/*.in`. `openswarm native plan` renders the same output
//! under a scratch directory as any user, without secrets or ownership, for review and tests.
//! `openswarm native accounts` prints the users, groups and memberships `src/native/bootstrap.sh`
//! creates first.

use std::{
    collections::{BTreeMap, BTreeSet},
    io::Write as _,
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
};

use openswarm_proto::{
    guest_memory::{
        available_mib, MemoryBudget, DEFAULT_HEADROOM_MIB, DEFAULT_OUTPUT_CAP_KIB, MIN_HEADROOM_MIB,
    },
    spec::SwarmSpec,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use thiserror::Error;

use openswarm_admission::AdmittedPlan;

use super::{
    artifact_workers,
    descriptor::{
        Artifact, Caps, Descriptor, DescriptorError, Digest, EdgeSlot, Endpoint, Identity, Limits,
        Recipe, RecipeRole, Roles, SealedSecrets, CHARGED, ENDPOINTS, SERVICES, VERSION,
    },
    lifecycle::{self, Config, RecipeDigest},
};
use crate::run;

const SERVICE_UNIT: &str = include_str!("../../../../../native/units/service.service.in");
const SERVICE_SLICE: &str = include_str!("../../../../../native/units/service.slice.in");
const RUN_SLICE: &str = include_str!("../../../../../native/units/run.slice.in");
const RUN_TARGET: &str = include_str!("../../../../../native/units/run.target.in");
const TMPFILES: &str = include_str!("../../../../../native/units/tmpfiles.conf.in");
/// Group names are at most 32 characters: `osw-<run>-<xx>` keeps the run id to 24.
const MAX_REGISTERED_RUN_ID: usize = 24;
/// The helper's artifacts: every one must live in the registered artifact directory.
const HELPER_ARTIFACTS: [&str; 5] = ["kernel", "firecracker", "jailer", "guest-image", "ip"];
const REQUIRED_ARTIFACTS: [&str; 6] =
    ["openswarm", "kernel", "firecracker", "jailer", "guest-image", "ip"];
/// The largest helper artifact registration admits (the guest image).
const MAX_ARTIFACT_BYTES: u64 = 8 * 1024 * 1024 * 1024;
/// An optional JSON value carried as JSON text: the registration is TOML, which cannot hold a JSON
/// null.
mod json_text {
    use serde::{de::Error as _, ser::Error as _, Deserialize, Deserializer, Serializer};
    use serde_json::Value;

    pub fn serialize<S: Serializer>(value: &Option<Value>, s: S) -> Result<S::Ok, S::Error> {
        match value {
            Some(v) => s.serialize_some(&serde_json::to_string(v).map_err(S::Error::custom)?),
            None => s.serialize_none(),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Value>, D::Error> {
        Option::<String>::deserialize(d)?
            .map(|text| serde_json::from_str(&text).map_err(D::Error::custom))
            .transpose()
    }
}

/// A guest's lifetime default (swarm-init `settings::LIFETIME_S`, the spec's `episode_timeout_s`
/// default): 24 h.
pub const GUEST_LIFETIME_S: u64 = 24 * 3600;
/// The kit artifact name a world drive had before per-run world drives; kits now refuse it.
pub const WORLD_BUNDLE: &str = "world-bundle";
/// The largest world drive (`openswarm_bundle::drive::MAX_WORLD_DRIVE`; the helper refuses more).
const MAX_WORLD_DRIVE_BYTES: u64 = openswarm_bundle::drive::MAX_WORLD_DRIVE as u64;
/// The registered drive's name inside the run's registry `world/` directory (the helper's
/// `world_dir`), and the descriptor's artifact name for it.
pub const WORLD_DRIVE_FILE: &str = "world.drive";
pub const WORLD_DRIVE_ARTIFACT: &str = "world-drive";

/// `module:Class`: two Python identifiers of at most 48 bytes (the guest's entry rule).
fn is_entry(s: &str) -> bool {
    let ident = |p: &str| {
        let b = p.as_bytes();
        (1..=48).contains(&b.len()) &&
            (b[0].is_ascii_alphabetic() || b[0] == b'_') &&
            b[1..].iter().all(|c| c.is_ascii_alphanumeric() || *c == b'_')
    };
    matches!(s.split_once(':'), Some((m, c)) if ident(m) && ident(c))
}

/// One host account: the user and primary group `bootstrap.sh` creates with these exact ids.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Account {
    pub user: String,
    pub uid: u32,
    pub group: String,
    pub gid: u32,
}

/// The world guests: their own image's launch-manifest digest and VM memory (the helper fixes
/// world memory at 512 MiB and refuses the agent image for a world).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorldInput {
    pub memory_mib: u32,
    /// `sha256` hex of the world image's launch manifest, from its image build.
    pub launches_digest: String,
    /// A custom world (a bundle, e.g. `src/worlds/<family>/world`) instead of a built-in: the
    /// per-run world drive (`src/docs/WORLD_DRIVES.md`) and the identity both world guests verify
    /// on it before they start the program. Absent: the spec names a built-in world.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bundle: Option<WorldBundle>,
    /// Typed API 2 declaration. Registration takes it from the registered drive's document and
    /// refuses a different one here. Kept as JSON text in the TOML registration: TOML has no null,
    /// and a manifest may declare `"default": null` (mapnet's `contentSeed`).
    #[serde(default, skip_serializing_if = "Option::is_none", with = "json_text")]
    pub manifest: Option<Value>,
}

/// A per-run custom world drive (`src/docs/WORLD_DRIVES.md`). Registration reads the drive as
/// data on one descriptor, decodes it strictly, never imports the world, and writes its own copy
/// into the registry; the guest's `swarm-init` refuses a device whose sha256 is not
/// `drive_sha256` before it decodes anything, and only then runs `entry`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorldBundle {
    /// The canonical `bundle.json` digest, 64 lowercase hex (`openswarm_bundle::BundleSha256`).
    pub bundle_sha256: String,
    /// `module:Class`, equal to the document's `manifest.entry`.
    pub entry: String,
    /// The whole drive's sha256, 64 lowercase hex (`openswarm_bundle::DriveSha256`).
    pub drive_sha256: String,
    /// The prepared drive (`kit prepare --world-drive` writes `<out>/world.drive`); absolute.
    pub drive: PathBuf,
}

/// The agent guest caps, the agent image's launch-manifest digest and the SDK/Python pins.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GuestInput {
    pub cpus: u32,
    pub memory_mib: u32,
    pub pids: u32,
    /// `sha256` hex of the guest image's launch manifest (`Fact::Launches`), from the image build.
    pub launches_digest: String,
    /// `sha256` hex of the world SDK in the image, from the image build.
    pub sdk_sha256: String,
    /// `sha256` hex of the guest Python in the image, from the image build.
    pub python_sha256: String,
}

/// Where the registry, state, runtime sockets and units live on the host.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Paths {
    /// The root registry: `<root>/deployments/<run>/` holds the descriptor, recipes and configs.
    pub root: PathBuf,
    /// Per-run state: `<state>/<run>/{secrets,evidence,<service>}`.
    pub state: PathBuf,
    /// Per-run sockets: `<run_root>/<run>/<endpoint>/<endpoint>.sock`.
    pub run_root: PathBuf,
    /// The helper's jail base (short: Unix socket paths inside it are bounded).
    pub jail_base: PathBuf,
    /// Where units are written (`/etc/systemd/system`).
    pub units: PathBuf,
    /// Where the tmpfiles entry is written (`/etc/tmpfiles.d`).
    pub tmpfiles: PathBuf,
    /// Where the session nofile limits are written (`/etc/security/limits.d`).
    pub limits_d: PathBuf,
}

/// The gateway's durable policy, as the spec cannot carry a key path under native.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GatewayInput {
    /// `mock | openai | anthropic | upstream`
    pub mode: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upstream: Option<String>,
    #[serde(default)]
    pub models: Vec<String>,
    /// The operator's key file, copied into the sealed gateway-only path. Never printed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_key_source: Option<PathBuf>,
}

/// The helper's run-wide limits (the lifecycle crate's `Limits`).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HelperLimits {
    pub concurrent_starts: usize,
    pub requests: usize,
    pub facts_per_guest: usize,
    pub fact_bytes_per_guest: usize,
    pub fact_bytes_total: usize,
}

/// The operator's registration input (TOML, strict).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Input {
    pub run_id: String,
    /// The bounded swarm spec this run is pinned to.
    pub spec: PathBuf,
    /// C8's admitted plan for this host and workload (`openswarm_admission::AdmittedPlan` JSON),
    /// computed by root from the worker's facts; the helper refuses a configuration without it.
    pub admission: PathBuf,
    /// Installed absolute paths; `openswarm`, `kernel`, `firecracker`, `jailer`, `guest-image`,
    /// `ip` required (the helper's five share one directory), `lifecycle-helper` and pinned
    /// clients (`nanocodex`) optional.
    pub artifacts: BTreeMap<String, PathBuf>,
    /// `coordinator`, `edge`, `world`, `gateway`, `witness`, `observer`.
    pub roles: BTreeMap<String, Account>,
    pub guest: GuestInput,
    pub world: WorldInput,
    /// C6's finite guest limits every agent recipe carries as settings (`pids`, `nofile`,
    /// `fsize_mib`, `mem_mib`, `cpu_quota`, `work_mib`, `tmp_mib`, `linger_s`, ...).
    #[serde(default)]
    pub agent_limits: BTreeMap<String, String>,
    /// The same for both world recipes (`mem_mib`, `pids`, `cpu_quota`, `work_mib`, `tmp_mib`,
    /// `headroom_mib`, ...).
    #[serde(default)]
    pub world_limits: BTreeMap<String, String>,
    pub caps: BTreeMap<String, Caps>,
    pub limits: Limits,
    pub helper: HelperLimits,
    pub paths: Paths,
    pub gateway: GatewayInput,
    /// C11 warm restore, off unless set. `warm = "agents"` templates the agent recipe (one
    /// template, restored on demand: `pool.max_warm = 0`); C8's plan must charge it
    /// (`agent_templated`). `"worlds"` is refused: the world image has no template mode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warm: Option<WarmScope>,
    /// Development lifecycle campaigns only (product roadmap S8): faults the root helper injects
    /// into named agents. The helper refuses them unless the admission is a development one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub faults: Option<lifecycle::Faults>,
}

/// Which recipes registration templates for warm restore.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WarmScope {
    /// Every agent recipe (they must share one limits digest).
    Agents,
    /// Refused: the world image's init has no template mode.
    Worlds,
}

/// Typed registration refusals.
#[derive(Debug, Error)]
pub enum RegisterError {
    #[error("registration runs on Linux only (this is {0})")]
    Platform(&'static str),
    #[error("registration runs as root only (this is uid {0})")]
    NotRoot(u32),
    #[error("input: {0}")]
    Input(String),
    #[error("run id must be 1..={MAX_REGISTERED_RUN_ID} of [a-z0-9-] for registration")]
    RunId,
    #[error("role {0} is missing from the input")]
    MissingRole(&'static str),
    #[error("artifact {0}: {1}")]
    Artifact(String, String),
    #[error("spec {0}: {1}")]
    Spec(String, String),
    #[error("descriptor: {0}")]
    Descriptor(#[from] DescriptorError),
    #[error("helper configuration: {0}")]
    Helper(String),
    #[error("admission plan {0}: {1}")]
    Admission(PathBuf, String),
    #[error(
        "{what} already exists at {path}: a registered run is immutable; register a new run id"
    )]
    Exists { what: &'static str, path: PathBuf },
    #[error("{0}: {1}")]
    Io(PathBuf, std::io::Error),
    #[error("account {0} is not in /etc/passwd or /etc/group with the registered ids")]
    Account(String),
}

/// The rendered registration: everything root writes, except the secret bytes.
#[derive(Debug)]
pub struct Plan {
    pub descriptor: Descriptor,
    pub input: Input,
    pub spec_bytes: Vec<u8>,
    /// C8's plan, as registered (written beside the descriptor as `admission.json`).
    pub admission: AdmittedPlan,
    /// The helper's root configuration (`helper.json`).
    pub helper: Config,
    /// Unit file name and contents.
    pub units: Vec<(String, String)>,
    /// `openswarm-<run>.conf` for tmpfiles.d.
    pub tmpfiles: String,
    /// `edge.json`, `gateway.json`, `world.json`, `witness.json`.
    pub configs: BTreeMap<&'static str, Value>,
    pub accounts: Accounts,
    pub layout: Layout,
    /// The world drive's bytes, written as `<registry>/world/world.drive` (WORLD_DRIVES.md).
    pub world_drive: Option<Vec<u8>>,
}

/// What `bootstrap.sh` creates before registration: users, groups and memberships.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize)]
pub struct Accounts {
    pub users: Vec<Account>,
    /// Endpoint groups `(name, gid)`; gids follow the highest role gid.
    pub groups: Vec<(String, u32)>,
    /// `(group, user)`
    pub members: Vec<(String, String)>,
}

/// Every endpoint of the run, controller-reachable or not.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct Slot {
    pub endpoint: String,
    pub server: &'static str,
    pub callers: Vec<&'static str>,
    pub group: String,
    pub path: PathBuf,
}

/// Absolute paths of the run, derived from the input once.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct Layout {
    /// The world's shared endpoint directory and the group that may traverse it.
    pub world_dir: PathBuf,
    pub world_dir_group: String,
    pub deployment: PathBuf,
    pub state: PathBuf,
    pub secrets: PathBuf,
    /// The helper's `evidence_dir`; it creates `receipts/` (0750 root:witness) inside.
    pub evidence: PathBuf,
    /// The registry's world drive directory (the helper's `world_dir`), root 0755.
    pub drive_dir: PathBuf,
    pub receipts: PathBuf,
    pub helper_state: PathBuf,
    /// The run's approved projections (LIVE_API N1 to N4): root 0755, every file pre-created and
    /// owned by the one service that writes it, so the set of public files is fixed before the
    /// run starts.
    pub public: PathBuf,
    /// Whether `public/` also gets the gateway's byte copy of `bodies.jsonl` ([`PUBLIC_BODIES`],
    /// [`publishes_bodies`]).
    pub public_bodies: bool,
    /// The collector's output (N5): owned by the collector role, setgid to the provider's read
    /// group.
    pub live: PathBuf,
    /// The collector's archive bundle (ADR-0006): `<state>/archive`, owned by the collector role
    /// like `live/`, setgid to the provider's read group, pre-created by registration because the
    /// collector unit's root is read-only (`ProtectSystem=strict`).
    pub archive: PathBuf,
    /// The provider's socket directory (N5).
    pub provider_dir: PathBuf,
    pub run: PathBuf,
    pub lifecycle: PathBuf,
    pub slots: Vec<Slot>,
}

/// The two live API roles a registration may name beside the six service roles (N5). Both or
/// neither: a registration without them renders no collector or provider unit.
pub const LIVE_ROLES: [&str; 2] = ["collector", "provider"];
/// The highest uid and gid the role table reserves: 2001 to 2006 are the service roles, 2007 and
/// 2008 the live API roles, 2009 a checkpointer (ADR-0004). Per-run endpoint groups start above
/// it, whatever roles a registration names.
pub const RESERVED_IDS_THROUGH: u32 = 2009;

/// The files of `public/`, each with the role that writes it (`None`: root), relative to the
/// directory. `world/` is the world role's own directory, created with the files.
pub const PUBLIC_FILES: [(&str, Option<&str>); 6] = [
    ("lifecycle.jsonl", None),
    ("plan.json", Some("coordinator")),
    ("seal.json", Some("coordinator")),
    ("calls.jsonl", Some("gateway")),
    ("access.jsonl", Some("edge")),
    ("world/actions.jsonl", Some("witness")),
];

/// The gateway's byte copy of its `bodies.jsonl` (LIVE_API §9.2, N4), a public file only for a
/// run that [`publishes_bodies`]: pre-created like [`PUBLIC_FILES`], and writable by the gateway
/// unit beside `calls.jsonl`. Without it the gateway publishes no bodies and the run's `public/`
/// (and so its seal's file table) is exactly as before.
pub const PUBLIC_BODIES: (&str, Option<&str>) = ("bodies.jsonl", Some("gateway"));

/// Whether a native run publishes its call bodies under `public/`: the spec records them
/// (`[gateway] record_bodies = true`) and archives the run (`[archive] enabled = true`), so the
/// collector can build `live/calls/` and the bundle's `calls/` from `public/` as a development run
/// does from its root. Either off, nothing changes.
pub fn publishes_bodies(spec: &SwarmSpec) -> bool {
    spec.gateway.record_bodies == Some(true) && spec.archive.enabled
}

impl Layout {
    fn new(input: &Input, agents: u32, public_bodies: bool) -> Self {
        let run = input.paths.run_root.join(&input.run_id);
        let group = |abbrev: &str| format!("osw-{}-{abbrev}", input.run_id);
        let slot = |endpoint: &str,
                    server: &'static str,
                    callers: Vec<&'static str>,
                    group: String| Slot {
            endpoint: endpoint.into(),
            server,
            callers,
            group,
            path: run.join(endpoint).join(format!("{endpoint}.sock")),
        };
        let world_dir = run.join("world");
        let world_slot =
            |endpoint: &str, name: &str, callers: Vec<&'static str>, group: String| Slot {
                endpoint: endpoint.into(),
                server: "world",
                callers,
                group,
                path: world_dir.join(name),
            };
        let mut slots = vec![
            // C10's NativeAccess: agent.sock, control.sock and observer.sock in one endpoint
            // directory the callers may traverse (group osw-<run>-wd), each socket on its own
            // group
            world_slot("world-agent", "agent.sock", vec!["edge"], group("wa")),
            world_slot("world-control", "control.sock", vec!["coordinator"], group("wc")),
            world_slot("observer", "observer.sock", vec!["observer"], group("ob")),
            slot("gateway-model", "gateway", vec!["edge"], group("gm")),
            // the Witness makes no outbound call: the admin socket admits the coordinator only
            slot("gateway-admin", "gateway", vec!["coordinator"], group("ga")),
            slot("witness-input", "witness", vec!["world"], group("wi")),
            slot("witness-verify", "witness", vec!["coordinator"], group("wv")),
            slot("witness-observe", "witness", vec!["observer"], group("wo")),
            // the replay world's upstream: served by the Witness, connected only by the root relay
            Slot {
                endpoint: "world-replay".into(),
                server: "witness",
                callers: vec![],
                group: input.roles["witness"].group.clone(),
                path: run.join("world-replay").join("world-replay.sock"),
            },
            // the live world's upstream: served by the world service, connected by the root relay
            Slot {
                endpoint: "world-live".into(),
                server: "world",
                callers: vec![],
                group: input.roles["world"].group.clone(),
                path: run.join("world-live").join("world-live.sock"),
            },
        ];
        // the helper creates control.sock and stop.sock itself under one socket directory
        let lifecycle = run.join("lifecycle");
        for (endpoint, name, abbrev) in [
            ("lifecycle-control", lifecycle::CONTROL_SOCKET, "lc"),
            ("lifecycle-stop", lifecycle::STOP_SOCKET, "ls"),
        ] {
            slots.push(Slot {
                endpoint: endpoint.into(),
                server: "helper",
                callers: vec!["coordinator"],
                group: group(abbrev),
                path: lifecycle.join(name),
            });
        }
        for n in 1..=agents {
            // the relay is root: no caller group, the edge's own group owns the directory
            slots.push(Slot {
                endpoint: format!("edge-slot-{n}"),
                server: "edge",
                callers: vec![],
                group: input.roles["edge"].group.clone(),
                path: run.join(format!("edge-slot-{n}")).join(format!("edge-slot-{n}.sock")),
            });
        }
        let deployment = input.paths.root.join("deployments").join(&input.run_id);
        let drive_dir = deployment.join("world");
        let state = input.paths.state.join(&input.run_id);
        let evidence = state.join("evidence");
        Layout {
            drive_dir,
            world_dir,
            world_dir_group: group("wd"),
            deployment,
            secrets: state.join("secrets"),
            receipts: evidence.join("receipts"),
            evidence,
            helper_state: state.join("helper"),
            public: state.join("public"),
            public_bodies,
            live: state.join("live"),
            archive: state.join("archive"),
            provider_dir: state.join("provider"),
            state,
            run,
            lifecycle,
            slots,
        }
    }

    fn slot(&self, endpoint: &str) -> &Slot {
        self.slots.iter().find(|s| s.endpoint == endpoint).expect("every endpoint is laid out")
    }
}

/// Parse the operator's TOML strictly.
pub fn parse_input(text: &str) -> Result<Input, RegisterError> {
    let input: Input = toml::from_str(text).map_err(|e| RegisterError::Input(e.to_string()))?;
    if input.run_id.is_empty() ||
        input.run_id.len() > MAX_REGISTERED_RUN_ID ||
        !input.run_id.bytes().all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'-'))
    {
        return Err(RegisterError::RunId);
    }
    for role in ["coordinator", "edge", "world", "gateway", "witness", "observer"] {
        if !input.roles.contains_key(role) {
            return Err(RegisterError::MissingRole(role));
        }
    }
    let live: Vec<&str> =
        LIVE_ROLES.iter().copied().filter(|r| input.roles.contains_key(*r)).collect();
    if !live.is_empty() {
        for role in LIVE_ROLES {
            if !input.roles.contains_key(role) {
                return Err(RegisterError::Input(format!(
                    "roles.{role} is missing: the collector and provider roles come together"
                )));
            }
            if !input.caps.contains_key(role) {
                return Err(RegisterError::Input(format!("caps.{role} is missing")));
            }
        }
    }
    for a in REQUIRED_ARTIFACTS {
        if !input.artifacts.contains_key(a) {
            return Err(RegisterError::Artifact(a.into(), "missing".into()));
        }
    }
    for (name, p) in &input.artifacts {
        if !p.is_absolute() {
            return Err(RegisterError::Artifact(name.clone(), "path is not absolute".into()));
        }
    }
    let dirs: std::collections::BTreeSet<_> =
        HELPER_ARTIFACTS.iter().filter_map(|a| input.artifacts[*a].parent()).collect();
    if dirs.len() != 1 {
        return Err(RegisterError::Artifact(
            "kernel/firecracker/jailer/guest-image/ip".into(),
            "must share one artifact directory".into(),
        ));
    }
    // kits carry no world (WORLD_DRIVES.md): the drive is a per-run input beside the artifacts
    if input.artifacts.contains_key(WORLD_BUNDLE) {
        return Err(RegisterError::Artifact(
            WORLD_BUNDLE.into(),
            "kits carry no world: pass the run's drive as world.bundle.drive".into(),
        ));
    }
    if let Some(b) = &input.world.bundle {
        for (name, v) in [("bundle_sha256", &b.bundle_sha256), ("drive_sha256", &b.drive_sha256)] {
            if v.len() != 64 || !v.bytes().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f')) {
                return Err(RegisterError::Input(format!(
                    "world.bundle.{name} must be 64 lowercase hex"
                )));
            }
        }
        if !is_entry(&b.entry) {
            return Err(RegisterError::Input("world.bundle.entry must be module:Class".into()));
        }
        if !b.drive.is_absolute() {
            return Err(RegisterError::Artifact(
                WORLD_DRIVE_ARTIFACT.into(),
                "world.bundle.drive must be an absolute path".into(),
            ));
        }
    }
    for (name, v) in [
        ("launches_digest", &input.guest.launches_digest),
        ("sdk_sha256", &input.guest.sdk_sha256),
        ("python_sha256", &input.guest.python_sha256),
        ("world.launches_digest", &input.world.launches_digest),
    ] {
        if v.len() != 64 || !v.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
            return Err(RegisterError::Input(format!("guest.{name} must be 64 lowercase hex")));
        }
    }
    if !input.admission.is_absolute() {
        return Err(RegisterError::Input("admission must be an absolute path".into()));
    }
    for p in [
        &input.paths.root,
        &input.paths.state,
        &input.paths.run_root,
        &input.paths.jail_base,
        &input.paths.units,
        &input.paths.tmpfiles,
        &input.paths.limits_d,
    ] {
        if !p.is_absolute() {
            return Err(RegisterError::Input("every path must be absolute".into()));
        }
    }
    Ok(input)
}

/// Digest every artifact. Under `sealed`, each must be a root-owned regular file with link count
/// one that nobody else can write (the helper's admission rule); otherwise it is only hashed.
pub fn hash_artifacts(
    input: &Input,
    sealed: bool,
) -> Result<BTreeMap<String, Digest>, RegisterError> {
    let artifacts: Vec<_> = input.artifacts.iter().collect();
    let results = artifact_workers::ordered(&artifacts, |&(name, path)| {
        let bad = |why: String| RegisterError::Artifact(name.clone(), why);
        let m = std::fs::symlink_metadata(path).map_err(|e| bad(e.to_string()))?;
        if !m.is_file() {
            return Err(bad("not a regular file (symlinks are refused)".into()));
        }
        if m.len() > MAX_ARTIFACT_BYTES {
            return Err(bad("larger than the registered bound".into()));
        }
        if sealed {
            if m.uid() != 0 {
                return Err(bad(format!("owned by uid {}, not root", m.uid())));
            }
            if m.nlink() != 1 {
                return Err(bad(format!("link count {}", m.nlink())));
            }
            if m.mode() & 0o022 != 0 {
                return Err(bad("writable by group or others".into()));
            }
        }
        let d = openswarm_record::digest::file(path).map_err(|e| bad(format!("{e:#}")))?;
        Ok((name.clone(), Digest::parse(&d).map_err(|e| bad(e.to_string()))?))
    });
    let mut out = BTreeMap::new();
    for result in results {
        let (name, digest) = result?;
        out.insert(name, digest);
    }
    Ok(out)
}

/// Read a world drive once, on one descriptor: opened `O_NOFOLLOW`, `fstat`ed (a regular file of
/// at most `MAX_WORLD_DRIVE` bytes; under `sealed`, root-owned, link count one, not group- or
/// world-writable) and read from that same descriptor.
pub fn read_world_drive(path: &Path, sealed: bool) -> Result<Vec<u8>, RegisterError> {
    use std::io::Read;
    let bad = |why: String| RegisterError::Artifact(WORLD_DRIVE_ARTIFACT.into(), why);
    let f = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
        .map_err(|e| bad(format!("{}: {e}", path.display())))?;
    let m = f.metadata().map_err(|e| bad(e.to_string()))?;
    if !m.is_file() {
        return Err(bad("not a regular file".into()));
    }
    if m.len() > MAX_WORLD_DRIVE_BYTES {
        return Err(bad(format!("world drive: larger than {MAX_WORLD_DRIVE_BYTES} bytes")));
    }
    if sealed {
        if m.uid() != 0 {
            return Err(bad(format!("owned by uid {}, not root", m.uid())));
        }
        if m.nlink() != 1 {
            return Err(bad(format!("link count {}", m.nlink())));
        }
        if m.mode() & 0o022 != 0 {
            return Err(bad("writable by group or others".into()));
        }
    }
    let mut bytes = Vec::new();
    f.take(MAX_WORLD_DRIVE_BYTES + 1).read_to_end(&mut bytes).map_err(|e| bad(e.to_string()))?;
    if bytes.len() as u64 > MAX_WORLD_DRIVE_BYTES {
        return Err(bad(format!("world drive: larger than {MAX_WORLD_DRIVE_BYTES} bytes")));
    }
    Ok(bytes)
}

/// Bind a drive's bytes to the registration's declared identity: the whole-drive sha256, the
/// strict decode, the document digest and entry, and an API 2 typed manifest. Returns that
/// manifest, the only one the run is resolved against.
pub fn bind_world_drive(b: &WorldBundle, bytes: &[u8]) -> Result<Value, RegisterError> {
    use openswarm_bundle::drive;
    let bad = |why: String| RegisterError::Artifact(WORLD_DRIVE_ARTIFACT.into(), why);
    let actual = drive::sha256(bytes);
    if actual != b.drive_sha256 {
        return Err(bad(format!(
            "world drive: sha256 {actual} is not the prepared {}",
            b.drive_sha256
        )));
    }
    let d = drive::decode(bytes).map_err(|e| bad(e.to_string()))?;
    if d.bundle_sha256().as_str() != b.bundle_sha256 || d.bundle.entry() != b.entry {
        return Err(bad("world drive: its document is not world.bundle's digest and entry".into()));
    }
    let manifest = d.bundle.manifest().clone();
    if manifest.get("api").and_then(Value::as_u64) != Some(2) {
        return Err(bad("world drive: an api 2 typed manifest is required".into()));
    }
    Ok(manifest)
}

fn helper_artifact(
    input: &Input,
    digests: &BTreeMap<String, Digest>,
    name: &str,
) -> lifecycle::Artifact {
    let path = &input.artifacts[name];
    lifecycle::Artifact {
        file: path.file_name().and_then(|n| n.to_str()).unwrap_or_default().to_owned(),
        sha256: lifecycle::unprefixed(&digests[name]),
        max_bytes: MAX_ARTIFACT_BYTES,
    }
}

/// Read C8's admitted plan strictly (bounded, a regular file, no symlink).
pub fn load_admission(path: &Path) -> Result<AdmittedPlan, RegisterError> {
    let bad = |why: String| RegisterError::Admission(path.to_path_buf(), why);
    let m = std::fs::symlink_metadata(path).map_err(|e| bad(e.to_string()))?;
    if !m.is_file() || m.len() > 1 << 20 {
        return Err(bad("not a regular file within 1 MiB".into()));
    }
    let bytes = std::fs::read(path).map_err(|e| bad(e.to_string()))?;
    serde_json::from_slice(&bytes).map_err(|e| bad(e.to_string()))
}

/// Resolve native settings against a root-registered declaration, never a host source import.
/// New custom launches require a typed declaration; historical descriptors remain readable.
pub fn resolve_native(
    spec: &SwarmSpec,
    manifest: Option<&Value>,
) -> anyhow::Result<crate::resolved::ResolvedPlan> {
    match manifest {
        Some(manifest) => {
            crate::resolved::resolve_with_schema(spec, crate::resolved::Profile::Native, manifest)
        }
        None => {
            anyhow::ensure!(
                openswarm_record::world::BUILTIN.contains(&spec.world.name.as_str()),
                "custom world needs its typed manifest: pass its world drive (--world-drive, `openswarm world drive`)"
            );
            crate::resolved::resolve(spec, Path::new("."), crate::resolved::Profile::Native)
        }
    }
}

/// Verify a resolved workload fits the kit's registered resource and concurrency profile.
/// Pure and shared by metadata-only admission, preparation and registration.
pub fn check_profile(spec: &SwarmSpec, input: &Input) -> anyhow::Result<()> {
    anyhow::ensure!(
        spec.sandbox.cpus <= input.guest.cpus && spec.sandbox.memory_mib <= input.guest.memory_mib,
        "spec VM resources exceed the kit profile"
    );
    anyhow::ensure!(
        spec.agents.count + 2 <= input.limits.max_vms,
        "experiment needs {} VMs including live/replay worlds; kit permits {}",
        spec.agents.count + 2,
        input.limits.max_vms
    );
    anyhow::ensure!(
        spec.sandbox.start_parallel as usize <= input.helper.concurrent_starts,
        "sandbox.start_parallel={} exceeds kit helper.concurrent_starts={}",
        spec.sandbox.start_parallel,
        input.helper.concurrent_starts
    );
    anyhow::ensure!(
        spec.limits.pids.is_none_or(|p| input.agent_limits.get("pids") == Some(&p.to_string())),
        "limits.pids differs from the kit's pinned agent limit"
    );
    let value = |key: &str, default: Option<u64>| -> anyhow::Result<u64> {
        let value = match input.agent_limits.get(key) {
            Some(value) => value
                .parse::<u64>()
                .map_err(|_| anyhow::anyhow!("kit agent_limits.{key} must be a finite integer"))?,
            None => default.ok_or_else(|| anyhow::anyhow!("kit agent_limits.{key} is required"))?,
        };
        anyhow::ensure!(
            (1..=1 << 20).contains(&value),
            "kit agent_limits.{key} must be within 1..=1048576"
        );
        Ok(value)
    };
    let headroom = value("headroom_mib", Some(DEFAULT_HEADROOM_MIB))?;
    anyhow::ensure!(headroom >= MIN_HEADROOM_MIB, "kit agent headroom is below the guest minimum");
    let required = MemoryBudget {
        mem_mib: value("mem_mib", None)?,
        work_mib: value("work_mib", None)?,
        tmp_mib: value("tmp_mib", None)?,
        episodes: spec.agents.episodes,
        output_cap_kib: value("output_cap_kib", Some(DEFAULT_OUTPUT_CAP_KIB))?,
        headroom_mib: headroom,
        bundle_mib: 0,
    }
    .required_mib();
    let available = available_mib(u64::from(spec.sandbox.memory_mib));
    anyhow::ensure!(required <= available,
        "agents.episodes={} needs {required} MiB with the kit guest limits; only {available} MiB remains after the kernel reserve; use fewer episodes or a reviewed larger kit",
        spec.agents.episodes);
    for agent in run::plan(spec)? {
        let mut settings = agent.settings;
        for (key, value) in &input.agent_limits {
            settings.entry(key.clone()).or_insert_with(|| value.clone());
        }
        if input.warm == Some(WarmScope::Agents) {
            merge_warm_settings(&mut settings)?;
        }
        // boot_args only reads agent/settings. These inert paths and image fields must never
        // reach a provider: this checks the exact percent-encoded kernel line before any output.
        let sandbox = openswarm_sandbox::AgentSandbox {
            run: input.run_id.clone(),
            agent: agent.id,
            edge: openswarm_sandbox::EdgeAddr::Unix(PathBuf::new()),
            facts: PathBuf::new(),
            cpus: input.guest.cpus,
            memory_mib: input.guest.memory_mib,
            settings,
            image: openswarm_sandbox::PreparedImage {
                reference: String::new(),
                digest: String::new(),
                digest_of: "rootfs",
                index_digest: None,
                runtime: String::new(),
            },
        };
        openswarm_sandbox::firecracker::boot_args(&sandbox)?;
        if input.warm == Some(WarmScope::Agents) {
            openswarm_sandbox::firecracker::template_boot_args(&sandbox)?;
        }
    }
    Ok(())
}

/// The pure plan: the helper configuration, descriptor, units, tmpfiles, configs and accounts
/// from the input, the spec bytes, the artifact digests and C8's admitted plan. Nothing is
/// written and no secret exists yet.
#[cfg(test)]
pub fn plan(
    input: Input,
    spec_bytes: Vec<u8>,
    digests: BTreeMap<String, Digest>,
    admission: AdmittedPlan,
) -> Result<Plan, RegisterError> {
    let drive = match &input.world.bundle {
        Some(b) => Some(read_world_drive(&b.drive, false)?),
        None => None,
    };
    plan_with_drive(input, spec_bytes, digests, admission, drive)
}

/// `plan` (the test-only pure plan) with the world drive's bytes already read (sealed by root
/// registration, or held by `kit prepare`): they are what the registry's copy is written from.
pub fn plan_with_drive(
    mut input: Input,
    spec_bytes: Vec<u8>,
    digests: BTreeMap<String, Digest>,
    admission: AdmittedPlan,
    drive: Option<Vec<u8>>,
) -> Result<Plan, RegisterError> {
    let spec_path = input.spec.display().to_string();
    // the world's typed manifest comes only from the registered drive (WORLD_DRIVES.md)
    match (&input.world.bundle, &drive) {
        (Some(b), Some(bytes)) => {
            let manifest = bind_world_drive(b, bytes)?;
            if input.world.manifest.as_ref().is_some_and(|m| *m != manifest) {
                return Err(RegisterError::Input(
                    "world manifest differs from the registered drive".into(),
                ));
            }
            input.world.manifest = Some(manifest);
        }
        (None, None) => {
            if input.world.manifest.is_some() {
                return Err(RegisterError::Input(
                    "a world manifest needs the world drive it came from".into(),
                ));
            }
        }
        _ => {
            return Err(RegisterError::Input("world.bundle and its drive bytes go together".into()))
        }
    }
    let text = std::str::from_utf8(&spec_bytes)
        .map_err(|e| RegisterError::Spec(spec_path.clone(), e.to_string()))?;
    let spec = SwarmSpec::from_toml(text).map_err(|e| RegisterError::Spec(spec_path.clone(), e))?;
    if spec.sandbox.kind != "firecracker" {
        return Err(RegisterError::Spec(
            spec_path.clone(),
            format!("sandbox.kind = {:?}: native registers firecracker only", spec.sandbox.kind),
        ));
    }
    if spec.gateway.key_file.is_some() {
        return Err(RegisterError::Spec(
            spec_path.clone(),
            "gateway.key_file is refused: the provider key is sealed by registration".into(),
        ));
    }
    let resolved = resolve_native(&spec, input.world.manifest.as_ref())
        .map_err(|e| RegisterError::Spec(spec_path.clone(), format!("{e:#}")))?;
    let spec = resolved.spec;
    let plans = resolved.agents;
    // The experiment spec is the single gateway-settings authority; registration supplies only
    // the host-owned provider-key reference and role identities.
    input.gateway.mode = spec.gateway.mode.clone().expect("native resolution supplies mode");
    input.gateway.models = spec.gateway.models.clone();
    input.gateway.upstream = spec.gateway.upstream.clone();
    let bad = |message: String| RegisterError::Spec(spec_path.clone(), message);
    check_profile(&spec, &input).map_err(|e| match e.downcast::<RegisterError>() {
        Ok(error) => error,
        Err(error) => bad(format!("{error:#}")),
    })?;
    match (&input.world.bundle, &input.world.manifest) {
        (Some(bundle), Some(manifest))
            if manifest.get("entry").and_then(Value::as_str) == Some(bundle.entry.as_str()) => {}
        (None, None) => {}
        _ => return Err(bad("world manifest must match the registered drive's entry".into())),
    }
    let layout = Layout::new(&input, spec.agents.count, publishes_bodies(&spec));
    let id = |role: &str| {
        let a = &input.roles[role];
        Identity { uid: a.uid, gid: a.gid }
    };
    let roles = Roles {
        coordinator: id("coordinator"),
        edge: id("edge"),
        world: id("world"),
        gateway: id("gateway"),
        witness: id("witness"),
        observer: id("observer"),
    };
    let artifacts: BTreeMap<String, Artifact> = input
        .artifacts
        .iter()
        .map(|(name, path)| {
            let sha256 = digests
                .get(name)
                .cloned()
                .ok_or_else(|| RegisterError::Artifact(name.clone(), "no digest".into()))?;
            Ok((name.clone(), Artifact { path: path.clone(), sha256 }))
        })
        .collect::<Result<_, RegisterError>>()?;
    let launches = lifecycle::unprefixed(
        &Digest::parse(&format!("sha256:{}", input.guest.launches_digest))
            .map_err(RegisterError::Descriptor)?,
    );
    let world_launches = lifecycle::unprefixed(
        &Digest::parse(&format!("sha256:{}", input.world.launches_digest))
            .map_err(RegisterError::Descriptor)?,
    );
    let edge_slots: Vec<EdgeSlot> = plans
        .iter()
        .enumerate()
        .map(|(i, p)| EdgeSlot {
            slot: i as u32 + 1,
            participant: p.id.clone(),
            // the helper allocates jail uids from the sandbox's UID_BASE; the registered
            // expectation
            jail_uid: openswarm_sandbox::firecracker::UID_BASE + i as u32,
            socket: layout.slot(&format!("edge-slot-{}", i + 1)).path.clone(),
        })
        .collect();
    // the helper's root configuration: every recipe, agents and both worlds, under C8's admitted
    // plan; its digest binds every recipe digest, so the descriptor's keys come from the helper's
    // own formula (`Config::public`)
    // the registered drive, staged by the helper from the registry's `world/` directory only
    let drive_artifact = match &input.world.bundle {
        Some(b) => Some(lifecycle::Artifact {
            file: WORLD_DRIVE_FILE.into(),
            sha256: lifecycle::unprefixed(
                &Digest::parse(&format!("sha256:{}", b.drive_sha256))
                    .map_err(RegisterError::Descriptor)?,
            ),
            max_bytes: MAX_WORLD_DRIVE_BYTES,
        }),
        None => None,
    };
    let recipe_for = |participant: &str,
                      role: lifecycle::Role,
                      settings: BTreeMap<String, String>,
                      upstream: lifecycle::SocketSlot| {
        let world = role != lifecycle::Role::Agent;
        let mut settings = settings;
        for (k, v) in if world { &input.world_limits } else { &input.agent_limits } {
            settings.entry(k.clone()).or_insert_with(|| v.clone());
        }
        lifecycle::Recipe {
            participant: participant.to_owned(),
            role,
            cpus: input.guest.cpus,
            memory_mib: if world { input.world.memory_mib } else { input.guest.memory_mib },
            settings,
            rootfs: helper_artifact(
                &input,
                &digests,
                if world { "world-image" } else { "guest-image" },
            ),
            // a built-in world carries no bundle drive (settings.world names it); a custom world
            // carries the registered drive on both world recipes, never on an agent's
            bundle: if world { drive_artifact.clone() } else { None },
            upstream_port: if world {
                openswarm_proto::VSOCK_WORLD_PORT
            } else {
                openswarm_proto::VSOCK_EDGE_PORT
            },
            single_connection: world,
            launches_digest: if world { world_launches.clone() } else { launches.clone() },
            upstream,
        }
    };
    let edge_upstream = |slot: usize| lifecycle::SocketSlot {
        path: edge_slots[slot].socket.clone(),
        uid: roles.edge.uid,
    };
    let world_upstream =
        |name: &str, uid: u32| lifecycle::SocketSlot { path: layout.slot(name).path.clone(), uid };
    let world_settings = |role: &str| {
        let mut s = BTreeMap::from([
            ("role".to_string(), role.to_string()),
            // the world guest's lifetime (wall and CPU seconds), explicit and very generous: the
            // host's close ends the game; a 900 s boot-anchored default killed a
            // 50-agent world mid-game (ROADMAP: dead-man switch)
            ("episode_timeout_s".to_string(), GUEST_LIFETIME_S.to_string()),
            ("python_sha256".to_string(), input.guest.python_sha256.clone()),
            ("sdk_sha256".to_string(), input.guest.sdk_sha256.clone()),
        ]);
        match &input.world.bundle {
            Some(b) => {
                s.insert("bundle_sha256".to_string(), b.bundle_sha256.clone());
                s.insert("drive_sha256".to_string(), b.drive_sha256.clone());
                s.insert("entry".to_string(), b.entry.clone());
                // the unpacked document's tmpfs (at most 512 KiB): swarm-init charges it to the
                // 512 MiB world guest's budget, where its 64 MiB default does not fit
                s.insert("bundle_mib".to_string(), "1".to_string());
            }
            None => {
                s.insert("world".to_string(), spec.world.name.clone());
            }
        }
        s
    };
    let mut helper_recipes: Vec<lifecycle::Recipe> = plans
        .iter()
        .enumerate()
        .map(|(i, p)| {
            recipe_for(&p.id, lifecycle::Role::Agent, p.settings.clone(), edge_upstream(i))
        })
        .collect();
    // the live world relays to the world service; the replay world to the Witness (its uid)
    helper_recipes.push(recipe_for(
        "world",
        lifecycle::Role::LiveWorld,
        world_settings("world"),
        world_upstream("world-live", roles.world.uid),
    ));
    helper_recipes.push(recipe_for(
        "world-replay",
        lifecycle::Role::ReplayWorld,
        world_settings("world-replay"),
        world_upstream("world-replay", roles.witness.uid),
    ));
    let accounts = accounts(&input, &layout);
    let gid_of = |group: &str| -> u32 {
        accounts
            .groups
            .iter()
            .find(|(g, _)| g == group)
            .map(|(_, gid)| *gid)
            .or_else(|| input.roles.values().find(|a| a.group == group).map(|a| a.gid))
            .expect("every endpoint group is an account")
    };
    let helper_group = &layout.slot("lifecycle-control").group;
    let helper = Config {
        protocol: lifecycle::CONFIG_PROTOCOL.into(),
        run: input.run_id.clone(),
        coordinator_uid: roles.coordinator.uid,
        endpoint_gid: gid_of(helper_group),
        service_uids: vec![roles.edge.uid, roles.world.uid, roles.gateway.uid, roles.witness.uid],
        witness_uid: roles.witness.uid,
        witness_gid: roles.witness.gid,
        socket_dir: layout.lifecycle.clone(),
        state_dir: layout.helper_state.clone(),
        evidence_dir: layout.evidence.clone(),
        public: Some(layout.public.join("lifecycle.jsonl")),
        artifact_dir: input.artifacts["kernel"].parent().expect("checked").to_path_buf(),
        world_dir: input.world.bundle.as_ref().map(|_| layout.drive_dir.clone()),
        jail_base: input.paths.jail_base.join(&input.run_id),
        firecracker: helper_artifact(&input, &digests, "firecracker"),
        jailer: helper_artifact(&input, &digests, "jailer"),
        kernel: helper_artifact(&input, &digests, "kernel"),
        ip: helper_artifact(&input, &digests, "ip"),
        limits: lifecycle::Limits {
            guests: input.limits.max_vms as usize,
            concurrent_starts: input.helper.concurrent_starts,
            requests: input.helper.requests,
            facts_per_guest: input.helper.facts_per_guest,
            fact_bytes_per_guest: input.helper.fact_bytes_per_guest,
            fact_bytes_total: input.helper.fact_bytes_total,
        },
        templates: None,
        faults: input.faults.clone(),
        recipes: helper_recipes,
        admission: Some(admission.clone()),
    };
    let helper = warm_templates(&input, helper)?;
    helper.validate().map_err(|e| RegisterError::Helper(format!("{e:#}")))?;
    let mut recipes = BTreeMap::new();
    for (i, r) in helper.recipes.iter().enumerate() {
        let public = helper.public(r).map_err(|e| RegisterError::Helper(format!("{e:#}")))?;
        let role = match r.role {
            lifecycle::Role::Agent => RecipeRole::Agent,
            lifecycle::Role::LiveWorld => RecipeRole::WorldLive,
            lifecycle::Role::ReplayWorld => RecipeRole::WorldReplay,
            lifecycle::Role::Template => {
                return Err(RegisterError::Helper("a client recipe cannot be a template".into()));
            }
        };
        recipes.insert(
            lifecycle::prefixed(&public.recipe),
            Recipe {
                role,
                participant: r.participant.clone(),
                edge_slot: (role == RecipeRole::Agent).then_some(i as u32 + 1),
                cpus: r.cpus,
                memory_mib: r.memory_mib,
                pids: input.guest.pids,
                image: lifecycle::prefixed(&r.rootfs.sha256),
                warm: helper.templates.is_some() && role == RecipeRole::Agent,
            },
        );
    }
    let sockets: BTreeMap<String, Endpoint> = ENDPOINTS
        .iter()
        .chain(super::descriptor::SERVICE_ENDPOINTS.iter())
        .map(|(name, _)| {
            let s = layout.slot(name);
            let server_uid = match s.server {
                "helper" => 0,
                r => input.roles[r].uid,
            };
            (
                name.to_string(),
                Endpoint {
                    path: s.path.clone(),
                    server_uid,
                    group: if s.server == "helper" {
                        helper_group.clone()
                    } else {
                        s.group.clone()
                    },
                    gid: if s.server == "helper" { helper.endpoint_gid } else { gid_of(&s.group) },
                    mode: if s.callers.is_empty() { "0600" } else { "0660" }.into(),
                },
            )
        })
        .collect();
    let secrets = SealedSecrets {
        tag_secret: ["edge", "world", "gateway"]
            .iter()
            .map(|r| (r.to_string(), layout.secrets.join(format!("tag.{r}"))))
            .collect(),
        provider_key: layout.secrets.join("provider.key"),
    };
    let mut artifacts = artifacts;
    if let Some(b) = &input.world.bundle {
        artifacts.insert(
            WORLD_DRIVE_ARTIFACT.into(),
            Artifact {
                path: layout.drive_dir.join(WORLD_DRIVE_FILE),
                sha256: Digest::parse(&format!("sha256:{}", b.drive_sha256))
                    .map_err(RegisterError::Descriptor)?,
            },
        );
    }
    let descriptor = Descriptor {
        version: VERSION.into(),
        run_id: input.run_id.clone(),
        spec_digest: Digest::of(&spec_bytes),
        start_parallel: spec.sandbox.start_parallel,
        world_manifest: input.world.manifest.clone(),
        artifacts,
        roles,
        edge_slots,
        recipes,
        caps: input.caps.clone(),
        sockets,
        secrets,
        limits: input.limits,
        receipts_dir: layout.receipts.clone(),
    };
    descriptor.validate()?;
    let configs = configs(&input, &spec, &plans, &descriptor, &layout, &helper)?;
    let units = units(&input, &descriptor, &layout, &accounts);
    let tmpfiles = tmpfiles(&input, &layout);
    Ok(Plan {
        descriptor,
        input,
        spec_bytes,
        admission,
        helper,
        units,
        tmpfiles,
        configs,
        accounts,
        layout,
        world_drive: drive,
    })
}

/// Apply the same pool settings during pure preflight and final recipe construction.
fn merge_warm_settings(settings: &mut BTreeMap<String, String>) -> Result<(), RegisterError> {
    use openswarm_lifecycle::templates::{PoolPolicy, SETTING_BIND_RETRY_MS, SETTING_BIND_WAIT_S};
    let pool = PoolPolicy::default();
    for (key, value) in [
        (SETTING_BIND_WAIT_S, pool.bind_wait_s.to_string()),
        (SETTING_BIND_RETRY_MS, pool.bind_retry_ms.to_string()),
    ] {
        match settings.get(key) {
            Some(v) if *v != value => {
                return Err(RegisterError::Helper(format!(
                    "agent setting {key} = {v} differs from the warm pool's {value}"
                )));
            }
            _ => {
                settings.insert(key.to_owned(), value);
            }
        }
    }
    Ok(())
}

/// C11 (RUST_SNAPSHOTS.md §3): with `warm = "agents"`, list the one agent template in the
/// helper configuration. Each agent recipe carries the pool's `bind_wait_s`/`bind_retry_ms` (a
/// conflicting `agent_limits` value is refused), the pool restores on demand only, and the template
/// is bound to the registered guest image, kernel, firecracker and jailer digests. The helper's own
/// `validate` then refuses an admission plan that does not charge it. Unset: `config` unchanged.
fn warm_templates(input: &Input, mut config: Config) -> Result<Config, RegisterError> {
    use openswarm_lifecycle::templates::{
        recipe_limits_digest, PoolPolicy, TemplateEntry, TemplatesConfig,
    };
    let bad = |why: String| RegisterError::Helper(why);
    match input.warm {
        None => return Ok(config),
        Some(WarmScope::Worlds) => {
            return Err(bad("warm = \"worlds\": the world image has no template mode".into()));
        }
        Some(WarmScope::Agents) => {}
    }
    // on-demand restore only: a parked pool is not admitted (Config::validate refuses it too)
    let pool = PoolPolicy { max_warm: 0, ..PoolPolicy::default() };
    let mut digests = BTreeSet::new();
    for recipe in config.recipes.iter_mut().filter(|r| r.role == lifecycle::Role::Agent) {
        merge_warm_settings(&mut recipe.settings)?;
        let value = serde_json::to_value(&*recipe).map_err(|e| bad(e.to_string()))?;
        digests.insert(recipe_limits_digest(&value).map_err(|e| bad(e.to_string()))?);
    }
    let digest = match digests.len() {
        1 => digests.pop_first().expect("one"),
        n => {
            return Err(bad(format!(
                "warm needs every agent recipe to share one limits digest (one charged template); \
                 found {n}"
            )));
        }
    };
    let image = config
        .recipes
        .iter()
        .find(|r| r.role == lifecycle::Role::Agent)
        .map(|r| r.rootfs.sha256.as_str().to_owned())
        .expect("an agent recipe");
    config.templates = Some(TemplatesConfig {
        templates: vec![TemplateEntry {
            recipe_limits_digest: digest,
            image_digest: image,
            kernel_digest: config.kernel.sha256.as_str().to_owned(),
            vmm_digest: config.firecracker.sha256.as_str().to_owned(),
            jailer_digest: config.jailer.sha256.as_str().to_owned(),
        }],
        pool,
        recover: Default::default(),
    });
    config.validate().map_err(|e| bad(format!("{e:#}")))?;
    Ok(config)
}

fn configs(
    input: &Input,
    spec: &SwarmSpec,
    plans: &[run::AgentPlan],
    d: &Descriptor,
    l: &Layout,
    helper: &Config,
) -> Result<BTreeMap<&'static str, Value>, RegisterError> {
    let mut out = BTreeMap::new();
    // edge.json: the native auth block the edge requires (no TCP, no relative paths)
    let listeners: Vec<Value> =
        d.edge_slots.iter().map(|s| json!({ "agent": s.participant, "unix": s.socket })).collect();
    let mut limits = serde_json::Map::new();
    if let Some(r) = spec.limits.edge_rps {
        limits.insert("rps".into(), json!(r));
    }
    if let Some(b) = spec.limits.edge_burst {
        limits.insert("burst".into(), json!(b));
    }
    out.insert(
        "edge.json",
        json!({
            "auth": {
                "profile": "native-linux",
                "edge_uid": d.roles.edge.uid,
                "edge_gid": d.roles.edge.gid,
                "world_uid": d.roles.world.uid,
                "gateway_uid": d.roles.gateway.uid,
                "relay": "root-helper",
            },
            "agents": listeners,
            "world": l.slot("world-agent").path,
            "gateway": l.slot("gateway-model").path,
            "secret_file": d.secrets.tag_secret["edge"],
            "limits": limits,
        }),
    );
    // the gateway native profile is checked against the registered role IDs
    let mut gateway = json!({
        "mode": input.gateway.mode,
        "models": input.gateway.models,
        "secrets": { "policy": "native", "gid": d.roles.gateway.gid },
        "peers": {
            "profile": "native",
            "edge_uid": d.roles.edge.uid,
            "coordinator_uid": d.roles.coordinator.uid,
            "witness_uid": d.roles.witness.uid,
        },
    });
    if let Some(u) = &input.gateway.upstream {
        gateway["upstream"] = json!(u);
    }
    if input.gateway.mode != "mock" {
        gateway["key_file"] = json!(d.secrets.provider_key);
    }
    let g = &spec.gateway;
    gateway["record_bodies"] = json!(g.record_bodies);
    let mut agent = serde_json::Map::new();
    for (k, v) in [
        ("rpm", g.rpm.map(|v| json!(v))),
        ("tpm", g.tpm.map(|v| json!(v))),
        ("max_output_tokens", g.max_output_tokens.map(|v| json!(v))),
    ] {
        if let Some(v) = v {
            agent.insert(k.into(), v);
        }
    }
    if !agent.is_empty() {
        gateway["agent"] = Value::Object(agent);
    }
    out.insert("gateway.json", gateway);
    let world = openswarm_record::world::WorldRecord {
        name: spec.world.name.clone(),
        target: spec.world.name.clone(),
        via: "native".into(),
        argv: Vec::new(),
        source_sha256: d.artifacts["world-image"].sha256.as_str().into(),
        source_files: 0,
    };
    out.insert("world.json", run::engine_config(spec, plans, &world));
    // the Witness registration (`openswarm.witness-registration.v1`): the run binding only;
    // paths and uids travel as the unit's flags
    let world_config = out["world.json"].clone();
    let digest64 = |d: &Digest| d.as_str().trim_start_matches("sha256:").to_owned();
    let recipe64 = |role: RecipeRole| {
        d.recipes.iter().find(|(_, r)| r.role == role).map(|(k, _)| digest64(k)).unwrap_or_default()
    };
    // The helper's shared receipt chain carries every registered guest. The Witness verifies agent
    // rows against this root-registered allowlist (never a guest-reported identity) and bounds the
    // run to the allowlist plus the two world guests; the helper keeps one handle per recipe, so
    // every registered agent recipe is distinct.
    let mut agent_recipes: Vec<String> = d
        .recipes
        .iter()
        .filter(|(_, r)| r.role == RecipeRole::Agent)
        .map(|(k, _)| digest64(k))
        .collect();
    agent_recipes.sort();
    agent_recipes.dedup();
    out.insert(
        "witness.json",
        json!({
            "schema": "openswarm.witness-registration.v1",
            "agent_recipes": agent_recipes,
            "spec_sha256": digest64(&d.spec_digest),
            "engine_config": world_config,
            "run": d.run_id,
            "helper_config": helper.digest().map_err(|e| RegisterError::Helper(format!("{e:#}")))?.as_str(),
            "live_recipe": recipe64(RecipeRole::WorldLive),
            "replay_recipe": recipe64(RecipeRole::WorldReplay),
            "world_sha256": digest64(&d.artifacts["world-image"].sha256),
            "bundle_sha256": input.world.bundle.as_ref().map(|b| b.bundle_sha256.clone()),
            "sdk_sha256": input.guest.sdk_sha256,
            "python_sha256": input.guest.python_sha256,
            "witness_gid": d.roles.witness.gid,
        }),
    );
    Ok(out)
}

fn fill(template: &str, pairs: &[(&str, String)]) -> String {
    let mut s = template.to_owned();
    for (k, v) in pairs {
        s = s.replace(&format!("@@{k}@@"), v);
    }
    s
}

fn units(input: &Input, d: &Descriptor, l: &Layout, accounts: &Accounts) -> Vec<(String, String)> {
    let gid_of = |group: &str| {
        accounts.groups.iter().find(|(g, _)| g == group).map(|(_, gid)| *gid).unwrap_or(0)
    };
    let witness_bin = d.artifacts.get("witness").map_or_else(
        || d.artifacts["openswarm"].path.with_file_name("openswarm-witness").display().to_string(),
        |a| a.path.display().to_string(),
    );
    let run = &d.run_id;
    let os = d.artifacts["openswarm"].path.display().to_string();
    let dep = l.deployment.display();
    let helper_bin = d.artifacts.get("lifecycle-helper").map_or_else(
        || {
            d.artifacts["openswarm"]
                .path
                .with_file_name("openswarm-lifecycle-helper")
                .display()
                .to_string()
        },
        |a| a.path.display().to_string(),
    );
    let sec = |role: &str| d.secrets.tag_secret[role].display().to_string();
    let state = |svc: &str| l.state.join(svc).display().to_string();
    // the provider key exists only when a source was sealed: `-` makes systemd tolerate absence
    let provider_key = format!("-{}", d.secrets.provider_key.display());
    let dirs = |server: &str| -> String {
        let mut v: Vec<String> = l
            .slots
            .iter()
            .filter(|s| s.server == server)
            .map(|s| s.path.parent().unwrap().display().to_string())
            .collect();
        v.sort();
        v.dedup();
        v.join(" ")
    };
    let groups = |server: &str| -> String {
        let mut g: Vec<String> = l
            .slots
            .iter()
            .filter(|s| s.server == server && !s.callers.is_empty())
            .map(|s| s.group.clone())
            .collect();
        for s in &l.slots {
            if s.callers.contains(&server) {
                g.push(s.group.clone());
            }
        }
        g.join(" ")
    };
    let others = |me: &str| -> String {
        let mut v: Vec<String> =
            SERVICES.iter().filter(|s| **s != me && **s != "helper").map(|s| state(s)).collect();
        if me != "witness" {
            v.push(l.evidence.display().to_string());
        }
        if me != "gateway" {
            v.push(provider_key.clone());
        }
        for (r, p) in &d.secrets.tag_secret {
            if r != me {
                v.push(p.display().to_string());
            }
        }
        v.join(" ")
    };
    let mut out = vec![
        (format!("openswarm-{run}.slice"), fill(RUN_SLICE, &[("RUN", run.clone())])),
        (
            format!("openswarm-{run}.target"),
            fill(
                RUN_TARGET,
                &[
                    ("RUN", run.clone()),
                    (
                        "WANTS",
                        SERVICES
                            .iter()
                            .map(|s| format!("openswarm-{run}-{s}.service"))
                            // the provider (N5) runs with the run; the collector is a oneshot
                            // the host starts after the controller completes
                            .chain(
                                live_roles(input)
                                    .then(|| format!("openswarm-{run}-provider.service")),
                            )
                            .collect::<Vec<_>>()
                            .join(" "),
                    ),
                ],
            ),
        ),
    ];
    for svc in CHARGED.iter().copied() {
        let c = d.caps[svc];
        out.push((
            format!("openswarm-{run}-{svc}.slice"),
            fill(
                SERVICE_SLICE,
                &[
                    ("RUN", run.clone()),
                    ("SERVICE", svc.into()),
                    ("MEMORY_MAX_MIB", c.memory_max_mib.to_string()),
                    ("CPU_QUOTA_PERCENT", c.cpu_quota_percent.to_string()),
                    ("TASKS_MAX", c.tasks_max.to_string()),
                ],
            ),
        ));
        if !SERVICES.contains(&svc) {
            // a session role has no service unit: its caps go on its logind user slice, which
            // every SSH session of that uid runs in (the controller checks it at admission)
            out.pop();
            let a = &input.roles[svc];
            out.push((
                format!("user-{}.slice.d/openswarm-{run}.conf", a.uid),
                format!(
                    "# openswarm-{run}: caps for every session of {} (uid {}); rendered by `openswarm native register`\n[Slice]\nMemoryAccounting=yes\nCPUAccounting=yes\nTasksAccounting=yes\nMemoryMax={}M\nMemorySwapMax=0\nCPUQuota={}%\nTasksMax={}\n",
                    a.user, a.uid, c.memory_max_mib, c.cpu_quota_percent, c.tasks_max
                ),
            ));
            continue;
        }
        let (user, group) = match svc {
            "helper" => ("root".to_string(), "root".to_string()),
            r => (input.roles[r].user.clone(), input.roles[r].group.clone()),
        };
        let exec = match svc {
            "edge" => format!(
                "{os} edge --config {dep}/edge.json --access {}/access.jsonl --public {}",
                state("edge"),
                l.public.join("access.jsonl").display()
            ),
            // the registered-native gateway entry: sockets, run id and secret from the registry
            "gateway" => format!("{os} native gateway --deployment {dep}"),
            // the registered-native world entry: everything comes from the sealed registry
            "world" => format!("{os} world registered --deployment {dep}"),
            // the Witness binary, as its owner specified: explicit sockets, role uids and gids
            "witness" => format!(
                "{witness_bin} --profile native --run-id {run} --run-dir {} --evidence-dir {} --registration {dep}/witness.json --world-socket {} --coordinator-socket {} --observer-socket {} --replay-socket {} --role-uids coordinator={},edge={},world={},gateway={},witness={},observer={} --world-group {} --coordinator-group {} --observer-group {} --shutdown-bound 10 --public-actions {}",
                state("witness"),
                l.evidence.display(),
                l.slot("witness-input").path.display(),
                l.slot("witness-verify").path.display(),
                l.slot("witness-observe").path.display(),
                l.slot("world-replay").path.display(),
                d.roles.coordinator.uid,
                d.roles.edge.uid,
                d.roles.world.uid,
                d.roles.gateway.uid,
                d.roles.witness.uid,
                d.roles.observer.uid,
                gid_of(&l.slot("witness-input").group),
                gid_of(&l.slot("witness-verify").group),
                gid_of(&l.slot("witness-observe").group),
                l.public.join("world/actions.jsonl").display(),
            ),
            _ => format!("{helper_bin} {dep}/helper.json"),
        };
        // the service's own approved projections (LIVE_API N1 to N4), the public paths it writes
        let public = match svc {
            "edge" => l.public.join("access.jsonl").display().to_string(),
            "gateway" if l.public_bodies => format!(
                "{} {}",
                l.public.join("calls.jsonl").display(),
                l.public.join(PUBLIC_BODIES.0).display()
            ),
            "gateway" => l.public.join("calls.jsonl").display().to_string(),
            "world" => l.public.join("world").display().to_string(),
            "witness" => l.public.join("world/actions.jsonl").display().to_string(),
            _ => l.public.join("lifecycle.jsonl").display().to_string(),
        };
        let (after, requires) = match svc {
            "edge" => (
                format!("openswarm-{run}-world.service openswarm-{run}-gateway.service"),
                format!("openswarm-{run}-world.service openswarm-{run}-gateway.service"),
            ),
            "world" => (
                format!("openswarm-{run}-witness.service"),
                format!("openswarm-{run}-witness.service"),
            ),
            "helper" => {
                (format!("openswarm-{run}-edge.service"), format!("openswarm-{run}-edge.service"))
            }
            _ => (format!("openswarm-{run}.slice"), format!("openswarm-{run}.slice")),
        };
        let privileged = svc == "helper";
        let readonly = match svc {
            "edge" => sec("edge"),
            "world" => format!("{} {dep}", sec("world")),
            "gateway" => format!("{} {provider_key}", sec("gateway")),
            // The helper creates receipts/ after the target starts. Mount the already
            // registered parent read-only so Witness startup does not race that creation.
            "witness" => l.evidence.display().to_string(),
            _ => format!("{} {dep}", input.paths.root.display()),
        };
        let readwrite = if privileged {
            format!(
                "{} {} {} {} {} {} /var/lib/openswarm-lifecycle /run/netns /run/openswarm-kvm-pit.lock",
                l.lifecycle.display(),
                l.evidence.display(),
                l.helper_state.display(),
                l.run.display(),
                input.paths.jail_base.join(run).display(),
                public
            )
        } else {
            format!("{} {} {}", state(svc), dirs(svc), public)
        };
        let (ip_deny, ip_allow) = match (svc, input.gateway.mode.as_str()) {
            ("gateway", "mock") => ("any", "IPAddressAllow=localhost"),
            ("gateway", _) => {
                ("", "# egress: the explicit model upstream only (M5 owns the host policy)")
            }
            _ => ("any", ""),
        };
        // the jailer needs the privileged syscalls; every nonroot service gets the narrow set
        let syscalls = if privileged {
            "SystemCallFilter=@system-service @privileged @mount @resources seccomp pidfd_getfd"
                .to_string()
        } else {
            // Socket owners must set the registered endpoint group. Linux still checks
            // ownership and supplementary membership: no service receives CAP_CHOWN.
            // lchown is used on x86_64; libc uses fchownat on architectures without it.
            "SystemCallFilter=@system-service\nSystemCallFilter=~@privileged @resources @mount @reboot @swap @obsolete @cpu-emulation @debug @module @raw-io\nSystemCallFilter=lchown fchownat".to_string()
        };
        out.push((
            format!("openswarm-{run}-{svc}.service"),
            fill(
                SERVICE_UNIT,
                &[
                    ("RUN", run.clone()),
                    ("SERVICE", svc.into()),
                    ("TYPE", "simple".into()),
                    ("USER", user),
                    ("GROUP", group),
                    ("EXEC", exec),
                    ("SUPPLEMENTARY_GROUPS", if privileged { String::new() } else { groups(svc) }),
                    // sockets keep their group bits; the service chgrps them to the endpoint group
                    // The jailer must traverse its explicitly0755 runtime directories after
                    // dropping UID. Secret/receipt creation uses explicit restrictive modes.
                    // the world's public projections (`public/world/*`, N3) must be readable by
                    // the collector: its sockets get their mode explicitly and its private
                    // directory is 0700, so a 0022 mask (the helper's) leaks nothing
                    (
                        "UMASK",
                        if privileged || svc == "world" { "0022" } else { "0007" }.into(),
                    ),
                    ("NOFILE", c.nofile.to_string()),
                    // The gateway may drain and flush for 85 s; systemd must not kill it before sealing.
                    ("STOP_TIMEOUT", if svc == "gateway" { "90" } else { "30" }.into()),
                    ("AFTER", after),
                    ("REQUIRES", requires),
                    ("PRIVATE_DEVICES", if privileged { "no" } else { "yes" }.into()),
                    ("PROTECT_CGROUPS", if privileged { "no" } else { "yes" }.into()),
                    ("PROTECT_PROC", if privileged { "default" } else { "invisible" }.into()),
                    ("PROC_SUBSET", if privileged { "all" } else { "pid" }.into()),
                    ("RESTRICT_NAMESPACES", if privileged { "no" } else { "yes" }.into()),
                    ("SYSCALL_FILTER", syscalls),
                    // systemd drops SETUID from explicit-root seccomp services unless it is
                    // ambient. The jailer needs it to drop to its private guest UID; the kernel
                    // clears ambient capabilities at that UID transition.
                    ("AMBIENT_CAPS", if privileged { "CAP_SETUID" } else { "" }.into()),
                    (
                        "CAPS",
                        if privileged {
                            "CAP_SYS_ADMIN CAP_NET_ADMIN CAP_SETUID CAP_SETGID CAP_SETPCAP CAP_CHOWN CAP_DAC_OVERRIDE CAP_KILL CAP_SYS_CHROOT CAP_MKNOD CAP_SYS_RESOURCE CAP_SYS_PTRACE CAP_FOWNER".into()
                        } else {
                            String::new()
                        },
                    ),
                    (
                        "ADDRESS_FAMILIES",
                        match svc {
                            "gateway" => "AF_UNIX AF_INET AF_INET6",
                            "helper" => "AF_UNIX AF_NETLINK",
                            _ => "AF_UNIX",
                        }
                        .into(),
                    ),
                    ("IP_DENY", ip_deny.into()),
                    ("IP_ALLOW", ip_allow.into()),
                    ("READWRITE", readwrite),
                    ("READONLY", readonly),
                    ("INACCESSIBLE", if privileged { "-/root/.ssh".into() } else { others(svc) }),
                ],
            ),
        ));
    }
    if live_roles(input) {
        out.extend(live_units(input, d, l));
    }
    out
}

/// The live API's two units (LIVE_API N5), rendered only for a registration with the collector
/// and provider roles. The collector is a oneshot the host starts after the controller completes:
/// `openswarm collector <state> --final --group-readable` as the collector user, reading `public/`
/// and writing `live/`, every other directory of the run inaccessible. The provider runs with the
/// run as the provider user, reads `live/` through its group and serves it on a unix socket in
/// its own directory; it never reaches `public/` or a producer's record.
fn live_units(input: &Input, d: &Descriptor, l: &Layout) -> Vec<(String, String)> {
    let run = &d.run_id;
    let os = d.artifacts["openswarm"].path.display().to_string();
    let state = |svc: &str| l.state.join(svc).display().to_string();
    let mut out = Vec::new();
    for svc in LIVE_ROLES {
        let c = d.caps[svc];
        out.push((
            format!("openswarm-{run}-{svc}.slice"),
            fill(
                SERVICE_SLICE,
                &[
                    ("RUN", run.clone()),
                    ("SERVICE", svc.into()),
                    ("MEMORY_MAX_MIB", c.memory_max_mib.to_string()),
                    ("CPU_QUOTA_PERCENT", c.cpu_quota_percent.to_string()),
                    ("TASKS_MAX", c.tasks_max.to_string()),
                ],
            ),
        ));
        let a = &input.roles[svc];
        let (exec, readwrite, readonly, groups) = match svc {
            // the collector writes live/ and, with the plan's archive block on, archive/ (the
            // bundle, ADR-0006): both pre-created by registration, both in its write set
            "collector" => (
                format!("{os} collector {} --final --group-readable", l.state.display()),
                format!("{} {}", l.live.display(), l.archive.display()),
                l.public.display().to_string(),
                String::new(),
            ),
            _ => (
                format!(
                    "{os} provider --runs {} --socket {}",
                    input.paths.state.display(),
                    l.provider_dir.join("provider.sock").display()
                ),
                l.provider_dir.display().to_string(),
                l.live.display().to_string(),
                format!("osw-{run}-lv"),
            ),
        };
        // everything of the run but the two directories the role may see
        let mut inaccessible: Vec<String> =
            SERVICES.iter().filter(|s| **s != "helper").map(|s| state(s)).collect();
        inaccessible.push(l.evidence.display().to_string());
        inaccessible.push(l.secrets.display().to_string());
        inaccessible.push(l.helper_state.display().to_string());
        inaccessible.push(l.state.join("controller").display().to_string());
        inaccessible.push(if svc == "collector" {
            l.provider_dir.display().to_string()
        } else {
            l.public.display().to_string()
        });
        out.push((
            format!("openswarm-{run}-{svc}.service"),
            fill(
                SERVICE_UNIT,
                &[
                    ("RUN", run.clone()),
                    ("SERVICE", svc.into()),
                    ("TYPE", if svc == "collector" { "oneshot" } else { "simple" }.into()),
                    ("USER", a.user.clone()),
                    ("GROUP", a.group.clone()),
                    ("EXEC", exec),
                    ("SUPPLEMENTARY_GROUPS", groups),
                    // the collector's files are group-readable for the provider (0640 under
                    // this mask); the provider's socket is its own
                    ("UMASK", "0027".into()),
                    ("NOFILE", c.nofile.to_string()),
                    ("STOP_TIMEOUT", "30".into()),
                    ("AFTER", format!("openswarm-{run}.slice")),
                    ("REQUIRES", format!("openswarm-{run}.slice")),
                    ("PRIVATE_DEVICES", "yes".into()),
                    ("PROTECT_CGROUPS", "yes".into()),
                    ("PROTECT_PROC", "invisible".into()),
                    ("PROC_SUBSET", "pid".into()),
                    ("RESTRICT_NAMESPACES", "yes".into()),
                    (
                        // the same narrow set as every nonroot service (the provider chgrps its
                        // socket to no group; lchown stays allowed so the set is one)
                        "SYSCALL_FILTER",
                        "SystemCallFilter=@system-service\nSystemCallFilter=~@privileged @resources @mount @reboot @swap @obsolete @cpu-emulation @debug @module @raw-io\nSystemCallFilter=lchown fchownat".into(),
                    ),
                    ("AMBIENT_CAPS", String::new()),
                    ("CAPS", String::new()),
                    ("ADDRESS_FAMILIES", "AF_UNIX".into()),
                    ("IP_DENY", "any".into()),
                    ("IP_ALLOW", String::new()),
                    ("READWRITE", readwrite),
                    ("READONLY", readonly),
                    ("INACCESSIBLE", inaccessible.join(" ")),
                ],
            ),
        ));
    }
    out
}

fn tmpfiles(input: &Input, l: &Layout) -> String {
    let mut lines = vec![
        format!("d {} 0755 root root - -", input.paths.run_root.display()),
        format!("d {} 0755 root root - -", l.run.display()),
        format!("d {} 0751 root root - -", l.state.display()),
        format!("d {} 0711 root root - -", l.secrets.display()),
        format!("d {} 0750 root {} - -", l.evidence.display(), input.roles["witness"].group),
        format!("d {} 0700 root root - -", l.helper_state.display()),
        format!("d {} 0700 root root - -", input.paths.jail_base.join(&input.run_id).display()),
        "d /var/lib/openswarm-lifecycle 0700 root root - -".into(),
        "d /run/netns 0755 root root - -".into(),
        "f /run/openswarm-kvm-pit.lock 0600 root root - -".into(),
        format!(
            "d {} 0700 {} {} - -",
            l.state.join("controller").display(),
            input.roles["coordinator"].user,
            input.roles["coordinator"].group
        ),
    ];
    for svc in ["edge", "world", "gateway", "witness"] {
        let a = &input.roles[svc];
        lines.push(format!("d {} 0700 {} {} - -", l.state.join(svc).display(), a.user, a.group));
    }
    // the approved projections (LIVE_API N1 to N4): a root directory nobody else may add to, each
    // file pre-created empty and owned by its one writer, the world's subdirectory its own
    lines.push(format!("d {} 0755 root root - -", l.public.display()));
    let world = &input.roles["world"];
    lines.push(format!(
        "d {} 0755 {} {} - -",
        l.public.join("world").display(),
        world.user,
        world.group
    ));
    let bodies = l.public_bodies.then_some(PUBLIC_BODIES);
    for (file, role) in PUBLIC_FILES.into_iter().chain(bodies) {
        let (user, group) = match role {
            None => ("root".to_string(), "root".to_string()),
            Some(r) => (input.roles[r].user.clone(), input.roles[r].group.clone()),
        };
        lines.push(format!("f {} 0644 {user} {group} - -", l.public.join(file).display()));
    }
    if live_roles(input) {
        // N5: the collector's output, setgid so the provider's group reads what it writes; the
        // provider's socket directory, reachable by the operator roles
        lines.push(format!(
            "d {} 2750 {} osw-{}-lv - -",
            l.live.display(),
            input.roles["collector"].user,
            input.run_id
        ));
        // the archive bundle's directory (ADR-0006), the collector's like live/, so the bundle
        // lands 0640 under the lv group for the provider and the host's push step
        lines.push(format!(
            "d {} 2750 {} osw-{}-lv - -",
            l.archive.display(),
            input.roles["collector"].user,
            input.run_id
        ));
        lines.push(format!(
            "d {} 0750 {} osw-{}-pv - -",
            l.provider_dir.display(),
            input.roles["provider"].user,
            input.run_id
        ));
    }
    lines.push(format!(
        "d {} 0750 {} {} - -",
        l.world_dir.display(),
        input.roles["world"].user,
        l.world_dir_group
    ));
    let mut seen = std::collections::BTreeSet::from([l.world_dir.clone()]);
    for s in &l.slots {
        let dir = s.path.parent().unwrap();
        if !seen.insert(dir.to_path_buf()) {
            continue;
        }
        let (user, mode) = match s.server {
            "helper" => ("root".to_string(), "0750"),
            r if s.callers.is_empty() => (input.roles[r].user.clone(), "0700"),
            r => (input.roles[r].user.clone(), "0750"),
        };
        lines.push(format!("d {} {mode} {user} {} - -", dir.display(), s.group));
    }
    fill(TMPFILES, &[("RUN", input.run_id.clone()), ("LINES", lines.join("\n"))])
}

/// Whether the registration names the live API roles (both, as `parse_input` checks).
fn live_roles(input: &Input) -> bool {
    LIVE_ROLES.iter().all(|r| input.roles.contains_key(*r))
}

fn accounts(input: &Input, l: &Layout) -> Accounts {
    let mut a = Accounts::default();
    for role in ["coordinator", "edge", "world", "gateway", "witness", "observer"] {
        a.users.push(input.roles[role].clone());
    }
    if live_roles(input) {
        for role in LIVE_ROLES {
            a.users.push(input.roles[role].clone());
        }
    }
    let mut gid =
        input.roles.values().map(|r| r.gid).max().unwrap_or(0).max(RESERVED_IDS_THROUGH) + 1;
    if live_roles(input) {
        // the provider reads `live/` through its group; the operator roles reach the provider's
        // socket directory
        a.groups.push((format!("osw-{}-lv", input.run_id), gid));
        a.members.push((format!("osw-{}-lv", input.run_id), input.roles["provider"].user.clone()));
        gid += 1;
        a.groups.push((format!("osw-{}-pv", input.run_id), gid));
        for caller in ["coordinator", "observer"] {
            a.members.push((format!("osw-{}-pv", input.run_id), input.roles[caller].user.clone()));
        }
        gid += 1;
    }
    a.groups.push((l.world_dir_group.clone(), gid));
    gid += 1;
    for caller in ["edge", "coordinator", "observer", "world"] {
        a.members.push((l.world_dir_group.clone(), input.roles[caller].user.clone()));
    }
    for s in &l.slots {
        if s.callers.is_empty() {
            continue;
        }
        a.groups.push((s.group.clone(), gid));
        gid += 1;
        for c in &s.callers {
            a.members.push((s.group.clone(), input.roles[*c].user.clone()));
        }
        if s.server != "helper" {
            // the server joins its own endpoint groups so it can chgrp the sockets it binds
            a.members.push((s.group.clone(), input.roles[s.server].user.clone()));
        }
    }
    a
}

/// `openswarm native accounts`: one line per user, group and membership for `bootstrap.sh`.
pub fn accounts_text(p: &Plan) -> String {
    let mut s = String::new();
    for u in &p.accounts.users {
        s.push_str(&format!("user {} {} {} {}\n", u.user, u.uid, u.group, u.gid));
    }
    for (g, gid) in &p.accounts.groups {
        s.push_str(&format!("group {g} {gid}\n"));
    }
    for (g, u) in &p.accounts.members {
        s.push_str(&format!("member {g} {u}\n"));
    }
    s
}

/// Write the plan under `out` as a dry run: `<out>/<absolute path>` for every file root would
/// write, mode 0600 (the development sealed policy), without secrets or ownership. Any user may
/// run it.
pub fn write_dry_run(p: &Plan, out: &Path) -> Result<Vec<PathBuf>, RegisterError> {
    let mut written = Vec::new();
    for (abs, bytes) in files(p) {
        let rel = abs.strip_prefix("/").unwrap_or(&abs);
        let path = out.join(rel);
        if let Some(d) = path.parent() {
            std::fs::create_dir_all(d).map_err(|e| RegisterError::Io(d.to_path_buf(), e))?;
        }
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .mode(0o600)
            .open(&path)
            .map_err(|e| RegisterError::Io(path.clone(), e))?;
        f.write_all(&bytes).map_err(|e| RegisterError::Io(path.clone(), e))?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
            .map_err(|e| RegisterError::Io(path.clone(), e))?;
        written.push(path);
    }
    Ok(written)
}

/// Every non-secret file registration writes, with its absolute path.
fn files(p: &Plan) -> Vec<(PathBuf, Vec<u8>)> {
    let l = &p.layout;
    let mut v = vec![
        (
            l.deployment.join("deployment.json"),
            serde_json::to_vec_pretty(&p.descriptor).expect("descriptor serializes"),
        ),
        (l.deployment.join("spec.toml"), p.spec_bytes.clone()),
        (
            l.deployment.join("helper.json"),
            serde_json::to_vec_pretty(&p.helper).expect("helper config"),
        ),
        (
            l.deployment.join("admission.json"),
            serde_json::to_vec_pretty(&p.admission).expect("admitted plan"),
        ),
        (
            p.input.paths.tmpfiles.join(format!("openswarm-{}.conf", p.descriptor.run_id)),
            p.tmpfiles.clone().into_bytes(),
        ),
        (l.deployment.join("accounts.txt"), accounts_text(p).into_bytes()),
        (
            p.input.paths.limits_d.join(format!("openswarm-{}.conf", p.descriptor.run_id)),
            ["coordinator", "observer"]
                .iter()
                .map(|r| {
                    let a = &p.input.roles[*r];
                    format!(
                        "{} hard nofile {}\n{} soft nofile {}\n",
                        a.user, p.descriptor.caps[*r].nofile, a.user, p.descriptor.caps[*r].nofile
                    )
                })
                .collect::<String>()
                .into_bytes(),
        ),
    ];
    for (name, c) in &p.configs {
        v.push((l.deployment.join(name), serde_json::to_vec_pretty(c).expect("config")));
    }
    if let Some(drive) = &p.world_drive {
        v.push((l.drive_dir.join(WORLD_DRIVE_FILE), drive.clone()));
    }
    for (name, text) in &p.units {
        v.push((p.input.paths.units.join(name), text.clone().into_bytes()));
    }
    v
}

/// What registration wrote, for the operator. No secret bytes.
#[derive(Debug, Serialize)]
pub struct Registered {
    pub run_id: String,
    pub descriptor: PathBuf,
    pub descriptor_digest: Digest,
    pub helper_config_digest: RecipeDigest,
    pub files: Vec<PathBuf>,
    pub sealed: Vec<PathBuf>,
    pub provider_key_sealed: bool,
}

/// Root registration on Linux. Refuses nonroot and other platforms before touching anything;
/// refuses an existing deployment (immutable); verifies the accounts exist with the registered
/// ids; creates every directory with an explicit mode; writes every file `O_EXCL`, root-owned,
/// 0444 (configs, units, tmpfiles); seals the secrets 0440 `root:<role gid>`; prints nothing but
/// paths and digests.
pub fn register(p: &Plan, own_uid: u32) -> Result<Registered, RegisterError> {
    if !cfg!(target_os = "linux") {
        return Err(RegisterError::Platform(std::env::consts::OS));
    }
    if own_uid != 0 {
        return Err(RegisterError::NotRoot(own_uid));
    }
    let l = &p.layout;
    if l.deployment.exists() {
        return Err(RegisterError::Exists { what: "deployment", path: l.deployment.clone() });
    }
    if l.secrets.exists() {
        return Err(RegisterError::Exists { what: "secrets", path: l.secrets.clone() });
    }
    check_accounts(&p.accounts)?;
    mkdir_chain(&l.deployment, 0o755)?;
    mkdir_chain(&l.state, 0o751)?;
    mkdir_chain(&l.secrets, 0o711)?;
    let mut files_written = Vec::new();
    for (abs, bytes) in files(p) {
        write_excl(&abs, &bytes, 0o444, 0, 0)?;
        files_written.push(abs);
    }
    // the sealed tag secret: generated here, written to three role-owned copies, never printed
    let mut secret = [0u8; 32];
    std::io::Read::read_exact(
        &mut std::fs::File::open("/dev/urandom")
            .map_err(|e| RegisterError::Io("/dev/urandom".into(), e))?,
        &mut secret,
    )
    .map_err(|e| RegisterError::Io("/dev/urandom".into(), e))?;
    let hexed = hex::encode(secret);
    let mut sealed = Vec::new();
    for (role, path) in &p.descriptor.secrets.tag_secret {
        let gid = p.input.roles[role].gid;
        write_excl(path, hexed.as_bytes(), 0o440, 0, gid)?;
        sealed.push(path.clone());
    }
    let provider_key_sealed = match &p.input.gateway.provider_key_source {
        Some(src) => {
            let bytes = std::fs::read(src).map_err(|e| RegisterError::Io(src.clone(), e))?;
            write_excl(
                &p.descriptor.secrets.provider_key,
                &bytes,
                0o440,
                0,
                p.input.roles["gateway"].gid,
            )?;
            sealed.push(p.descriptor.secrets.provider_key.clone());
            true
        }
        None => false,
    };
    let descriptor = l.deployment.join("deployment.json");
    let bytes = std::fs::read(&descriptor).map_err(|e| RegisterError::Io(descriptor.clone(), e))?;
    Ok(Registered {
        run_id: p.descriptor.run_id.clone(),
        descriptor,
        descriptor_digest: Digest::of(&bytes),
        helper_config_digest: p
            .helper
            .digest()
            .map_err(|e| RegisterError::Helper(format!("{e:#}")))?,
        files: files_written,
        sealed,
        provider_key_sealed,
    })
}

/// Create every missing component of `dir` with an explicit mode (0755 for intermediate
/// directories, `mode` for the last), never trusting the umask: a parent left at the umask's
/// mode would fail the sealed ancestor check later.
fn mkdir_chain(dir: &Path, mode: u32) -> Result<(), RegisterError> {
    let mut missing = Vec::new();
    let mut cur = dir;
    while !cur.exists() {
        missing.push(cur.to_path_buf());
        let Some(parent) = cur.parent() else { break };
        cur = parent;
    }
    for (i, d) in missing.iter().rev().enumerate() {
        let m = if i + 1 == missing.len() { mode } else { 0o755 };
        std::fs::DirBuilder::new()
            .mode(m)
            .create(d)
            .map_err(|e| RegisterError::Io(d.clone(), e))?;
        std::fs::set_permissions(d, std::fs::Permissions::from_mode(m))
            .map_err(|e| RegisterError::Io(d.clone(), e))?;
    }
    Ok(())
}

fn write_excl(
    path: &Path,
    bytes: &[u8],
    mode: u32,
    uid: u32,
    gid: u32,
) -> Result<(), RegisterError> {
    let io = |e| RegisterError::Io(path.to_path_buf(), e);
    if let Some(d) = path.parent() {
        mkdir_chain(d, 0o755)?;
    }
    let mut f = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(mode)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
        .map_err(io)?;
    f.write_all(bytes).map_err(io)?;
    f.sync_all().map_err(io)?;
    std::os::unix::fs::fchown(&f, Some(uid), Some(gid)).map_err(io)?;
    // the mode again after fchown: a umask or a setgid directory must not widen it
    f.set_permissions(std::fs::Permissions::from_mode(mode)).map_err(io)?;
    Ok(())
}

/// Every registered user and group exists with its exact id (`/etc/passwd`, `/etc/group`).
fn check_accounts(a: &Accounts) -> Result<(), RegisterError> {
    let passwd = std::fs::read_to_string("/etc/passwd")
        .map_err(|e| RegisterError::Io("/etc/passwd".into(), e))?;
    let group = std::fs::read_to_string("/etc/group")
        .map_err(|e| RegisterError::Io("/etc/group".into(), e))?;
    let has = |db: &str, name: &str, id: u32| {
        db.lines().any(|l| {
            let mut f = l.split(':');
            f.next() == Some(name) && f.nth(1) == Some(&id.to_string())
        })
    };
    for u in &a.users {
        if !has(&passwd, &u.user, u.uid) || !has(&group, &u.group, u.gid) {
            return Err(RegisterError::Account(u.user.clone()));
        }
    }
    for (g, gid) in &a.groups {
        if !has(&group, g, *gid) {
            return Err(RegisterError::Account(g.clone()));
        }
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod fixture {
    //! An input, a spec and artifact files under a scratch directory.

    use super::*;

    pub const SPEC: &str = "name = \"native-two\"\n[world]\nname = \"market\"\nduration_s = 30\n[agents]\ncount = 2\nclient = \"nanocodex\"\nmodel = \"mock\"\n[gateway]\nmode = \"mock\"\n[sandbox]\nkind = \"firecracker\"\nstart_parallel = 2\n";

    pub fn input_toml(dir: &Path) -> String {
        include_str!("../../../../../native/registration.example.toml")
            .replace(
                "/usr/libexec/openswarm/openswarm\"",
                &format!("{}/bin/openswarm\"", dir.display()),
            )
            .replace("/usr/libexec/openswarm/", &format!("{}/bin/", dir.display()))
            .replace(
                "/opt/openswarm-rust/build/pinned-clients/nanocodex-30b36413",
                &format!("{}/bin/nanocodex-30b36413", dir.display()),
            )
            .replace(
                "/etc/openswarm/specs/native-two.toml",
                &format!("{}/spec.toml", dir.display()),
            )
            .replace(
                "/etc/openswarm/admission/run-1.json",
                &format!("{}/admission.json", dir.display()),
            )
            .replace("FILL-FROM-ROOT-IMAGE-PINS", &"07".repeat(32))
    }

    /// Writes the spec and placeholder artifacts; returns the parsed input and the spec bytes.
    pub fn scratch(tag: &str) -> (PathBuf, Input, Vec<u8>) {
        let dir = std::env::temp_dir().join(format!("osw-reg-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("bin")).unwrap();
        for (n, name) in [
            "openswarm",
            "vmlinux",
            "firecracker",
            "jailer",
            "agent-12b9dce.ext4",
            "world-m3.ext4",
            "ip",
            "nanocodex-30b36413",
        ]
        .iter()
        .enumerate()
        {
            std::fs::write(dir.join("bin").join(name), format!("artifact {n}")).unwrap();
        }
        std::fs::write(dir.join("spec.toml"), SPEC).unwrap();
        std::fs::write(
            dir.join("admission.json"),
            serde_json::to_vec_pretty(&admitted(2)).unwrap(),
        )
        .unwrap();
        let input = parse_input(&input_toml(&dir)).unwrap();
        (dir, input, SPEC.as_bytes().to_vec())
    }

    pub fn planned(tag: &str) -> (PathBuf, Plan) {
        let (dir, input, spec) = scratch(tag);
        let digests = hash_artifacts(&input, false).unwrap();
        let admission = load_admission(&input.admission).unwrap();
        let p = plan(input, spec, digests, admission).unwrap();
        (dir, p)
    }

    /// C8's worked example host, admitted for this fixture's workload (two agents, one live and
    /// one replay world, 1 vCPU and 512 MiB each), through the admission crate itself.
    pub fn admitted(agents: u32) -> AdmittedPlan {
        admitted_with_worlds(agents, 1)
    }

    pub fn admitted_with_worlds(agents: u32, worlds: u32) -> AdmittedPlan {
        admitted_full(agents, worlds, false)
    }
    /// The same plan with C8's warm charges (`agent_templated`).
    pub fn admitted_full(agents: u32, worlds: u32, templated: bool) -> AdmittedPlan {
        use openswarm_admission::*;
        use std::collections::BTreeSet;
        const MIB: u64 = 1 << 20;
        const KERNEL: &str = "6.8.0-142-generic";
        let rate = |quota_us: u64| CpuRate { quota_us, period_us: 100_000 };
        let file =
            |name: &str, mib: u64| BoundedFile { name: name.to_string(), cap_bytes: mib * MIB };
        let facts = HostFacts {
            physical_cores: Some(16),
            smt: Some(Smt::Enabled),
            topology: Some(Topology::GuestVisible),
            online_cpus: Some(32),
            cpuset_effective_cpus: Some(32),
            ancestors: Some(vec![AncestorLimits {
                path: "/firecracker".into(),
                cpu_max: CpuMax { quota: Limit::Max, period_us: 100_000 },
                memory_max: Limit::Max,
                pids_max: Limit::Max,
            }]),
            sibling_cpu_reservations: Some(vec![]),
            mem_total_bytes: Some(128 << 30),
            run_root_free_bytes: Some(200 << 30),
            nr_open: Some(1_048_576),
            file_max: Some(8_388_608),
            pid_max: Some(4_194_304),
            threads_max: Some(1_031_486),
            tasks_in_use: Some(1_200),
            kernel_release: Some(KERNEL.into()),
            mitigation: Some(MitigationState {
                mode: MitigationMode::Development,
                kernel_vulnerabilities: BTreeMap::from([
                    ("spectre_v2".to_string(), "Mitigation: Enhanced / Automatic IBRS".to_string()),
                    (
                        "mmio_stale_data".to_string(),
                        "Vulnerable: Clear CPU buffers attempted, no microcode".to_string(),
                    ),
                ]),
                physical_attested: BTreeSet::new(),
            }),
        };
        let host = HostProfile::from_facts(facts).unwrap();
        let policy = Policy {
            reviewed_kernel_releases: BTreeSet::from([KERNEL.to_string()]),
            cpu_overcommit: 1,
        };
        let disk = |output_mib: u64| GuestDisk {
            root_drive: RootDrive::ReadOnlyCopy { image_bytes: 64 * MIB },
            scratch: Scratch::GuestTmpfsBoundedByVm,
            host_files: vec![file("console", 1), file("facts", 1), file("output", output_mib)],
        };
        let recipe = GuestRecipe {
            vcpus: 1,
            cpu: rate(50_000),
            guest_memory_bytes: 1024 * MIB,
            vmm_overhead_bytes: 256 * MIB,
            pids: 64,
            nofile: 256,
            fd_topology: FdTopology::Processes {
                count: 1,
                bound: ProcessBound::SeccompFilterDeniesProcessCreation,
            },
            disk: disk(64),
        };
        let manifest = WorkloadManifest {
            agents,
            agent_recipe: recipe.clone(),
            live_world_guests: worlds,
            replay_world_guests: worlds,
            world_recipe: GuestRecipe { guest_memory_bytes: 512 * MIB, disk: disk(256), ..recipe },
            agent_templated: templated,
        };
        let service =
            |name: &str, quota_us: u64, memory_mib: u64, pids: u64, nofile: u64, mib: u64| {
                Reservation {
                    cgroup: format!("/openswarm-services/{name}"),
                    cpu: rate(quota_us),
                    memory_bytes: memory_mib * MIB,
                    pids,
                    nofile,
                    fd_topology: FdTopology::PidsTimesNofile,
                    disk: DiskEnforcement::BoundedFiles(vec![file("log", mib)]),
                }
            };
        let services = ServiceHeadroom {
            edge: service("edge", 100_000, 1024, 128, 4096, 256),
            world: service("world", 100_000, 1024, 128, 1024, 256),
            gateway: service("gateway", 100_000, 1024, 128, 4096, 256),
            witness: service("witness", 50_000, 1024, 64, 1024, 256),
            coordinator: service("coordinator", 50_000, 512, 64, 1024, 64),
            observer: service("observer", 50_000, 512, 64, 1024, 256),
            helper: service("helper", 100_000, 512, 256, 8192, 64),
        };
        let kernel = KernelHeadroom {
            cpu: rate(100_000),
            memory_bytes: 4096 * MIB,
            pids: 1024,
            fds: 65_536,
            disk_bytes: 1024 * MIB,
        };
        plan(&host, &policy, &manifest, &services, &kernel).unwrap()
    }
}

#[cfg(test)]
mod tests {
    use super::{fixture::*, *};

    #[test]
    fn input_is_strict_and_bounded() {
        let (dir, _, _) = scratch("input");
        let text = input_toml(&dir);
        assert!(matches!(
            parse_input(
                &text.replace("run_id = \"run-1\"", "run_id = \"a-run-id-that-is-far-too-long\"")
            ),
            Err(RegisterError::RunId)
        ));
        assert!(matches!(
            parse_input(&text.replace("run_id = \"run-1\"", "run_id = \"Run_1\"")),
            Err(RegisterError::RunId)
        ));
        assert!(matches!(
            parse_input(&format!("{text}\n[extra]\nshell = \"/bin/sh\"\n")),
            Err(RegisterError::Input(_))
        ));
        assert!(matches!(
            parse_input(&text.replace("[roles.observer]", "[roles.watcher]")),
            Err(RegisterError::MissingRole("observer"))
        ));
        assert!(
            matches!(parse_input(&text.replace("jailer = ", "jailer-x = ")), Err(RegisterError::Artifact(a, _)) if a == "jailer")
        );
        assert!(matches!(
            parse_input(&text.replace("units = \"/etc/systemd/system\"", "units = \"units\"")),
            Err(RegisterError::Input(_))
        ));
        assert!(matches!(
            parse_input(&text.replace("/bin/ip\"", "/elsewhere/ip\"")),
            Err(RegisterError::Artifact(..))
        ));
        assert!(matches!(
            parse_input(&text.replace("launches_digest = \"", "launches_digest = \"zz")),
            Err(RegisterError::Input(_))
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn plan_freezes_recipes_with_the_helpers_digests() {
        let (dir, p) = planned("plan");
        let d = &p.descriptor;
        assert_eq!(d.run_id, "run-1");
        assert_eq!(d.spec_digest, Digest::of(SPEC.as_bytes()));
        assert_eq!(d.edge_slots.len(), 2);
        assert_eq!(d.edge_slots[1].jail_uid, openswarm_sandbox::firecracker::UID_BASE + 1);
        assert_eq!(d.recipes.len(), 4);
        assert_eq!(d.recipes.values().filter(|r| r.role == RecipeRole::Agent).count(), 2);
        // the helper configuration is the lifecycle crate's, valid under its own rules, and every
        // agent digest in the descriptor is what the helper's DESCRIBE will answer to
        p.helper.validate().unwrap();
        assert_eq!(p.helper.protocol, lifecycle::CONFIG_PROTOCOL);
        assert_eq!(p.helper.recipes.len(), 4, "two agents, the live world and the replay world");
        assert_eq!(p.helper.admission.as_ref().unwrap().counts.agents, 2);
        let live = &p.helper.recipes[2];
        let replay = &p.helper.recipes[3];
        assert_eq!(
            (live.role, live.upstream_port, live.single_connection),
            (lifecycle::Role::LiveWorld, openswarm_proto::VSOCK_WORLD_PORT, true)
        );
        assert_eq!((replay.role, replay.upstream_port), (lifecycle::Role::ReplayWorld, 4002));
        assert_eq!(live.settings["role"], "world");
        assert_eq!(replay.settings["role"], "world-replay");
        assert_eq!(live.settings["world"], "market");
        assert!(live.bundle.is_none() && !live.settings.contains_key("bundle_sha256"));
        assert_eq!(live.settings["sdk_sha256"], p.input.guest.sdk_sha256);
        assert_eq!(replay.upstream.uid, 2005, "the replay relays to the Witness");
        assert_eq!(live.upstream.uid, 2003);
        assert_eq!((live.memory_mib, p.helper.recipes[0].memory_mib), (512, 1024));
        assert_eq!(live.launches_digest.as_str(), p.input.world.launches_digest);
        assert_eq!(live.settings["mem_mib"], "256");
        assert_eq!(
            p.helper.recipes[0].settings["mem_mib"], "256",
            "the example profile's agent cap"
        );
        assert_eq!(
            p.helper.recipes[0].settings["client"], "nanocodex",
            "the spec's settings win over the limit table"
        );
        assert_eq!(p.helper.recipes[0].upstream_port, openswarm_proto::VSOCK_EDGE_PORT);
        assert!(!p.helper.recipes[0].single_connection);
        // an admission without worlds no longer matches the registered recipes
        let (_, input, spec) = scratch("plan-noworlds");
        let digests = hash_artifacts(&input, false).unwrap();
        assert!(matches!(
            plan(input, spec, digests, admitted_with_worlds(2, 0)),
            Err(RegisterError::Helper(m)) if m.contains("admission")
        ));
        for r in &p.helper.recipes {
            let public = p.helper.public(r).unwrap();
            let role = match r.role {
                lifecycle::Role::Agent => RecipeRole::Agent,
                lifecycle::Role::LiveWorld => RecipeRole::WorldLive,
                lifecycle::Role::ReplayWorld => RecipeRole::WorldReplay,
                lifecycle::Role::Template => unreachable!("validate refuses template recipes"),
            };
            let (digest, registered) = d.recipe_for(role, &r.participant).unwrap();
            assert_eq!(*digest, lifecycle::prefixed(&public.recipe));
            assert_eq!(registered.image, lifecycle::prefixed(&r.rootfs.sha256));
            if role != RecipeRole::Agent {
                assert_eq!(
                    registered.image, d.artifacts["world-image"].sha256,
                    "worlds boot the world image"
                );
            }
            if role == RecipeRole::Agent {
                assert_eq!(r.upstream.uid, d.roles.edge.uid);
            }
            if role == RecipeRole::Agent {
                assert_eq!(r.launches_digest.as_str(), p.input.guest.launches_digest);
            } else {
                assert_eq!(r.launches_digest.as_str(), p.input.world.launches_digest);
            }
            assert!(r.settings.keys().all(|k| openswarm_sandbox::SETTINGS.contains(&k.as_str())));
        }
        assert_eq!(p.helper.coordinator_uid, 2001);
        assert_ne!(p.helper.endpoint_gid, p.helper.coordinator_uid);
        for endpoint in ["lifecycle-control", "lifecycle-stop"] {
            assert_eq!(d.sockets[endpoint].gid, p.helper.endpoint_gid);
            assert_eq!(d.sockets[endpoint].group, "osw-run-1-lc");
        }
        assert_eq!(p.helper.evidence_dir, PathBuf::from("/var/lib/openswarm/run-1/evidence"));
        assert_eq!(d.receipts_dir, PathBuf::from("/var/lib/openswarm/run-1/evidence/receipts"));
        assert_eq!(p.helper.socket_dir, PathBuf::from("/run/openswarm/run-1/lifecycle"));
        assert_eq!(
            d.sockets["lifecycle-control"].path,
            PathBuf::from("/run/openswarm/run-1/lifecycle/control.sock")
        );
        assert_eq!(d.sockets["lifecycle-control"].server_uid, 0);
        assert_eq!(d.sockets["witness-verify"].server_uid, 2005);
        assert_eq!(d.sockets["witness-verify"].group, "osw-run-1-wv");
        assert_eq!(d.sockets["world-live"].mode, "0600");
        assert_eq!(d.sockets["world-replay"].mode, "0600");
        assert_eq!(
            d.secrets.tag_secret["gateway"],
            PathBuf::from("/var/lib/openswarm/run-1/secrets/tag.gateway")
        );
        // a changed spec changes the digest, the slot count and every recipe digest
        let (_, input, _) = scratch("plan2");
        let three = SPEC.replace("count = 2", "count = 3").into_bytes();
        let digests = hash_artifacts(&input, false).unwrap();
        // the two-agent plan does not admit three agents: the helper's own validate refuses
        assert!(
            matches!(plan(input.clone(), three.clone(), digests.clone(), admitted(2)), Err(RegisterError::Helper(m)) if m.contains("admission"))
        );
        let p3 = plan(input, three.clone(), digests, admitted(3)).unwrap();
        assert_eq!(p3.descriptor.edge_slots.len(), 3);
        assert_eq!(p3.descriptor.spec_digest, Digest::of(&three));
        assert!(p3.descriptor.recipes.keys().all(|k| !d.recipes.contains_key(k)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn plan_refuses_a_development_spec_or_a_key_path() {
        let (dir, input, _) = scratch("refuse");
        let digests = hash_artifacts(&input, false).unwrap();
        let dev = SPEC
            .replace("kind = \"firecracker\"", "kind = \"process\"\nreason = \"dev\"")
            .into_bytes();
        assert!(
            matches!(plan(input.clone(), dev, digests.clone(), admitted(2)), Err(RegisterError::Spec(_, m)) if m.contains("firecracker only"))
        );
        let keyed =
            SPEC.replace("mode = \"mock\"", "mode = \"openai\"\nkey_file = \"~/key\"").into_bytes();
        assert!(
            matches!(plan(input, keyed, digests, admitted(2)), Err(RegisterError::Spec(_, m)) if m.contains("gateway.key_file"))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn artifacts_are_hashed_and_symlinks_refused() {
        let (dir, mut input, _) = scratch("hash");
        let digests = hash_artifacts(&input, false).unwrap();
        assert_eq!(digests["openswarm"], Digest::of(b"artifact 0"));
        std::os::unix::fs::symlink(dir.join("bin/vmlinux"), dir.join("bin/link")).unwrap();
        input.artifacts.insert("kernel".into(), dir.join("bin/link"));
        assert!(
            matches!(hash_artifacts(&input, false), Err(RegisterError::Artifact(a, _)) if a == "kernel")
        );
        input.artifacts.insert("kernel".into(), dir.join("bin/missing"));
        assert!(matches!(hash_artifacts(&input, false), Err(RegisterError::Artifact(..))));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parallel_artifact_hashes_keep_all_digests_bounds_and_first_error() {
        struct Scratch(PathBuf);
        impl Drop for Scratch {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let (dir, mut input, _) = scratch("hash-parallel");
        let _cleanup = Scratch(dir.clone());
        let digests = hash_artifacts(&input, false).unwrap();
        assert_eq!(digests.len(), input.artifacts.len());
        for (name, path) in &input.artifacts {
            assert_eq!(digests[name], Digest::of(&std::fs::read(path).unwrap()));
        }
        let first = input.artifacts.keys().next().unwrap().clone();
        let path = input.artifacts[&first].clone();
        let metadata = std::fs::symlink_metadata(&path).unwrap();
        // On a non-root test host the root-owned rule is the first sealed refusal. On root,
        // exercise the following permission check with the same exact artifact attribution.
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o666)).unwrap();
        let expected = if metadata.uid() == 0 {
            "writable by group or others".into()
        } else {
            format!("owned by uid {}, not root", metadata.uid())
        };
        assert!(matches!(hash_artifacts(&input, true), Err(RegisterError::Artifact(name, why))
                         if name == first && why == expected));
        let oversized = dir.join("oversized");
        std::fs::File::create(&oversized).unwrap().set_len(MAX_ARTIFACT_BYTES + 1).unwrap();
        input.artifacts.insert(first.clone(), oversized);
        input.artifacts.insert("world-image".into(), dir.join("missing"));
        assert!(matches!(hash_artifacts(&input, false), Err(RegisterError::Artifact(name, why))
                         if name == first && why == "larger than the registered bound"));
        let alias = dir.join("symlink");
        std::os::unix::fs::symlink(&path, &alias).unwrap();
        input.artifacts.insert(first.clone(), alias);
        assert!(matches!(hash_artifacts(&input, false), Err(RegisterError::Artifact(name, why))
                         if name == first && why == "not a regular file (symlinks are refused)"));
    }

    #[test]
    fn units_are_fixed_hardened_and_never_socket_activated() {
        let (dir, p) = planned("units");
        let names: Vec<&str> = p.units.iter().map(|(n, _)| n.as_str()).collect();
        for svc in SERVICES {
            assert!(names.contains(&format!("openswarm-run-1-{svc}.service").as_str()));
            assert!(names.contains(&format!("openswarm-run-1-{svc}.slice").as_str()));
        }
        assert!(
            names.contains(&"openswarm-run-1.slice") && names.contains(&"openswarm-run-1.target")
        );
        let helper_slice =
            &p.units.iter().find(|(n, _)| n == "openswarm-run-1-helper.slice").unwrap().1;
        assert!(helper_slice.lines().any(|line| line == "CPUQuota=100%"), "{helper_slice}");
        for (name, text) in &p.units {
            assert!(
                !name.ends_with(".socket"),
                "{name}: socket units would present uid 0 to SO_PEERCRED"
            );
            assert!(!text.contains("ListenStream="), "{name}: no socket activation");
            assert!(!text.contains("@@"), "{name}: an unfilled placeholder:\n{text}");
            if name.ends_with(".service") {
                for want in [
                    "NoNewPrivileges=yes",
                    "ProtectSystem=strict",
                    "PrivateTmp=yes",
                    "Slice=openswarm-run-1-",
                ] {
                    assert!(text.contains(want), "{name} lacks {want}");
                }
                let exec = text.lines().find(|l| l.starts_with("ExecStart=")).unwrap();
                assert!(
                    exec.starts_with(&format!("ExecStart={}", dir.join("bin").display())),
                    "{exec}"
                );
                assert!(!exec.contains("sh -c") && !exec.contains('$'), "{exec}");
            }
        }
        let edge = &p.units.iter().find(|(n, _)| n == "openswarm-run-1-edge.service").unwrap().1;
        assert!(edge.contains("User=openswarm-edge\nGroup=openswarm-edge"));
        assert!(
            edge.contains("SupplementaryGroups=osw-run-1-wa osw-run-1-gm"),
            "the edge is a caller of world-agent and gateway-model:\n{edge}"
        );
        assert!(edge.contains("UMask=0007") && edge.contains("LimitNOFILE=4096"), "{edge}");
        // the approved projections (LIVE_API N1 to N5): each service writes its own public file,
        // the edge and the Witness are told where, the collector and provider run as their roles
        let unit = |name: &str| {
            &p.units
                .iter()
                .find(|(n, _)| n == &format!("openswarm-run-1-{name}.service"))
                .unwrap()
                .1
        };
        assert!(
            edge.contains(
                "--public /var/lib/openswarm/run-1/public/access.jsonl
"
            ) && edge.contains(
                "/var/lib/openswarm/run-1/public/access.jsonl
"
            ) && edge.lines().any(|l| {
                l.starts_with("ReadWritePaths=") &&
                    l.contains("/var/lib/openswarm/run-1/public/access.jsonl")
            }),
            "{edge}"
        );
        assert!(
            unit("witness")
                .contains("--public-actions /var/lib/openswarm/run-1/public/world/actions.jsonl"),
            "{}",
            unit("witness")
        );
        assert!(unit("world").lines().any(|l| {
            l.starts_with("ReadWritePaths=") && l.contains("/var/lib/openswarm/run-1/public/world")
        }));
        assert!(
            unit("world").contains("UMask=0022\n"),
            "the world's public files must be readable by the collector (0644 under 0022): {}",
            unit("world")
        );
        assert!(
            unit("gateway").contains("UMask=0007\n") && unit("witness").contains("UMask=0007\n")
        );
        assert!(unit("gateway").lines().any(|l| {
            l.starts_with("ReadWritePaths=") &&
                l.contains("/var/lib/openswarm/run-1/public/calls.jsonl")
        }));
        assert!(unit("helper").lines().any(|l| {
            l.starts_with("ReadWritePaths=") &&
                l.contains("/var/lib/openswarm/run-1/public/lifecycle.jsonl")
        }));
        let collector = unit("collector");
        assert!(
            collector.contains("Type=oneshot
User=openswarm-collector
Group=openswarm-collector
") &&
                collector.contains(&format!(
                    "ExecStart={}/bin/openswarm collector /var/lib/openswarm/run-1 --final --group-readable
",
                    dir.display()
                )) &&
                collector.contains("ReadWritePaths=/var/lib/openswarm/run-1/live /var/lib/openswarm/run-1/archive
") &&
                collector.contains("ReadOnlyPaths=/var/lib/openswarm/run-1/public
") &&
                collector.contains("UMask=0027
"),
            "{collector}"
        );
        let inaccessible = collector.lines().find(|l| l.starts_with("InaccessiblePaths=")).unwrap();
        for private in [
            "/witness",
            "/gateway",
            "/edge",
            "/evidence",
            "/secrets",
            "/helper",
            "/controller",
            "/provider",
        ] {
            assert!(
                inaccessible.contains(&format!("/var/lib/openswarm/run-1{private}")),
                "{inaccessible}"
            );
        }
        assert!(
            !inaccessible.contains("/public") && !inaccessible.contains("/live"),
            "{inaccessible}"
        );
        let provider = unit("provider");
        assert!(
            provider.contains("Type=simple
User=openswarm-provider
") &&
                provider.contains(&format!(
                    "ExecStart={}/bin/openswarm provider --runs /var/lib/openswarm --socket /var/lib/openswarm/run-1/provider/provider.sock
",
                    dir.display()
                )) &&
                provider.contains("SupplementaryGroups=osw-run-1-lv
") &&
                provider.contains("ReadOnlyPaths=/var/lib/openswarm/run-1/live
") &&
                provider.lines().any(|l| l.starts_with("InaccessiblePaths=") && l.contains("/var/lib/openswarm/run-1/public")),
            "{provider}"
        );
        let target = &p.units.iter().find(|(n, _)| n == "openswarm-run-1.target").unwrap().1;
        assert!(
            target.contains("openswarm-run-1-provider.service") &&
                !target.contains("openswarm-run-1-collector.service"),
            "the provider runs with the run; the collector is started after it: {target}"
        );
        for (_, unit) in p
            .units
            .iter()
            .filter(|(name, _)| name.ends_with(".service") && !name.ends_with("-helper.service"))
        {
            assert!(unit.contains("SystemCallFilter=lchown fchownat\n"));
            assert!(unit.contains("CapabilityBoundingSet=\nAmbientCapabilities=\n"));
        }
        // the provider key may not exist (mock): every mention is `-`-prefixed so the unit starts
        for (name, text) in p.units.iter().filter(|(n, _)| n.ends_with(".service")) {
            for line in text.lines().filter(|l| l.contains("provider.key")) {
                assert!(
                    line.contains("-/var/lib/openswarm/run-1/secrets/provider.key"),
                    "{name}: {line}"
                );
            }
        }
        let gw = &p.units.iter().find(|(n, _)| n == "openswarm-run-1-gateway.service").unwrap().1;
        assert!(
            gw.contains("TimeoutStopSec=90\n"),
            "gateway drain must finish before systemd kills it"
        );
        assert!(gw.contains("ReadOnlyPaths=/var/lib/openswarm/run-1/secrets/tag.gateway -/var/lib/openswarm/run-1/secrets/provider.key"));
        assert!(
            gw.contains("IPAddressDeny=any") && gw.contains("IPAddressAllow=localhost"),
            "mock: local only"
        );
        let helper =
            &p.units.iter().find(|(n, _)| n == "openswarm-run-1-helper.service").unwrap().1;
        assert!(
            helper.contains(&format!(
                "ExecStart={} /etc/openswarm/deployments/run-1/helper.json\n",
                dir.join("bin/openswarm-lifecycle-helper").display()
            )),
            "the helper accepts exactly one positional config path: {helper}"
        );
        assert!(
            helper.contains("User=root") &&
                helper.contains("PrivateDevices=no") &&
                helper.contains("CAP_SYS_ADMIN")
        );
        assert!(!helper.contains("~@privileged"), "the jailer keeps the privileged syscalls");
        assert!(helper.contains("AmbientCapabilities=CAP_SETUID\n"));
        for required in [
            "ProtectProc=default\n",
            "ProcSubset=all\n",
            "UMask=0022\n",
            "RestrictAddressFamilies=AF_UNIX AF_NETLINK\n",
            "CAP_SYS_PTRACE",
            "CAP_SETPCAP",
            "seccomp pidfd_getfd",
            "/srv/osw/run-1",
            "/var/lib/openswarm-lifecycle",
            "/run/netns",
            "/run/openswarm-kvm-pit.lock",
        ] {
            assert!(helper.contains(required), "helper needs {required}: {helper}");
        }
        assert!(edge.contains("ProtectProc=invisible\nProcSubset=pid\n"));
        for required in [
            "d /srv/osw/run-1 0700 root root - -",
            "d /var/lib/openswarm-lifecycle 0700 root root - -",
            "d /run/netns 0755 root root - -",
            "f /run/openswarm-kvm-pit.lock 0600 root root - -",
        ] {
            assert!(p.tmpfiles.contains(required), "missing helper prerequisite {required}");
        }
        let world = &p.units.iter().find(|(n, _)| n == "openswarm-run-1-world.service").unwrap().1;
        assert!(
            world.contains(
                "world registered --deployment /etc/openswarm/deployments/run-1
"
            ),
            "{world}"
        );
        assert!(world.contains(
            "RestrictAddressFamilies=AF_UNIX
"
        ));
        let witness =
            &p.units.iter().find(|(n, _)| n == "openswarm-run-1-witness.service").unwrap().1;
        assert!(witness.contains("ReadOnlyPaths=/var/lib/openswarm/run-1/evidence\n"));
        let exec = witness.lines().find(|l| l.starts_with("ExecStart=")).unwrap();
        for want in [
            "--profile native --run-id run-1 --run-dir /var/lib/openswarm/run-1/witness --evidence-dir /var/lib/openswarm/run-1/evidence --registration /etc/openswarm/deployments/run-1/witness.json",
            "--world-socket /run/openswarm/run-1/witness-input/witness-input.sock --coordinator-socket /run/openswarm/run-1/witness-verify/witness-verify.sock --observer-socket /run/openswarm/run-1/witness-observe/witness-observe.sock --replay-socket /run/openswarm/run-1/world-replay/world-replay.sock",
            "--role-uids coordinator=2001,edge=2002,world=2003,gateway=2004,witness=2005,observer=2006",
            "--shutdown-bound 10",
        ] {
            assert!(exec.contains(want), "{exec}");
        }
        assert!(
            exec.contains("--world-group 20") &&
                exec.contains("--coordinator-group 20") &&
                exec.contains("--observer-group 20"),
            "{exec}"
        );
        assert!(witness.contains("User=openswarm-witness"));
        let slice = &p.units.iter().find(|(n, _)| n == "openswarm-run-1-world.slice").unwrap().1;
        assert!(
            slice.contains("MemoryMax=1024M") &&
                slice.contains("CPUQuota=100%") &&
                slice.contains("TasksMax=128"),
            "{slice}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn public_bodies_only_with_record_bodies_and_archiving() {
        // RM-0006 R2 A9-BODIES: the gateway's byte copy of bodies.jsonl is a public file only
        // when the spec records bodies and archives the run; otherwise public/ is as before
        let file = "f /var/lib/openswarm/run-1/public/bodies.jsonl 0644 openswarm-gateway openswarm-gateway - -";
        let gateway_rw = |p: &Plan| {
            p.units
                .iter()
                .find(|(n, _)| n == "openswarm-run-1-gateway.service")
                .unwrap()
                .1
                .lines()
                .find(|l| l.starts_with("ReadWritePaths="))
                .unwrap()
                .to_string()
        };
        let (dir, base) = planned("bodies-off");
        assert!(!base.layout.public_bodies && !base.tmpfiles.contains("bodies.jsonl"));
        assert!(!gateway_rw(&base).contains("bodies.jsonl"));
        std::fs::remove_dir_all(dir).unwrap();
        for (record, archive, on) in
            [(true, true, true), (true, false, false), (false, true, false)]
        {
            let tag = format!("bodies-{record}-{archive}");
            let (dir, input, _) = fixture::scratch(&tag);
            let spec =
                fixture::SPEC.replace(
                    "mode = \"mock\"\n",
                    &format!("mode = \"mock\"\nrecord_bodies = {record}\n"),
                ) + &format!("[archive]\nenabled = {archive}\nurl = \"https://a.example/v1\"\n");
            std::fs::write(dir.join("spec.toml"), &spec).unwrap();
            let digests = hash_artifacts(&input, false).unwrap();
            let admission = load_admission(&input.admission).unwrap();
            let p = plan(input, spec.into_bytes(), digests, admission).unwrap();
            assert_eq!(p.layout.public_bodies, on, "{tag}");
            assert_eq!(p.tmpfiles.contains(file), on, "{tag}: {}", p.tmpfiles);
            let rw = gateway_rw(&p);
            assert_eq!(
                rw.contains("/var/lib/openswarm/run-1/public/bodies.jsonl"),
                on,
                "{tag}: {rw}"
            );
            assert!(rw.contains("/var/lib/openswarm/run-1/public/calls.jsonl"), "{rw}");
            // the gateway learns record_bodies from its config; the file decides publication
            assert_eq!(p.configs["gateway.json"]["record_bodies"], record, "{tag}");
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn tmpfiles_accounts_and_configs() {
        let (dir, p) = planned("tmpfiles");
        assert!(
            p.tmpfiles.contains("d /run/openswarm/run-1/lifecycle 0750 root osw-run-1-lc - -"),
            "{}",
            p.tmpfiles
        );
        assert_eq!(
            p.tmpfiles.matches("/run/openswarm/run-1/lifecycle ").count(),
            1,
            "one helper socket directory"
        );
        assert!(
            p.tmpfiles
                .contains("d /run/openswarm/run-1/world 0750 openswarm-world osw-run-1-wd - -"),
            "{}",
            p.tmpfiles
        );
        assert!(!p.tmpfiles.contains("/run/openswarm/run-1/world-control"));
        assert!(p.tmpfiles.contains(
            "d /run/openswarm/run-1/world-replay 0700 openswarm-witness openswarm-witness - -"
        ));
        assert!(p
            .tmpfiles
            .contains("d /run/openswarm/run-1/edge-slot-2 0700 openswarm-edge openswarm-edge - -"));
        assert!(p.tmpfiles.contains(
            "d /run/openswarm/run-1/witness-observe 0750 openswarm-witness osw-run-1-wo - -"
        ));
        assert!(accounts_text(&p).contains("member osw-run-1-wo openswarm-observer\n"));
        assert!(p
            .tmpfiles
            .contains("d /var/lib/openswarm/run-1/evidence 0750 root openswarm-witness - -"));
        assert!(
            !p.tmpfiles.contains("/evidence/receipts"),
            "the helper creates receipts/ itself (0750 root:witness)"
        );
        assert!(p.tmpfiles.contains("d /var/lib/openswarm/run-1/secrets 0711 root root - -"));
        let text = accounts_text(&p);
        assert!(text.contains("user openswarm-controller 2001 openswarm-controller 2001\n"));
        // per-run groups start above the reserved ids (2009 is the checkpointer's): the two live
        // API groups first, then the world directory and the endpoint groups
        assert!(
            text.contains("group osw-run-1-lv 2010\n") &&
                text.contains("group osw-run-1-pv 2011\n") &&
                text.contains("group osw-run-1-wd 2012\n") &&
                text.contains("group osw-run-1-wa 2013\n"),
            "{text}"
        );
        assert!(
            text.contains("user openswarm-collector 2007 openswarm-collector 2007\n") &&
                text.contains("user openswarm-provider 2008 openswarm-provider 2008\n") &&
                text.contains("member osw-run-1-lv openswarm-provider\n") &&
                text.contains("member osw-run-1-pv openswarm-controller\n"),
            "{text}"
        );
        // the approved projections: root's directory, each file its writer's, the world's own
        // subdirectory; the collector's and provider's directories
        for line in [
            "d /var/lib/openswarm/run-1/public 0755 root root - -",
            "d /var/lib/openswarm/run-1/public/world 0755 openswarm-world openswarm-world - -",
            "f /var/lib/openswarm/run-1/public/lifecycle.jsonl 0644 root root - -",
            "f /var/lib/openswarm/run-1/public/plan.json 0644 openswarm-controller openswarm-controller - -",
            "f /var/lib/openswarm/run-1/public/seal.json 0644 openswarm-controller openswarm-controller - -",
            "f /var/lib/openswarm/run-1/public/calls.jsonl 0644 openswarm-gateway openswarm-gateway - -",
            "f /var/lib/openswarm/run-1/public/access.jsonl 0644 openswarm-edge openswarm-edge - -",
            "f /var/lib/openswarm/run-1/public/world/actions.jsonl 0644 openswarm-witness openswarm-witness - -",
            "d /var/lib/openswarm/run-1/live 2750 openswarm-collector osw-run-1-lv - -",
            "d /var/lib/openswarm/run-1/archive 2750 openswarm-collector osw-run-1-lv - -",
            "d /var/lib/openswarm/run-1/provider 0750 openswarm-provider osw-run-1-pv - -",
        ] {
            assert!(p.tmpfiles.contains(line), "tmpfiles needs {line}: {}", p.tmpfiles);
        }
        assert_eq!(
            p.helper.public.as_deref(),
            Some(std::path::Path::new("/var/lib/openswarm/run-1/public/lifecycle.jsonl"))
        );
        assert!(text.contains("member osw-run-1-lc openswarm-controller\n"));
        assert!(
            !text.contains(
                "member osw-run-1-ga openswarm-witness
"
            ),
            "the Witness makes no outbound call"
        );
        assert!(
            text.contains(
                "member osw-run-1-ga openswarm-gateway
"
            ) && text.contains(
                "member osw-run-1-wd openswarm-controller
"
            ),
            "{text}"
        );
        assert!(!text.contains("member osw-run-1-lc openswarm-edge"));
        let edge = &p.configs["edge.json"];
        assert_eq!(
            edge["auth"],
            json!({"profile": "native-linux", "edge_uid": 2002, "edge_gid": 2002, "world_uid": 2003, "gateway_uid": 2004, "relay": "root-helper"})
        );
        assert_eq!(edge["auth"]["edge_gid"], 2002);
        let parsed: openswarm_edge::config::EdgeConfig =
            serde_json::from_value(edge.clone()).expect("the edge accepts the native config");
        assert!(parsed.agents.iter().all(|a| a.tcp.is_none() && a.unix.is_some()));
        assert_eq!(edge["secret_file"], json!("/var/lib/openswarm/run-1/secrets/tag.edge"));
        let gw = &p.configs["gateway.json"];
        assert_eq!(gw["mode"], "mock");
        assert_eq!(gw["secrets"], json!({"policy": "native", "gid": 2004}));
        assert_eq!(
            gw["peers"],
            json!({"profile": "native", "edge_uid": 2002, "coordinator_uid": 2001, "witness_uid": 2005})
        );
        assert!(gw.get("key_file").is_none(), "mock needs no key");
        assert_eq!(p.configs["world.json"]["agents"], json!(["agent-1", "agent-2"]));
        // The Witness's agent allowlist: every registered agent recipe digest, distinct, lowercase
        // hex, and never a world recipe.
        let w = &p.configs["witness.json"];
        let allow: Vec<&str> =
            w["agent_recipes"].as_array().unwrap().iter().map(|v| v.as_str().unwrap()).collect();
        let mut expected: Vec<String> = p
            .descriptor
            .recipes
            .iter()
            .filter(|(_, r)| r.role == RecipeRole::Agent)
            .map(|(k, _)| k.as_str().trim_start_matches("sha256:").to_owned())
            .collect();
        expected.sort();
        assert_eq!(allow, expected.iter().map(String::as_str).collect::<Vec<_>>());
        assert_eq!(allow.len(), 2);
        let mut sorted = allow.clone();
        sorted.sort();
        sorted.dedup();
        assert_eq!(sorted, allow);
        for a in &allow {
            assert_eq!(a.len(), 64);
            assert!(a.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()), "{a}");
            assert_ne!(*a, w["live_recipe"].as_str().unwrap());
            assert_ne!(*a, w["replay_recipe"].as_str().unwrap());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dry_run_writes_everything_but_secrets() {
        let (dir, p) = planned("dry");
        let out = dir.join("out");
        let written = write_dry_run(&p, &out).unwrap();
        assert!(written
            .iter()
            .any(|w| w.ends_with("etc/openswarm/deployments/run-1/deployment.json")));
        assert!(written.iter().any(|w| w.ends_with("etc/openswarm/deployments/run-1/helper.json")));
        assert!(written
            .iter()
            .any(|w| w.ends_with("etc/openswarm/deployments/run-1/admission.json")));
        assert!(written
            .iter()
            .any(|w| w.ends_with("etc/systemd/system/user-2001.slice.d/openswarm-run-1.conf")));
        assert!(written.iter().any(|w| w.ends_with("etc/security/limits.d/openswarm-run-1.conf")));
        assert!(!written.iter().any(|w| w.ends_with("openswarm-run-1-coordinator.slice")));
        assert!(!written.iter().any(|w| w.ends_with("openswarm-run-1-coordinator.service")));
        assert!(written
            .iter()
            .any(|w| w.ends_with("etc/systemd/system/openswarm-run-1-witness.service")));
        assert!(written.iter().any(|w| w.ends_with("etc/tmpfiles.d/openswarm-run-1.conf")));
        assert!(!written.iter().any(|w| w.to_string_lossy().contains("secrets")));
        let descriptor = out.join("etc/openswarm/deployments/run-1/deployment.json");
        assert_eq!(std::fs::metadata(&descriptor).unwrap().mode() & 0o777, 0o600);
        let read = Descriptor::read(&descriptor, super::super::descriptor::FileTrust::Development)
            .unwrap();
        assert_eq!(read.descriptor, p.descriptor);
        let helper: Config = serde_json::from_slice(
            &std::fs::read(out.join("etc/openswarm/deployments/run-1/helper.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            helper.digest().unwrap(),
            p.helper.digest().unwrap(),
            "the written helper.json has the registered digest"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn register_refuses_nonroot_before_touching_anything() {
        let (dir, p) = planned("nonroot");
        let r = register(&p, 1000);
        if cfg!(target_os = "linux") {
            assert!(matches!(r, Err(RegisterError::NotRoot(1000))));
        } else {
            assert!(matches!(r, Err(RegisterError::Platform(_))));
        }
        assert!(!Path::new("/etc/openswarm/deployments/run-1").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn mkdir_chain_sets_explicit_modes() {
        let dir = std::env::temp_dir().join(format!("osw-mkdir-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let leaf = dir.join("a/b/c");
        mkdir_chain(&leaf, 0o711).unwrap();
        assert_eq!(std::fs::metadata(dir.join("a")).unwrap().mode() & 0o777, 0o755);
        assert_eq!(std::fs::metadata(dir.join("a/b")).unwrap().mode() & 0o777, 0o755);
        assert_eq!(std::fs::metadata(&leaf).unwrap().mode() & 0o777, 0o711);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn warm_plan(
        tag: &str,
        warm: Option<WarmScope>,
        templated: bool,
    ) -> (PathBuf, Result<Plan, RegisterError>) {
        let (dir, mut input, spec) = scratch(tag);
        input.warm = warm;
        let digests = hash_artifacts(&input, false).unwrap();
        (dir, plan(input, spec, digests, admitted_full(2, 1, templated)))
    }

    #[test]
    fn warm_is_off_unless_registered_and_a_cold_registration_is_unchanged() {
        // without the option nothing warm appears, even under a plan that charges warm
        let (dir, p) = warm_plan("warm-off", None, true);
        let p = p.unwrap();
        assert!(p.helper.templates.is_none());
        assert!(p.descriptor.recipes.values().all(|r| !r.warm));
        assert!(p.helper.recipes.iter().all(|r| !r.settings.contains_key("bind_wait_s")));
        let text = String::from_utf8(serde_json::to_vec(&p.descriptor).unwrap()).unwrap();
        assert!(!text.contains("\"warm\""), "a cold descriptor gains no key");
        // the input's TOML form is unchanged too
        assert!(!toml::to_string(&p.input).unwrap().lines().any(|l| l.starts_with("warm")));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn warm_agents_lists_one_on_demand_template_bound_to_the_registered_artifacts() {
        let (dir, p) = warm_plan("warm-on", Some(WarmScope::Agents), true);
        let p = p.unwrap();
        let t = p.helper.templates.as_ref().expect("templates listed");
        assert_eq!(t.pool.max_warm, 0, "on-demand restore only");
        assert_eq!(t.templates.len(), 1);
        let entry = &t.templates[0];
        let agents: Vec<_> =
            p.helper.recipes.iter().filter(|r| r.role == lifecycle::Role::Agent).collect();
        for r in &agents {
            assert_eq!(r.settings["bind_wait_s"], t.pool.bind_wait_s.to_string());
            assert_eq!(r.settings["bind_retry_ms"], t.pool.bind_retry_ms.to_string());
            let d = openswarm_lifecycle::templates::recipe_limits_digest(
                &serde_json::to_value(r).unwrap(),
            )
            .unwrap();
            assert_eq!(d, entry.recipe_limits_digest);
            assert_eq!(r.rootfs.sha256.as_str(), entry.image_digest);
        }
        assert_eq!(entry.kernel_digest, p.helper.kernel.sha256.as_str());
        assert_eq!(entry.vmm_digest, p.helper.firecracker.sha256.as_str());
        assert_eq!(entry.jailer_digest, p.helper.jailer.sha256.as_str());
        // world recipes are never templated or bound-wait configured
        for r in p.helper.recipes.iter().filter(|r| r.role != lifecycle::Role::Agent) {
            assert!(!r.settings.contains_key("bind_wait_s"));
        }
        for r in p.descriptor.recipes.values() {
            assert_eq!(r.warm, r.role == RecipeRole::Agent);
        }
        p.descriptor.validate().unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn warm_refuses_worlds_an_uncharged_plan_and_a_conflicting_bind_setting() {
        let (dir, p) = warm_plan("warm-worlds", Some(WarmScope::Worlds), true);
        assert!(matches!(p, Err(RegisterError::Helper(m)) if m.contains("world image")));
        let _ = std::fs::remove_dir_all(dir);
        // C8 did not charge the template: the helper's own validation refuses
        let (dir, p) = warm_plan("warm-uncharged", Some(WarmScope::Agents), false);
        assert!(matches!(p, Err(RegisterError::Helper(m)) if m.contains("does not charge")));
        let _ = std::fs::remove_dir_all(dir);
        let (dir, mut input, spec) = scratch("warm-conflict");
        input.warm = Some(WarmScope::Agents);
        input.agent_limits.insert("bind_wait_s".into(), "30".into());
        let digests = hash_artifacts(&input, false).unwrap();
        let p = plan(input, spec, digests, admitted_full(2, 1, true));
        assert!(matches!(p, Err(RegisterError::Helper(m)) if m.contains("bind_wait_s")));
        let _ = std::fs::remove_dir_all(dir);
        // the option parses only as a known scope
        let (dir, _, _) = scratch("warm-parse");
        let text = input_toml(&dir);
        assert_eq!(
            parse_input(&format!("warm = \"agents\"\n{text}")).unwrap().warm,
            Some(WarmScope::Agents)
        );
        assert!(parse_input(&format!("warm = true\n{text}")).is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_descriptor_refuses_a_warm_world_recipe() {
        let (dir, mut p) = warm_plan("warm-desc", Some(WarmScope::Agents), true);
        let p = p.as_mut().unwrap();
        let world =
            p.descriptor.recipes.values_mut().find(|r| r.role != RecipeRole::Agent).unwrap();
        world.warm = true;
        assert!(p.descriptor.validate().is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A world manifest with a JSON null (mapnet's `contentSeed` default) survives the TOML
    /// registration.
    #[test]
    fn a_world_manifest_with_a_null_round_trips_through_toml() {
        let (_dir, mut input, _spec) = scratch("manifest-null");
        let manifest =
            json!({"api": 2, "entry": "task:MapNet", "params": {"contentSeed": {"default": null}}});
        input.world.manifest = Some(manifest.clone());
        let text = toml::to_string_pretty(&input)
            .expect("TOML has no null: the manifest travels as JSON text");
        let back: Input = toml::from_str(&text).unwrap();
        assert_eq!(back.world.manifest, Some(manifest));
    }

    /// The lifetime defaults registration emits: 24 h on both world recipes, and the spec's default
    /// on agents.
    #[test]
    fn registration_emits_generous_guest_lifetimes() {
        let (_dir, input, spec) = scratch("lifetime");
        let digests = hash_artifacts(&input, false).unwrap();
        let admission = load_admission(&input.admission).unwrap();
        let p = plan(input, spec, digests, admission).unwrap();
        for r in &p.helper.recipes {
            assert_eq!(
                r.settings.get("episode_timeout_s").map(String::as_str),
                Some("86400"),
                "{}",
                r.participant
            );
        }
    }

    /// A real world drive for the tests: mapnet's catalog world, packed and encoded.
    pub fn mapnet_drive(dir: &Path) -> (PathBuf, WorldBundle, Vec<u8>) {
        let world = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../worlds/mapnet/world");
        let (doc, _) = crate::project::pack_dir(&world).unwrap();
        let bytes = openswarm_bundle::drive::encode(&doc).unwrap();
        let path = dir.join("world.drive");
        std::fs::write(&path, &bytes).unwrap();
        let b = WorldBundle {
            bundle_sha256: openswarm_bundle::drive::sha256(&doc),
            entry: "task:MapNet".into(),
            drive_sha256: openswarm_bundle::drive::sha256(&bytes),
            drive: path.clone(),
        };
        (path, b, bytes)
    }

    /// A catalog world (`src/worlds/<family>/world`) registers as a per-run drive
    /// (WORLD_DRIVES.md): both world recipes carry the registry's copy, its pins and entry instead
    /// of a built-in name, agents carry nothing, the descriptor lists it, the helper stages it
    /// only from the registry's `world/` directory, and `witness.json` gains no key.
    #[test]
    fn a_custom_world_registers_its_drive_on_both_world_recipes() {
        let (dir, mut input, spec) = scratch("bundle");
        let spec = String::from_utf8(spec)
            .unwrap()
            .replace("name = \"market\"", "name = \"task.py:MapNet\"")
            .into_bytes();
        let (_, b, bytes) = mapnet_drive(&dir);
        input.world.bundle = Some(b.clone());
        let input = parse_input(&toml::to_string_pretty(&input).unwrap()).unwrap();
        let digests = hash_artifacts(&input, false).unwrap();
        let admission = load_admission(&input.admission).unwrap();
        let p = plan(input.clone(), spec.clone(), digests.clone(), admission.clone()).unwrap();
        p.helper.validate().unwrap();
        let registry = input.paths.root.join("deployments").join(&input.run_id).join("world");
        assert_eq!(p.helper.world_dir.as_deref(), Some(registry.as_path()));
        assert_ne!(p.helper.world_dir.as_ref(), Some(&p.helper.artifact_dir));
        for r in &p.helper.recipes[2..] {
            let a = r.bundle.as_ref().expect("a world recipe carries the drive");
            assert_eq!(
                (a.file.as_str(), a.sha256.as_str()),
                (WORLD_DRIVE_FILE, b.drive_sha256.as_str())
            );
            assert_eq!(a.max_bytes, MAX_WORLD_DRIVE_BYTES);
            assert_eq!(r.settings["bundle_sha256"], b.bundle_sha256);
            assert_eq!(r.settings["drive_sha256"], b.drive_sha256);
            assert_eq!(r.settings["entry"], "task:MapNet");
            assert_eq!(r.settings["bundle_mib"], "1", "the tmpfs fits the world guest's budget");
            assert!(!r.settings.contains_key("world"), "a bundle world names no built-in");
        }
        assert!(p.helper.recipes[..2].iter().all(|r| r.bundle.is_none()));
        assert!(p.helper.recipes[..2].iter().all(|r| !r.settings.contains_key("drive_sha256")));
        // the manifest is the drive's, the descriptor lists the registry copy
        assert_eq!(p.input.world.manifest.as_ref().unwrap()["entry"], "task:MapNet");
        assert_eq!(p.descriptor.world_manifest, p.input.world.manifest);
        let listed = &p.descriptor.artifacts[WORLD_DRIVE_ARTIFACT];
        assert_eq!(listed.path, registry.join(WORLD_DRIVE_FILE));
        assert_eq!(listed.sha256.as_str(), format!("sha256:{}", b.drive_sha256));
        assert_eq!(p.world_drive.as_deref(), Some(&bytes[..]));
        assert!(files(&p)
            .iter()
            .any(|(path, data)| *path == registry.join(WORLD_DRIVE_FILE) && *data == bytes));
        // the Witness binds the document digest and helper_config only: no new key
        let witness = p.configs["witness.json"].as_object().unwrap();
        assert_eq!(witness["bundle_sha256"], json!(b.bundle_sha256));
        assert!(!witness.contains_key("drive_sha256"));

        // a swapped drive (another world's bytes at the prepared path) is refused
        let other = crate::project::pack_dir(
            &Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../worlds/pixels/world"),
        )
        .unwrap()
        .0;
        let swapped = openswarm_bundle::drive::encode(&other).unwrap();
        let e = plan_with_drive(
            input.clone(),
            spec.clone(),
            digests.clone(),
            admission.clone(),
            Some(swapped),
        )
        .unwrap_err()
        .to_string();
        assert!(e.contains("is not the prepared"), "{e}");
        // the declared document digest or entry differs from the drive's
        let mut wrong = input.clone();
        wrong.world.bundle.as_mut().unwrap().bundle_sha256 = "ab".repeat(32);
        let e = plan_with_drive(
            wrong,
            spec.clone(),
            digests.clone(),
            admission.clone(),
            Some(bytes.clone()),
        )
        .unwrap_err()
        .to_string();
        assert!(e.contains("digest and entry"), "{e}");
        // a registration manifest that is not the drive's
        let mut forged = input.clone();
        forged.world.manifest =
            Some(json!({"name":"mapnet","entry":"task:MapNet","api":2,"params":{}}));
        let e =
            plan_with_drive(forged, spec, digests, admission, Some(bytes)).unwrap_err().to_string();
        assert!(e.contains("differs from the registered drive"), "{e}");
        // an oversized drive is refused before it is read
        let big = dir.join("big.drive");
        std::fs::write(&big, vec![0u8; MAX_WORLD_DRIVE_BYTES as usize + 1]).unwrap();
        let e = read_world_drive(&big, false).unwrap_err().to_string();
        assert!(e.contains("larger than"), "{e}");
        // never through a symlink
        let link = dir.join("link.drive");
        std::os::unix::fs::symlink(&b.drive, &link).unwrap();
        assert!(read_world_drive(&link, false).is_err());

        let refused = |edit: &dyn Fn(&mut Input)| {
            let mut i = input.clone();
            edit(&mut i);
            parse_input(&toml::to_string_pretty(&i).unwrap()).unwrap_err().to_string()
        };
        // a kit carrying a world, a relative drive path, half-formed pins
        let e = refused(&|i| {
            i.artifacts.insert(WORLD_BUNDLE.into(), dir.join("bin").join("openswarm"));
        });
        assert!(e.contains("kits carry no world"), "{e}");
        let e = refused(&|i| i.world.bundle.as_mut().unwrap().drive = "world.drive".into());
        assert!(e.contains("absolute"), "{e}");
        let e = refused(&|i| i.world.bundle.as_mut().unwrap().entry = "task.py:MapNet".into());
        assert!(e.contains("module:Class"), "{e}");
        let e = refused(&|i| i.world.bundle.as_mut().unwrap().drive_sha256 = "AB".repeat(32));
        assert!(e.contains("64 lowercase hex"), "{e}");
        let _ = std::fs::remove_dir_all(dir);
    }
}
