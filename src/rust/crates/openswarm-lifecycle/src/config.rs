//! Frozen root registration. These filesystem paths never appear in requests.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{
    fs::{root_uid, Directory},
    protocol::{PublicRecipe, RecipeDigest, Role},
};

/// A root-approved file relative to the registered artifact directory.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Artifact {
    pub file: String,
    pub sha256: RecipeDigest,
    /// Hard limit checked before opening/allocating and while copying.
    pub max_bytes: u64,
}

/// One infrastructure-selected upstream socket for this VM's only relay.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SocketSlot {
    pub path: PathBuf,
    pub uid: u32,
}

/// A participant recipe fixed by the privileged operator before helper startup.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Recipe {
    pub participant: String,
    pub role: Role,
    pub cpus: u32,
    pub memory_mib: u32,
    pub settings: BTreeMap<String, String>,
    pub rootfs: Artifact,
    /// Optional registered world bundle drive; always a private read-only copy.
    pub bundle: Option<Artifact>,
    /// Fixed by role: agents use 4000 and worlds use 4002.
    pub upstream_port: u32,
    /// Worlds accept exactly one authenticated VMM connection for their lifetime.
    pub single_connection: bool,
    /// Image-build digest of the guest root launch manifest.
    pub launches_digest: RecipeDigest,
    pub upstream: SocketSlot,
}

impl Recipe {
    pub(crate) fn validate_role(&self) -> Result<()> {
        let setting = |key: &str| self.settings.get(key).map(String::as_str);
        if self.role == Role::Template {
            // Templates come only from the root `templates` list, built by the helper itself.
            bail!("a client recipe cannot carry the template role");
        }
        if self.role == Role::Agent {
            if self.bundle.is_some() ||
                self.upstream_port != openswarm_proto::VSOCK_EDGE_PORT ||
                self.single_connection ||
                setting("role").is_some_and(|value| value != "agent") ||
                setting("world").is_some() ||
                setting("bundle_sha256").is_some() ||
                setting("drive_sha256").is_some()
            {
                bail!("agent recipe has world authority");
            }
            return Ok(());
        }
        let expected = if self.role == Role::LiveWorld { "world" } else { "world-replay" };
        if self.upstream_port != openswarm_proto::VSOCK_WORLD_PORT ||
            !self.single_connection ||
            setting("role") != Some(expected) ||
            self.cpus != 1 ||
            self.memory_mib != 512 ||
            !setting("python_sha256").is_some_and(canonical_sha256) ||
            !setting("sdk_sha256").is_some_and(canonical_sha256)
        {
            bail!("world role, resource, identity or relay mismatch");
        }
        match (&self.bundle, setting("world"), setting("bundle_sha256")) {
            (Some(bundle), None, Some(digest)) if canonical_sha256(digest) => {
                validate_artifact(bundle)?;
                if bundle.max_bytes > openswarm_bundle::drive::MAX_WORLD_DRIVE as u64 {
                    bail!("world drive exceeds MAX_WORLD_DRIVE");
                }
                // the guest checks the whole drive against this setting before decoding it, so
                // it must be the very pin the helper stages and attaches (WORLD_DRIVES.md)
                if setting("drive_sha256") != Some(bundle.sha256.as_str()) {
                    bail!("world drive_sha256 setting differs from the registered drive");
                }
            }
            (None, Some(world), None)
                if openswarm_sandbox::valid_agent(world) &&
                    !world.contains('/') &&
                    setting("drive_sha256").is_none() => {}
            _ => bail!("world requires exactly one registered builtin or bundle identity"),
        }
        Ok(())
    }
}

pub(crate) fn canonical_sha256(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// The most guests one registration may hold (recipes, `limits.guests`, warm pool): a 100-agent arm
/// is 102 VMs with its live and replay worlds; 64 refused it (2026-10-15), and 500-agent arms
/// follow.
pub const MAX_GUESTS: usize = 1024;

/// Limits apply over the entire retained run, including completed requests.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Limits {
    pub guests: usize,
    pub concurrent_starts: usize,
    pub requests: usize,
    pub facts_per_guest: usize,
    pub fact_bytes_per_guest: usize,
    pub fact_bytes_total: usize,
}

impl Limits {
    /// Hard bytes per guest in each of the two immutable receipt streams.
    /// Includes serialized fact budget, bounded per-event status overhead and lifecycle receipts.
    pub fn history_bytes_per_guest(&self) -> Result<u64> {
        u64::try_from(self.fact_bytes_per_guest)?
            .checked_add(
                u64::try_from(self.facts_per_guest)?
                    .checked_mul(2048)
                    .context("history count overflow")?,
            )
            .and_then(|v| v.checked_add(512 * 1024))
            .context("history byte overflow")
    }
}

/// Registration supplied only through a root-owned configuration file.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub protocol: String,
    pub run: String,
    pub coordinator_uid: u32,
    /// Registered lifecycle endpoint group (`lc`): the group of control.sock and stop.sock.
    /// Filesystem reachability only, never authority: callers are still authorized solely by
    /// SO_PEERCRED UID == `coordinator_uid`. Required, nonzero, and never assumed equal to any
    /// UID.
    pub endpoint_gid: u32,
    pub service_uids: Vec<u32>,
    pub witness_uid: u32,
    pub witness_gid: u32,
    /// Root-owned parent. Helper creates control.sock and stop.sock here.
    pub socket_dir: PathBuf,
    /// Root-owned private state parent; one run lock is retained for helper lifetime.
    pub state_dir: PathBuf,
    /// Root-owned parent; helper creates witness-readable immutable receipts.
    pub evidence_dir: PathBuf,
    /// The run's `public/lifecycle.jsonl` (LIVE_API N1), pre-created by registration, root-owned:
    /// one line per receipt as it commits, with the helper's wall clock, the recipe's participant
    /// and the fact without guest text. Written through a bounded thread, never waited on, never
    /// read back; a receipt is durable whether or not its line was written. Absent from a
    /// registration without native publication, so such a config's digest is unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub public: Option<PathBuf>,
    pub artifact_dir: PathBuf,
    /// Root-owned per-run registry directory holding the custom world's drive
    /// (`src/docs/WORLD_DRIVES.md`): world recipes' `bundle` names a file here, never in
    /// `artifact_dir`. Absent without a custom world, so such a config's digest is unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub world_dir: Option<PathBuf>,
    pub jail_base: PathBuf,
    pub firecracker: Artifact,
    pub jailer: Artifact,
    pub kernel: Artifact,
    pub ip: Artifact,
    /// Complete root-selected admission result; missing plans always refuse native loading.
    pub admission: Option<openswarm_admission::AdmittedPlan>,
    pub limits: Limits,
    pub recipes: Vec<Recipe>,
    /// Root-enumerated warm templates and pool policy (`docs/RUST_SNAPSHOTS.md` §1, §3). Absent
    /// from a cold configuration's JSON, so a cold `Config::digest` (and every recipe digest bound
    /// to it) is the one registered before warm templates existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub templates: Option<crate::templates::TemplatesConfig>,
    /// Development-only fault injection for lifecycle campaigns (product roadmap S8). Absent from
    /// an ordinary configuration's JSON, so its digest is unchanged; refused unless the admitted
    /// plan is a development admission.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub faults: Option<Faults>,
}

/// Injected faults, each naming agent recipes by participant. Every fault keeps the helper's own
/// bounds and cleanup in play: a slow start waits before the VMM exists and is cancellable; a
/// stalled guest's facts stop being read after its first fact (the guest blocks on vsock and the
/// controller's ready or watch deadline fires); a failed stop refuses the guest's first cleanup
/// before touching anything, so a retry must finish it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Faults {
    #[serde(default)]
    pub slow_start: Vec<String>,
    /// How long a slow start waits, at most one hour.
    #[serde(default)]
    pub slow_start_ms: u64,
    #[serde(default)]
    pub stall_facts: Vec<String>,
    #[serde(default)]
    pub fail_stop: Vec<String>,
}

/// What one guest is subjected to (from [`Faults`], by participant).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct GuestFaults {
    pub slow_start: Option<std::time::Duration>,
    pub stall_facts: bool,
    pub fail_stop: bool,
}

impl Faults {
    pub(crate) fn for_participant(&self, participant: &str) -> GuestFaults {
        let named = |list: &[String]| list.iter().any(|p| p == participant);
        GuestFaults {
            slow_start: named(&self.slow_start)
                .then(|| std::time::Duration::from_millis(self.slow_start_ms)),
            stall_facts: named(&self.stall_facts),
            fail_stop: named(&self.fail_stop),
        }
    }

    fn validate(&self, recipes: &[Recipe], development: bool) -> Result<()> {
        if !development {
            bail!("fault injection is refused outside a development admission");
        }
        if self.slow_start_ms > 3_600_000 ||
            (self.slow_start.is_empty() != (self.slow_start_ms == 0))
        {
            bail!("slow_start needs both participants and slow_start_ms (at most one hour)");
        }
        for name in self.slow_start.iter().chain(&self.stall_facts).chain(&self.fail_stop) {
            if !recipes.iter().any(|r| r.role == Role::Agent && &r.participant == name) {
                bail!("fault names {name:?}, which is not a registered agent");
            }
        }
        Ok(())
    }
}

impl Config {
    /// Load only on Linux as root through a bounded, no-follow descriptor walk.
    pub fn load(path: &Path) -> Result<Self> {
        if !cfg!(target_os = "linux") || root_uid() != 0 {
            bail!("native lifecycle helper requires Linux root");
        }
        let parent = Directory::root(path.parent().context("configuration parent")?)?;
        let config: Self = parent.read_json(
            path.file_name().and_then(|n| n.to_str()).context("configuration name")?,
            1024 * 1024,
        )?;
        config.validate()?;
        Ok(config)
    }

    /// C8 must charge a templated recipe's warm disk like any guest file (§1 "Bounds", §3):
    /// `template_store` (16 MiB state + guest memory, once per listed template) and, per clone,
    /// `snapshot_memory` + `snapshot_state`. CPU, memory, pids and fds of the template VM and each
    /// clone are the recipe's own admitted guest limits (both start through `start_admitted`).
    pub(crate) fn check_template_charges(&self, recipe: &Recipe) -> Result<()> {
        let plan = self.admission.as_ref().context("warm templates need an admission plan")?;
        let role = if matches!(recipe.role, Role::Agent | Role::Template) {
            openswarm_admission::GuestRole::Agent
        } else {
            openswarm_admission::GuestRole::World
        };
        let limits = openswarm_admission::limits_for(plan, role);
        let memory = u64::from(recipe.memory_mib) << 20;
        let state = openswarm_sandbox::snapshot::STATE_MAX;
        for (name, bytes) in [
            ("template_store", memory + state),
            ("snapshot_memory", memory),
            ("snapshot_state", state),
        ] {
            if limits
                .disk
                .host_files
                .iter()
                .find(|f| f.name == name)
                .is_none_or(|f| f.cap_bytes < bytes)
            {
                bail!(
                    "admission plan does not charge {name} ({bytes} bytes) for a templated recipe"
                );
            }
        }
        Ok(())
    }

    /// A world drive is staged only from the run's own world directory (`WORLD_DRIVES.md`), and
    /// that directory exists only for a run with one; it is never the kit's artifact directory.
    pub(crate) fn check_world_dir(&self) -> Result<()> {
        if self.recipes.iter().any(|recipe| recipe.bundle.is_some()) != self.world_dir.is_some() {
            bail!("world bundle needs world_dir, and world_dir needs a world bundle");
        }
        if self.world_dir.as_ref().is_some_and(|d| !d.is_absolute() || *d == self.artifact_dir) {
            bail!("world_dir must be absolute and distinct from artifact_dir");
        }
        Ok(())
    }

    /// Validate authority/capacity without creating resources.
    pub fn validate(&self) -> Result<()> {
        if let Some(templates) = &self.templates {
            templates.validate().map_err(|e| anyhow::anyhow!("{e}"))?;
            // The helper restores on demand; a parked pool would hold guests the planner never
            // admitted, so it is refused until it is charged (RUST_SNAPSHOTS.md §3).
            if templates.pool.max_warm != 0 {
                bail!("pool.max_warm must be 0: parked clones are not admitted by this helper");
            }
            for recipe in &self.recipes {
                let digest = crate::templates::recipe_limits_digest(&serde_json::to_value(recipe)?)
                    .map_err(|e| anyhow::anyhow!("{e}"))?;
                if templates.resolve(&digest, true).is_ok() {
                    crate::templates::check_recipe_bind_settings(&templates.pool, &recipe.settings)
                        .map_err(|e| anyhow::anyhow!("{e}"))?;
                    self.check_template_charges(recipe)?;
                }
            }
        }
        if self.protocol != "openswarm.lifecycle.config.v1" ||
            !openswarm_sandbox::valid_agent(&self.run) ||
            self.run.contains('/')
        {
            bail!("invalid root registration version/run");
        }
        if self.endpoint_gid == 0 {
            bail!("registered lifecycle endpoint group must not be root's group");
        }
        let admitted = self.admission.as_ref().context("registered admission plan required")?;
        if let Some(faults) = &self.faults {
            let development = matches!(
                admitted.mitigation,
                openswarm_admission::MitigationOutcome::Development { .. }
            );
            faults.validate(&self.recipes, development)?;
        }
        for (role, count) in [
            (Role::Agent, admitted.counts.agents),
            (Role::LiveWorld, admitted.counts.live_world_guests),
            (Role::ReplayWorld, admitted.counts.replay_world_guests),
        ] {
            if self.recipes.iter().filter(|recipe| recipe.role == role).count() as u64 !=
                u64::from(count)
            {
                bail!("registered role counts differ from admission");
            }
        }
        let users: BTreeSet<_> = self.service_uids.iter().copied().collect();
        if self.coordinator_uid == 0 ||
            self.coordinator_uid >= openswarm_sandbox::firecracker::UID_BASE ||
            users.len() != self.service_uids.len() ||
            users.iter().any(|uid| *uid >= openswarm_sandbox::firecracker::UID_BASE) ||
            users.contains(&0) ||
            users.contains(&self.coordinator_uid) ||
            !users.contains(&self.witness_uid) ||
            self.witness_gid != self.witness_uid ||
            self.witness_gid == self.coordinator_uid
        {
            bail!("coordinator identity must differ from every registered nonroot service");
        }
        if self.recipes.is_empty() ||
            self.recipes.len() > MAX_GUESTS ||
            !(1..=MAX_GUESTS).contains(&self.limits.guests) ||
            !(1..=8).contains(&self.limits.concurrent_starts) ||
            !(1..=8192).contains(&self.limits.requests) ||
            !(1..=4200).contains(&self.limits.facts_per_guest) ||
            !(1..=16 * 1024 * 1024).contains(&self.limits.fact_bytes_per_guest) ||
            !(1..=256 * 1024 * 1024).contains(&self.limits.fact_bytes_total)
        {
            bail!("root registration limits are outside supported hard bounds");
        }
        let mut participants = BTreeSet::new();
        let mut slots = BTreeSet::new();
        let mut paths = BTreeSet::new();
        for path in [
            &self.socket_dir,
            &self.state_dir,
            &self.evidence_dir,
            &self.artifact_dir,
            &self.jail_base,
        ]
        .into_iter()
        .chain(self.world_dir.as_ref())
        {
            if !path.is_absolute() || !paths.insert(path) {
                bail!("registered directories must be distinct absolute paths");
            }
        }
        self.check_world_dir()?;
        if self.jail_base.as_os_str().len() +
            "/firecracker/os-00000000000000000000000000000000/root/v.sock_4000".len() >
            100
        {
            bail!("registered jail base exceeds Unix socket path bound");
        }
        for artifact in [&self.firecracker, &self.jailer, &self.kernel, &self.ip] {
            validate_artifact(artifact)?;
        }
        for recipe in &self.recipes {
            recipe.validate_role()?;
            if !openswarm_sandbox::valid_agent(&recipe.participant) ||
                !participants.insert(&recipe.participant) ||
                !(1..=32).contains(&recipe.cpus) ||
                !(128..=8192).contains(&recipe.memory_mib) ||
                !users.contains(&recipe.upstream.uid) ||
                !slots.insert(&recipe.upstream.path) ||
                (recipe.role == Role::ReplayWorld && recipe.upstream.uid != self.witness_uid) ||
                (recipe.role == Role::LiveWorld && recipe.upstream.uid == self.witness_uid) ||
                !recipe.upstream.path.is_absolute() ||
                recipe.upstream.path.as_os_str().len() > 100 ||
                recipe.settings.len() > openswarm_sandbox::SETTINGS.len()
            {
                bail!("invalid registered participant/resource/socket slot");
            }
            for (key, value) in &recipe.settings {
                if !openswarm_sandbox::SETTINGS.contains(&key.as_str()) ||
                    value.len() > openswarm_proto::spec::MAX_SETTING_BYTES ||
                    value.bytes().any(|b| b == 0 || b == b'\n' || b == b'\r')
                {
                    bail!("invalid registered guest setting");
                }
            }
            let admitted_role = if matches!(recipe.role, Role::Agent | Role::Template) {
                openswarm_admission::GuestRole::Agent
            } else {
                openswarm_admission::GuestRole::World
            };
            let limits = openswarm_admission::limits_for(admitted, admitted_role);
            if limits.vmm.vcpus != recipe.cpus ||
                limits.vmm.guest_memory_bytes != u64::from(recipe.memory_mib) << 20 ||
                limits.vmm.smt ||
                limits.pids_max > 256 ||
                limits.nofile > 4096
            {
                bail!("registered guest differs from bounded admitted VMM profile");
            }
            validate_artifact(&recipe.rootfs)?;
        }
        self.validate_world_images()
    }

    fn validate_world_images(&self) -> Result<()> {
        for world in self.recipes.iter().filter(|recipe| recipe.role != Role::Agent) {
            if self.recipes.iter().any(|agent| {
                agent.role == Role::Agent && agent.rootfs.sha256 == world.rootfs.sha256
            }) {
                bail!("world recipe uses a registered agent image");
            }
        }
        let live = self.recipes.iter().find(|recipe| recipe.role == Role::LiveWorld);
        let replay = self.recipes.iter().find(|recipe| recipe.role == Role::ReplayWorld);
        if let (Some(live), Some(replay)) = (live, replay) {
            let source = |recipe: &Recipe| {
                (
                    recipe.rootfs.sha256.clone(),
                    recipe.launches_digest.clone(),
                    recipe.bundle.as_ref().map(|artifact| artifact.sha256.clone()),
                    [
                        "world",
                        "bundle_sha256",
                        "drive_sha256",
                        "entry",
                        "python_sha256",
                        "sdk_sha256",
                    ]
                    .map(|key| recipe.settings.get(key).cloned()),
                )
            };
            if source(live) != source(replay) {
                bail!("live and replay world registrations differ");
            }
        }
        Ok(())
    }

    pub fn digest(&self) -> Result<RecipeDigest> {
        Ok(RecipeDigest::from_bytes(Sha256::digest(serde_json::to_vec(self)?).into()))
    }

    pub(crate) fn registered(&self) -> Result<BTreeMap<RecipeDigest, Arc<Recipe>>> {
        self.recipes
            .iter()
            .map(|recipe| Ok((self.public(recipe)?.recipe, Arc::new(recipe.clone()))))
            .collect()
    }

    pub fn public(&self, recipe: &Recipe) -> Result<PublicRecipe> {
        let bound = serde_json::to_vec(&(self.digest()?, recipe))?;
        Ok(PublicRecipe {
            recipe: RecipeDigest::from_bytes(Sha256::digest(bound).into()),
            run: self.run.clone(),
            participant: recipe.participant.clone(),
            role: recipe.role,
            image_sha256: recipe.rootfs.sha256.clone(),
            launches_digest: recipe.launches_digest.clone(),
            settings_sha256: RecipeDigest::from_bytes(
                Sha256::digest(serde_json::to_vec(&recipe.settings)?).into(),
            ),
            cpus: recipe.cpus,
            memory_mib: recipe.memory_mib,
        })
    }
}

fn validate_artifact(artifact: &Artifact) -> Result<()> {
    if artifact.file.is_empty() ||
        artifact.file.len() > 128 ||
        artifact.file == "." ||
        artifact.file == ".." ||
        artifact.file.bytes().any(|b| !b.is_ascii_alphanumeric() && !b"._-".contains(&b)) ||
        !(1..=8 * 1024 * 1024 * 1024).contains(&artifact.max_bytes)
    {
        bail!("invalid bounded artifact registration");
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn world_recipe() -> Recipe {
        let mut recipe = crate::server::tests::config().recipes[0].clone();
        recipe.role = Role::LiveWorld;
        recipe.memory_mib = 512;
        recipe.upstream_port = openswarm_proto::VSOCK_WORLD_PORT;
        recipe.single_connection = true;
        recipe.settings = BTreeMap::from([
            ("role".into(), "world".into()),
            ("world".into(), "market".into()),
            ("python_sha256".into(), "a".repeat(64)),
            ("sdk_sha256".into(), "b".repeat(64)),
        ]);
        recipe
    }

    #[test]
    fn world_authority_is_bounded_by_role_and_registered_identity() {
        let world = world_recipe();
        world.validate_role().unwrap();
        let mut invalid = world.clone();
        invalid.upstream_port = 4000;
        assert!(invalid.validate_role().is_err());
        invalid = world.clone();
        invalid.single_connection = false;
        assert!(invalid.validate_role().is_err());
        invalid = world.clone();
        invalid.role = Role::ReplayWorld;
        assert!(invalid.validate_role().is_err());
        invalid.settings.insert("role".into(), "world-replay".into());
        invalid.validate_role().unwrap();
        invalid = world.clone();
        invalid.settings.remove("sdk_sha256");
        assert!(invalid.validate_role().is_err());
        invalid = world.clone();
        invalid.role = Role::Agent;
        assert!(invalid.validate_role().is_err());
        let mut bundle = world;
        bundle.settings.remove("world");
        bundle.settings.insert("bundle_sha256".into(), "c".repeat(64));
        let pin = RecipeDigest::from_bytes([3; 32]);
        bundle.settings.insert("drive_sha256".into(), pin.as_str().into());
        bundle.bundle = Some(Artifact {
            file: "world.drive".into(),
            sha256: pin,
            max_bytes: openswarm_bundle::drive::MAX_WORLD_DRIVE as u64,
        });
        bundle.validate_role().unwrap();
        let refused = |change: &dyn Fn(&mut Recipe)| {
            let mut r = bundle.clone();
            change(&mut r);
            r.validate_role().is_err()
        };
        assert!(refused(&|r| r.bundle.as_mut().unwrap().max_bytes += 1));
        // the guest's whole-drive pin must be the staged drive's
        assert!(refused(&|r| {
            r.settings.insert("drive_sha256".into(), "d".repeat(64));
        }));
        assert!(refused(&|r| {
            r.settings.remove("drive_sha256");
        }));
        // a drive is staged only by a plain name inside world_dir: never a path
        for name in ["../x", "/abs", "a/b", "..", "."] {
            assert!(refused(&|r| r.bundle.as_mut().unwrap().file = name.into()), "{name}");
        }
        // a built-in world, and an agent, carry no drive pin
        let mut builtin = world_recipe();
        builtin.settings.insert("drive_sha256".into(), "d".repeat(64));
        assert!(builtin.validate_role().is_err());
    }

    #[test]
    fn a_world_drive_is_staged_only_from_world_dir() {
        let mut config = (*crate::server::tests::config()).clone();
        let mut world = world_recipe();
        world.settings.remove("world");
        world.settings.insert("bundle_sha256".into(), "c".repeat(64));
        let pin = RecipeDigest::from_bytes([3; 32]);
        world.settings.insert("drive_sha256".into(), pin.as_str().into());
        world.bundle = Some(Artifact { file: "world.drive".into(), sha256: pin, max_bytes: 4096 });
        config.recipes.push(world);
        let e = format!("{:#}", config.check_world_dir().unwrap_err());
        assert!(e.contains("world bundle needs world_dir"), "{e}");
        config.world_dir = Some("/etc/openswarm/deployments/r/world".into());
        config.check_world_dir().unwrap();
        config.world_dir = Some(config.artifact_dir.clone());
        assert!(config.check_world_dir().is_err(), "world_dir is a distinct directory");
        config.world_dir = Some("relative/world".into());
        assert!(config.check_world_dir().is_err());
        let mut empty = (*crate::server::tests::config()).clone();
        empty.world_dir = Some("/etc/openswarm/deployments/r/world".into());
        let e = format!("{:#}", empty.check_world_dir().unwrap_err());
        assert!(e.contains("world_dir needs a world bundle"), "{e}");
    }

    #[test]
    fn endpoint_group_is_required_and_never_root() {
        let mut config = (*crate::server::tests::config()).clone();
        assert_ne!(config.endpoint_gid, config.coordinator_uid);
        let other = config.validate().unwrap_err().to_string();
        assert!(!other.contains("endpoint group"), "{other}");
        config.endpoint_gid = 0;
        let error = config.validate().unwrap_err().to_string();
        assert!(error.contains("endpoint group"), "{error}");
        let mut json = serde_json::to_value(&*crate::server::tests::config()).unwrap();
        json.as_object_mut().unwrap().remove("endpoint_gid");
        assert!(serde_json::from_value::<Config>(json).is_err());
    }

    #[test]
    fn world_images_are_distinct_from_agents_and_identical_for_replay() {
        let mut config = (*crate::server::tests::config()).clone();
        let live = world_recipe();
        config.recipes.push(live);
        assert!(config.validate_world_images().is_err());
        config.recipes[1].rootfs.sha256 = RecipeDigest::from_bytes([7; 32]);
        config.validate_world_images().unwrap();
        let mut replay = config.recipes[1].clone();
        replay.role = Role::ReplayWorld;
        replay.settings.insert("role".into(), "world-replay".into());
        config.recipes.push(replay);
        config.validate_world_images().unwrap();
        config.recipes[2].settings.insert("sdk_sha256".into(), "c".repeat(64));
        assert!(config.validate_world_images().is_err());
    }
}

#[cfg(test)]
mod cold_digest {
    /// A cold configuration (no templates) must serialize exactly as before warm templates existed:
    /// no `templates` key, and the same `Config::digest` the server fixture had at canonical
    /// 9f5e9a5, so a run registered cold before the C11 merge still loads (restart reader, sealed
    /// path) and every recipe digest bound to it is unchanged.
    #[test]
    fn a_cold_config_digest_is_the_pre_warm_one() {
        let mut c = (*crate::server::tests::config()).clone();
        // The historical golden fixture used UID 501; serialization must not depend on the
        // account running this test. Other server fixtures retain the caller's effective UID.
        c.coordinator_uid = 501;
        assert!(c.templates.is_none());
        let json = serde_json::to_string(&c).unwrap();
        assert!(!json.contains("\"templates\""), "cold config gained a templates key");
        assert!(!json.contains("\"world_dir\""), "a config without a world gained world_dir");
        assert_eq!(
            c.digest().unwrap().as_str(),
            "1ac8a5599608dce580c632700e3f18c0384130c56d2c77a7dd47793355544c4e"
        );
    }

    #[test]
    fn more_than_one_template_is_refused() {
        let entry = |c: char| crate::templates::TemplateEntry {
            recipe_limits_digest: c.to_string().repeat(64),
            image_digest: "1".repeat(64),
            kernel_digest: "2".repeat(64),
            vmm_digest: "3".repeat(64),
            jailer_digest: "4".repeat(64),
        };
        let mut t = crate::templates::TemplatesConfig {
            templates: vec![entry('a')],
            pool: crate::templates::PoolPolicy { max_warm: 0, ..Default::default() },
            recover: Default::default(),
        };
        t.validate().unwrap();
        t.templates.push(entry('b'));
        assert!(t.validate().unwrap_err().to_string().contains("at most one per run"));
    }
}
