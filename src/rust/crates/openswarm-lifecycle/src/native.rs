//! Root-only adapter from registered recipes to retained native sandbox ownership.

use crate::{
    config::{Artifact, Config, Recipe},
    fs::Directory,
    protocol::{FactsState, Handle, HostReadback, RootFact},
    server::{Factory, GuestEvent, Machine, Task},
    startup::factory::{self, Class, Mode, Operation},
};
use anyhow::{bail, Context, Result};
use openswarm_sandbox::{
    firecracker::{
        Firecracker, LifecycleControl, OwnedVmRecipe, PinnedTools, RestoreLaunch, StartupReadback,
        VerifiedArtifact, VmLaunch,
    },
    snapshot, AgentSandbox, EdgeAddr, PreparedImage, Sandbox,
};
use std::{
    collections::BTreeMap,
    future::Future,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    pin::Pin,
    sync::Arc,
    time::Duration,
};
use tokio::{
    sync::{mpsc, Mutex},
    task::JoinHandle,
};

pub(crate) struct NativeFactory {
    config: Arc<Config>,
    provider: Arc<Firecracker>,
    drives: BTreeMap<String, PathBuf>,
    /// The root-sealed guest kernel and VMM, probed for VMGenID at build and restore.
    kernel: PathBuf,
    firecracker: PathBuf,
    /// Published templates by `recipe_limits_digest` (built by
    /// [`NativeFactory::build_templates`]).
    published: std::sync::Mutex<BTreeMap<String, Published>>,
}

/// A template this helper built and published, with what every restore must match.
#[derive(Debug, Clone)]
struct Published {
    template_id: String,
    expect: snapshot::RestoreExpect,
}

/// A warm machine's restore inputs; the template is verified in `start`, off the lookup lock.
struct RestorePlan {
    store: snapshot::TemplateStore,
    template_id: String,
    expect: snapshot::RestoreExpect,
    verify_memory: bool,
    slot: Arc<std::sync::Mutex<Option<snapshot::VerifiedTemplate>>>,
    bind_realtime_s: Arc<std::sync::atomic::AtomicI64>,
}

fn stage(
    source: &Directory,
    target: &Directory,
    artifact: &Artifact,
    name: &str,
    executable: bool,
    class: Class,
    profile: Option<&mut factory::Profile>,
) -> Result<(PathBuf, VerifiedArtifact)> {
    let input = source.read_file(&artifact.file, artifact.max_bytes)?;
    // A sealed cache is accepted only after reopening and hashing the same no-follow inode.
    if target.path().join(name).try_exists()? {
        let mut progress = factory::Artifact::new(profile, class, Mode::Reused);
        let (retained, bytes) = target.read_file_with_len(name, artifact.max_bytes)?;
        progress.bytes(bytes);
        if !executable {
            let timing = progress.operation(Operation::SetMode);
            retained.set_permissions(std::fs::Permissions::from_mode(0o444))?;
            factory::complete_operation(timing);
        }
        let timing = progress.operation(Operation::Verify);
        let verified =
            VerifiedArtifact::verify(retained, artifact.sha256.as_str(), artifact.max_bytes)?;
        factory::complete_operation(timing);
        progress.complete();
        return Ok((target.path().join(name), verified));
    }
    let mut progress = factory::Artifact::new(profile, class, Mode::Fresh);
    let result = target.copy_verified(
        name,
        input,
        artifact.sha256.as_str(),
        artifact.max_bytes,
        executable,
        &mut progress,
    )?;
    progress.complete();
    Ok(result)
}

impl NativeFactory {
    pub(crate) fn load(
        config: Arc<Config>,
        mut profile: Option<&mut factory::Profile>,
    ) -> Result<Self> {
        let plan = config.admission.as_ref().context("root registered admission plan missing")?;
        let kernel_release = std::fs::read_to_string("/proc/sys/kernel/osrelease")?;
        if kernel_release.trim() != plan.kernel_release ||
            plan.kernel_release != "6.8.0-142-generic"
        {
            bail!("PIT lifetime proof requires the registered reviewed host kernel");
        }
        for (artifact, sha) in [
            (
                &config.firecracker,
                "99ad0f5cd0514a88aad0e9ae8cfdb3cc3b4ab9d190e1194602406c786b5de7a5",
            ),
            (&config.jailer, "65ef226e96f0ceda55ba643f445801ef2cc0ea667ef67cad8ac4f406c9c8434f"),
            (&config.kernel, "6e105082d617064296680262ddf53844f292da803165e74e1a4f051940de48ef"),
        ] {
            if artifact.sha256.as_str() != sha {
                bail!("PIT lifetime requires reviewed immutable artifact pins");
            }
        }
        let source = Directory::root(&config.artifact_dir)?;
        // the run's own registered world drive directory (WORLD_DRIVES.md): drives come only
        // from here, never from the kit's artifact directory
        let world_source = config.world_dir.as_deref().map(Directory::root).transpose()?;
        let jails = Directory::root(&config.jail_base)?;
        // Global UID allocation prevents two different registered runs sharing a VMM UID.
        let var_lib = Directory::root(Path::new("/var/lib"))?;
        let allocator = var_lib.child("openswarm-lifecycle", 0o700, 0)?;
        let _claims = allocator.child("uids", 0o700, 0)?;
        let _markers = allocator.child("firecracker", 0o700, 0)?;
        let sealed = jails.child(&format!("sealed-{}", config.digest()?.as_str()), 0o700, 0)?;
        let tools = PinnedTools {
            // Jailer names its directory from the executable basename; keep this fixed.
            firecracker: stage(
                &source,
                &sealed,
                &config.firecracker,
                "firecracker",
                true,
                Class::Tool,
                profile.as_deref_mut(),
            )?
            .0,
            jailer: stage(
                &source,
                &sealed,
                &config.jailer,
                "jailer",
                true,
                Class::Tool,
                profile.as_deref_mut(),
            )?
            .0,
            ip: stage(
                &source,
                &sealed,
                &config.ip,
                "ip",
                true,
                Class::Tool,
                profile.as_deref_mut(),
            )?
            .0,
        };
        let (kernel, kernel_verified) = stage(
            &source,
            &sealed,
            &config.kernel,
            "vmlinux",
            false,
            Class::Kernel,
            profile.as_deref_mut(),
        )?;
        let firecracker = tools.firecracker.clone();
        let kernel_bytes = std::fs::metadata(&kernel)?.len();
        let kernel_path = kernel.clone();
        let vmm_bytes = std::fs::metadata(&tools.firecracker)?.len();
        // Construction only: no host command or guest runs before load completes. Consume each
        // proof immediately so distinct images do not retain one descriptor apiece during load.
        let mut provider = Firecracker::pinned(
            openswarm_sandbox::firecracker::Config {
                kernel: kernel.clone(),
                drives: sealed.path().into(),
                chroot_base: config.jail_base.clone(),
            },
            tools,
            config.limits.concurrent_starts as u32,
        )?
        .with_verified_artifacts([(kernel, kernel_verified)])?;
        let mut drives = BTreeMap::new();
        for recipe in &config.recipes {
            let key = recipe.rootfs.sha256.as_str();
            if !drives.contains_key(key) {
                let (path, verified) = stage(
                    &source,
                    &sealed,
                    &recipe.rootfs,
                    &format!("{key}.ext4"),
                    false,
                    Class::Rootfs,
                    profile.as_deref_mut(),
                )?;
                drives.insert(key.into(), path.clone());
                provider = provider.with_verified_artifacts([(path, verified)])?;
            }
            if let Some(bundle) = &recipe.bundle {
                let key = bundle.sha256.as_str();
                if !drives.contains_key(key) {
                    let world_source =
                        world_source.as_ref().context("world drive without world_dir")?;
                    let (path, verified) = stage(
                        world_source,
                        &sealed,
                        bundle,
                        &format!("{key}.drive"),
                        false,
                        Class::Bundle,
                        profile.as_deref_mut(),
                    )?;
                    drives.insert(key.into(), path.clone());
                    provider = provider.with_verified_artifacts([(path, verified)])?;
                }
            }
            let role = if matches!(
                recipe.role,
                crate::protocol::Role::Agent | crate::protocol::Role::Template
            ) {
                openswarm_admission::GuestRole::Agent
            } else {
                openswarm_admission::GuestRole::World
            };
            let limits = openswarm_admission::limits_for(plan, role);
            if let Some(bundle) = &recipe.bundle {
                let bytes = std::fs::metadata(
                    drives.get(bundle.sha256.as_str()).context("bundle missing")?,
                )?
                .len();
                if bytes > openswarm_bundle::drive::MAX_WORLD_DRIVE as u64 ||
                    limits
                        .disk
                        .host_files
                        .iter()
                        .find(|file| file.name == "bundle")
                        .is_none_or(|file| file.cap_bytes < bytes)
                {
                    bail!("admitted disk lacks bounded private bundle copy");
                }
            }
            let root_bytes = match limits.disk.root_drive {
                openswarm_admission::RootDrive::SharedReadOnly { image_bytes } |
                openswarm_admission::RootDrive::ReadOnlyCopy { image_bytes } |
                openswarm_admission::RootDrive::ReadOnlyReflink { image_bytes } => image_bytes,
                _ => bail!("admitted disk lacks an immutable root drive"),
            };
            if root_bytes !=
                std::fs::metadata(drives.get(key).context("staged drive missing")?)?.len() ||
                limits.disk.scratch != openswarm_admission::Scratch::GuestTmpfsBoundedByVm
            {
                bail!("admitted disk differs from enforced guest drives");
            }
            for (name, required) in [
                ("kernel", kernel_bytes),
                ("vmm", vmm_bytes),
                ("config", 16 * 1024),
                ("console", 1 << 20),
                (
                    "facts",
                    config
                        .limits
                        .history_bytes_per_guest()?
                        .checked_mul(2)
                        .context("mirror byte overflow")?,
                ),
            ] {
                if limits
                    .disk
                    .host_files
                    .iter()
                    .find(|file| file.name == name)
                    .is_none_or(|file| file.cap_bytes < required)
                {
                    bail!("admitted disk lacks sufficient {name} bound");
                }
            }
            let parent = recipe.upstream.path.parent().context("upstream parent")?;
            let _trusted = Directory::trusted(parent, Some(recipe.upstream.uid))
                .or_else(|_| Directory::root(parent))?;
        }
        Ok(Self {
            config,
            provider: Arc::new(provider),
            drives,
            kernel: kernel_path,
            firecracker,
            published: std::sync::Mutex::new(BTreeMap::new()),
        })
    }

    fn roots(&self) -> Result<crate::ownership::Roots> {
        Ok(crate::ownership::Roots::native(
            &self.config.jail_base,
            self.config
                .jail_base
                .join(format!("sealed-{}", self.config.digest()?.as_str()))
                .join("ip"),
        ))
    }

    fn store(&self) -> snapshot::TemplateStore {
        snapshot::TemplateStore::root(
            self.config.jail_base.join("templates"),
            self.config.witness_gid,
        )
    }

    fn host_binding() -> Result<snapshot::HostBinding> {
        let cpuinfo = std::fs::read_to_string("/proc/cpuinfo")?;
        let cpu_model = cpuinfo
            .lines()
            .find_map(|l| l.strip_prefix("model name").and_then(|r| r.split_once(':')))
            .map(|(_, v)| v.trim().to_string())
            .context("cpu model unreadable")?;
        Ok(snapshot::HostBinding {
            kernel_release: std::fs::read_to_string("/proc/sys/kernel/osrelease")?.trim().into(),
            cpu_model,
        })
    }

    /// Build every root-listed template once (§1), as root-initiated template VMs under this
    /// helper's own ownership. A template that fails is not published and warm START for its
    /// recipe refuses; cold operation is unaffected.
    pub(crate) async fn build_templates(&self) -> Vec<String> {
        let Some(templates) = self.config.templates.clone() else { return Vec::new() };
        let mut failures = Vec::new();
        // Reuse a published template whose build record matches the listed pins exactly; retire
        // every other one by its record (no restore can reference it: restart refuses while any
        // clone record exists).
        let reused = match self.reuse_or_retire(&templates) {
            Ok(r) => r,
            Err(e) => return vec![format!("template store: {e:#}")],
        };
        for entry in &templates.templates {
            if reused.contains(&entry.recipe_limits_digest) {
                continue;
            }
            if let Err(e) = self.build_one(&templates.pool, entry).await {
                failures.push(format!("template {}: {e:#}", entry.recipe_limits_digest));
            }
        }
        failures
    }

    fn reuse_or_retire(
        &self,
        templates: &crate::templates::TemplatesConfig,
    ) -> Result<std::collections::BTreeSet<String>> {
        let store = self.store();
        let host = Self::host_binding()?;
        let line =
            std::process::Command::new(&self.firecracker).arg("--version").env_clear().output()?;
        let vmm_version = String::from_utf8_lossy(&line.stdout)
            .split_whitespace()
            .nth(1)
            .unwrap_or_default()
            .trim_start_matches('v')
            .to_string();
        let mut reused = std::collections::BTreeSet::new();
        for id in store.list().map_err(|e| anyhow::anyhow!("{e}"))? {
            let manifest = store.manifest(&id).map_err(|e| anyhow::anyhow!("{e}"));
            let keep = manifest.as_ref().ok().and_then(|m| {
                let e = templates
                    .templates
                    .iter()
                    .find(|t| t.recipe_limits_digest == m.recipe_limits_digest)?;
                let same = e.image_digest == m.image_digest &&
                    e.kernel_digest == m.kernel_digest &&
                    e.vmm_digest == m.vmm_digest &&
                    e.jailer_digest == m.jailer_digest &&
                    m.host == host &&
                    m.vmm_version == vmm_version &&
                    !reused.contains(&m.recipe_limits_digest);
                same.then(|| m.clone())
            });
            let expect = keep.as_ref().map(|m| snapshot::RestoreExpect {
                vmm_digest: m.vmm_digest.clone(),
                vmm_version: m.vmm_version.clone(),
                recipe_limits_digest: m.recipe_limits_digest.clone(),
                host: m.host.clone(),
            });
            // Reuse only what still verifies through its descriptors, memory digest included.
            match (keep, expect) {
                (Some(m), Some(expect)) if store.verify(&id, &expect, true).is_ok() => {
                    reused.insert(m.recipe_limits_digest.clone());
                    self.published
                        .lock()
                        .map_err(|_| anyhow::anyhow!("lock poisoned"))?
                        .insert(m.recipe_limits_digest, Published { template_id: id, expect });
                }
                _ => store.remove(&id).map_err(|e| anyhow::anyhow!("retire {id}: {e}"))?,
            }
        }
        Ok(reused)
    }

    /// The C8 plan must charge what a template or clone holds on the host (§1 "Bounds", §3):
    /// `template_store` (16 MiB state + guest memory) for a template build, `snapshot_memory`
    /// and `snapshot_state` for a clone. A plan without them refuses warm operation.
    fn check_charges(&self, machine: &NativeMachine, clone: bool) -> Result<()> {
        let plan = self.admitted()?;
        let limits = openswarm_admission::limits_for(&plan, machine.role);
        let memory = u64::from(machine.agent.memory_mib) << 20;
        let state = snapshot::STATE_MAX;
        let wanted: &[(&str, u64)] = if clone {
            &[("snapshot_memory", memory), ("snapshot_state", state)]
        } else {
            &[("template_store", memory + state)]
        };
        for (name, bytes) in wanted {
            if limits
                .disk
                .host_files
                .iter()
                .find(|f| f.name == *name)
                .is_none_or(|f| f.cap_bytes < *bytes)
            {
                bail!("admission plan does not charge {name} ({bytes} bytes): warm refused");
            }
        }
        Ok(())
    }

    async fn build_one(
        &self,
        policy: &crate::templates::PoolPolicy,
        entry: &crate::templates::TemplateEntry,
    ) -> Result<()> {
        let recipe = self
            .config
            .recipes
            .iter()
            .find(|r| {
                serde_json::to_value(r)
                    .ok()
                    .and_then(|v| crate::templates::recipe_limits_digest(&v).ok())
                    .as_deref() ==
                    Some(entry.recipe_limits_digest.as_str())
            })
            .cloned()
            .context("no registered recipe has this limits digest")?;
        if recipe.rootfs.sha256.as_str() != entry.image_digest ||
            self.config.kernel.sha256.as_str() != entry.kernel_digest ||
            self.config.firecracker.sha256.as_str() != entry.vmm_digest ||
            self.config.jailer.sha256.as_str() != entry.jailer_digest
        {
            bail!("listed template digests differ from the registered artifacts");
        }
        let key = format!("tpl-{}", &snapshot::new_template_id()?[..16]);
        let id = format!("os-{key}");
        let staging = self.config.jail_base.join("templates").join(format!(".staging-{id}"));
        let mut machine = self.native_machine(&key, Arc::new(recipe.clone()))?;
        machine.recipe.launch = VmLaunch::Template;
        self.check_charges(&machine, false)?;
        let roots = self.roots()?;
        let record = crate::ownership::OwnershipRecord {
            version: crate::ownership::RECORD_VERSION.into(),
            id: id.clone(),
            kind: crate::ownership::OwnedKind::Template,
            template_id: None,
            dirs: vec![staging.clone(), self.config.jail_base.join(format!("facts-{key}"))],
        };
        // Durable ownership before anything exists (§4); a start that fails keeps its record
        // for `recover` (its own teardown is not independently attested here).
        crate::ownership::write(&roots, &record)?;
        let limits =
            Arc::new(openswarm_admission::limits_for(&self.admitted()?, machine.role).clone());
        let (sandbox, _startup) = self
            .provider
            .start_admitted(
                &machine.agent,
                &id,
                machine.control.clone(),
                machine.upstream_uid,
                limits,
                machine.recipe.clone(),
            )
            .await?;
        let vm = NativeTemplate {
            id: id.clone(),
            root: self.config.jail_base.join("firecracker").join(&id).join("root"),
            staging,
            launches: recipe.launches_digest.as_str().into(),
            control: machine.control.clone(),
            sandbox: Mutex::new(Some(sandbox)),
            base: self.config.jail_base.clone(),
            kernel: self.kernel.clone(),
            firecracker: self.firecracker.clone(),
            facts: Mutex::new(None),
            roots: roots.clone(),
            claimed_uid: std::sync::Mutex::new(None),
        };
        let store = self.store();
        let template_id = snapshot::new_template_id()?;
        let inputs = snapshot::BuildInputs {
            image_digest: entry.image_digest.clone(),
            kernel_digest: entry.kernel_digest.clone(),
            vmm_digest: entry.vmm_digest.clone(),
            jailer_digest: entry.jailer_digest.clone(),
            vmm_version: String::new(),
            snapshot_data_version: String::new(),
            recipe_limits_digest: entry.recipe_limits_digest.clone(),
            launches_digest: recipe.launches_digest.as_str().into(),
            guest_cid: openswarm_sandbox::firecracker::GUEST_CID,
            guest_memory_bytes: u64::from(recipe.memory_mib) << 20,
            vmm_uid: 0, // set from the outputs' owner before publication
            host: Self::host_binding()?,
            sealed: snapshot::Sealed {
                cohort_empty: false,
                no_workload_started: false,
                vmgenid_bound: false,
                vmfork_notifications: 0,
                facts_reset: false,
            },
            build_record: id.clone(),
            built_at: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_secs()
                .to_string(),
        };
        store.ensure().map_err(|e| anyhow::anyhow!("{e}"))?;
        let manifest = crate::templates::build_recorded(
            &roots,
            &record,
            &vm,
            &store,
            policy,
            &template_id,
            inputs,
        )
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))?;
        self.published.lock().map_err(|_| anyhow::anyhow!("lock poisoned"))?.insert(
            entry.recipe_limits_digest.clone(),
            Published {
                template_id: manifest.template_id.clone(),
                expect: snapshot::RestoreExpect {
                    vmm_digest: manifest.vmm_digest.clone(),
                    vmm_version: manifest.vmm_version.clone(),
                    recipe_limits_digest: manifest.recipe_limits_digest.clone(),
                    host: manifest.host,
                },
            },
        );
        Ok(())
    }

    fn admitted(&self) -> Result<openswarm_admission::AdmittedPlan> {
        self.config.admission.clone().context("registered admission missing")
    }
}

impl Factory for NativeFactory {
    fn machine(
        &self,
        handle: &Handle,
        recipe: Arc<Recipe>,
        events: mpsc::Sender<GuestEvent>,
    ) -> Result<Arc<dyn Machine>> {
        let machine = self.native_machine(handle.as_str(), recipe)?;
        *machine.events.try_lock().map_err(|_| anyhow::anyhow!("fresh machine locked"))? =
            Some(events);
        Ok(Arc::new(machine))
    }

    fn warm_machine(
        &self,
        handle: &Handle,
        recipe: Arc<Recipe>,
        events: mpsc::Sender<GuestEvent>,
        template: &crate::templates::TemplateEntry,
    ) -> Result<Arc<dyn Machine>> {
        let published = self
            .published
            .lock()
            .map_err(|_| anyhow::anyhow!("lock poisoned"))?
            .get(&template.recipe_limits_digest)
            .cloned()
            .context("template not built")?;
        let policy = self.config.templates.as_ref().context("templates missing")?.pool;
        let mut machine = self.native_machine(handle.as_str(), recipe)?;
        let slot = Arc::new(std::sync::Mutex::new(None));
        let bind_realtime_s = Arc::new(std::sync::atomic::AtomicI64::new(0));
        machine.recipe.launch = VmLaunch::Restore(RestoreLaunch {
            template: slot.clone(),
            bind_settings: BTreeMap::new(),
            bind_retry_ms: policy.bind_retry_ms,
            bind_realtime_s: bind_realtime_s.clone(),
        });
        machine.restore = Some(RestorePlan {
            store: self.store(),
            template_id: published.template_id,
            expect: published.expect,
            verify_memory: policy.verify_memory_digest,
            slot,
            bind_realtime_s,
        });
        machine.kernel = Some(self.kernel.clone());
        machine.restore_budget = Some(Duration::from_secs(policy.restore_budget_s));
        self.check_charges(&machine, true)?;
        let record = crate::ownership::OwnershipRecord {
            version: crate::ownership::RECORD_VERSION.into(),
            id: machine.id.clone(),
            kind: crate::ownership::OwnedKind::Clone,
            template_id: machine.restore.as_ref().map(|p| p.template_id.clone()),
            dirs: vec![machine.agent.facts.parent().context("facts dir")?.to_path_buf()],
        };
        machine.vmm = Some(self.firecracker.clone());

        *machine.events.try_lock().map_err(|_| anyhow::anyhow!("fresh machine locked"))? =
            Some(events);
        Ok(Arc::new(crate::ownership::Recorded {
            inner: Arc::new(machine),
            roots: self.roots()?,
            record,
        }))
    }
}

impl NativeFactory {
    /// `key` is the handle (jail `os-<key>`, facts `facts-<key>`, as before) or a template id.
    fn native_machine(&self, key: &str, recipe: Arc<Recipe>) -> Result<NativeMachine> {
        let id = format!("os-{key}");
        let facts_dir = self.config.jail_base.join(format!("facts-{key}"));
        let agent = AgentSandbox {
            run: self.config.run.clone(),
            agent: recipe.participant.clone(),
            edge: EdgeAddr::Unix(recipe.upstream.path.clone()),
            facts: facts_dir.join("facts.sock"),
            cpus: recipe.cpus,
            memory_mib: recipe.memory_mib,
            settings: recipe.settings.clone(),
            image: PreparedImage {
                reference: self
                    .drives
                    .get(recipe.rootfs.sha256.as_str())
                    .context("registered drive absent")?
                    .display()
                    .to_string(),
                digest: format!("sha256:{}", recipe.rootfs.sha256.as_str()),
                digest_of: "rootfs",
                index_digest: None,
                runtime: "root-sealed Firecracker 1.17".into(),
            },
        };
        // Do not create anything here: durable ownership is recorded before start().
        Ok(NativeMachine {
            id,
            agent,
            upstream_uid: recipe.upstream.uid,
            base: self.config.jail_base.clone(),
            provider: self.provider.clone(),
            control: Arc::new(LifecycleControl::default()),
            sandbox: Mutex::new(None),
            facts: Mutex::new(None),
            events: Mutex::new(None),
            cleaned: Mutex::new(None),
            admitted: Arc::new(
                self.config.admission.clone().context("registered admission missing")?,
            ),
            role: if matches!(
                recipe.role,
                crate::protocol::Role::Agent | crate::protocol::Role::Template
            ) {
                openswarm_admission::GuestRole::Agent
            } else {
                openswarm_admission::GuestRole::World
            },
            recipe: OwnedVmRecipe {
                bundle: recipe
                    .bundle
                    .as_ref()
                    .map(|bundle| {
                        self.drives
                            .get(bundle.sha256.as_str())
                            .cloned()
                            .context("registered bundle missing")
                            .map(|path| openswarm_sandbox::firecracker::WorldDrive {
                                path,
                                sha256: bundle.sha256.as_str().into(),
                                max_bytes: bundle.max_bytes,
                            })
                    })
                    .transpose()?,
                upstream_port: recipe.upstream_port,
                single_connection: recipe.single_connection,
                launch: Default::default(),
            },
            host_fault: Mutex::new(None),
            restore: None,
            kernel: None,
            vmm: None,
            restore_budget: None,
            timings: std::sync::Mutex::new(Vec::new()),
            faults: self
                .config
                .faults
                .as_ref()
                .map(|f| f.for_participant(&recipe.participant))
                .unwrap_or_default(),
            stop_refused: std::sync::atomic::AtomicBool::new(false),
        })
    }
}

struct NativeMachine {
    id: String,
    agent: AgentSandbox,
    upstream_uid: u32,
    base: PathBuf,
    provider: Arc<Firecracker>,
    control: Arc<LifecycleControl>,
    sandbox: Mutex<Option<Box<dyn Sandbox>>>,
    facts: Mutex<Option<JoinHandle<Result<()>>>>,
    events: Mutex<Option<mpsc::Sender<GuestEvent>>>,
    cleaned: Mutex<Option<HostReadback>>,
    admitted: Arc<openswarm_admission::AdmittedPlan>,
    role: openswarm_admission::GuestRole,
    recipe: OwnedVmRecipe,
    host_fault: Mutex<Option<JoinHandle<Result<()>>>>,
    restore: Option<RestorePlan>,
    /// The sealed guest kernel and VMM, probed for VMGenID before a restore stages anything.
    kernel: Option<PathBuf>,
    vmm: Option<PathBuf>,
    restore_budget: Option<Duration>,
    /// The last START's stage boundaries, Unix ms, in order (`Machine::start_timings`).
    timings: std::sync::Mutex<Vec<(&'static str, u64)>>,
    /// Injected faults for this guest (development campaigns only; `Config::faults`).
    faults: crate::config::GuestFaults,
    /// The injected stop failure has refused its one cleanup.
    stop_refused: std::sync::atomic::AtomicBool,
}

/// A root-initiated template VM (§1 "Build") as `templates::build_template` drives it.
struct NativeTemplate {
    id: String,
    /// `<jail base>/firecracker/<id>/root`
    root: PathBuf,
    /// Root staging directory beside `templates/` (same filesystem as the jail): the outputs are
    /// hard-linked here before the source STOP removes the jail, so their link count returns to
    /// 1 only once the VMM and its jail are gone.
    staging: PathBuf,
    launches: String,
    control: Arc<LifecycleControl>,
    sandbox: Mutex<Option<Box<dyn Sandbox>>>,
    base: PathBuf,
    kernel: PathBuf,
    firecracker: PathBuf,
    facts: Mutex<Option<openswarm_sandbox::FactStream>>,
    roots: crate::ownership::Roots,
    /// The jail uid claimed under this id, read from its claim before the STOP releases it.
    claimed_uid: std::sync::Mutex<Option<u32>>,
}

impl NativeTemplate {
    async fn readback(&self, drained: bool) -> Result<HostReadback> {
        Ok(HostReadback {
            vmm_gone: self.control.process_exited()?,
            cgroup_removed: absent(&Path::new("/sys/fs/cgroup/firecracker").join(&self.id))?,
            jail_removed: absent(&self.base.join("firecracker").join(&self.id))?,
            namespace_removed: absent(&Path::new("/run/netns").join(&self.id))?,
            uid_claim_released: self.control.claim_released()?,
            uid_processes_gone: self.control.uid_processes_gone()?,
            tasks_drained: drained,
            transient_files_removed: true,
        })
    }

    async fn stop(&self) -> Result<HostReadback> {
        let _interrupted = self.control.interrupt();
        if let Some(mut stream) = self.facts.lock().await.take() {
            let _closed = stream.close().await;
        }
        self.control.facts_drained();
        if let Some(sandbox) = self.sandbox.lock().await.as_mut() {
            sandbox.stop(Duration::ZERO).await?;
        }
        self.readback(true).await
    }

    async fn full_cleanup(&self) -> Result<HostReadback> {
        let proof = self.stop().await?;
        match std::fs::remove_dir_all(&self.staging) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        Ok(proof)
    }
}

impl crate::templates::TemplateVm for NativeTemplate {
    fn api(&self) -> snapshot::Api {
        snapshot::Api::new(self.root.join(openswarm_sandbox::firecracker::API_SOCK))
    }
    fn vm_id(&self) -> String {
        self.id.clone()
    }
    fn jail_root(&self) -> PathBuf {
        self.root.clone()
    }
    fn outputs_dir(&self) -> PathBuf {
        self.staging.clone()
    }
    fn free_bytes(&self) -> std::io::Result<u64> {
        snapshot::free_bytes(&self.root)
    }
    fn kernel_image(&self) -> PathBuf {
        self.kernel.clone()
    }
    fn sealed(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<snapshot::Sealed, String>> + Send + '_>> {
        Box::pin(async move {
            let mut guard = self.facts.lock().await;
            if guard.is_none() {
                let mut sandbox = self.sandbox.lock().await;
                let s = sandbox.as_mut().ok_or("template sandbox missing")?;
                *guard = Some(s.facts().await.map_err(|e| format!("{e:#}"))?);
            }
            let stream = guard.as_mut().ok_or("facts missing")?;
            let mut launches = false;
            loop {
                match stream.next().await.map_err(|e| format!("{e:#}"))? {
                    Some(openswarm_proto::Fact::Launches { digest }) => {
                        if digest != self.launches {
                            return Err("template launches digest differs".into());
                        }
                        launches = true;
                    }
                    Some(openswarm_proto::Fact::Sealed {
                        cohort_empty,
                        no_workload_started,
                        vmgenid_bound,
                        vmfork_notifications,
                        facts_reset,
                    }) if launches => {
                        // The guest resets its stream once this reader has everything, which
                        // ends this connection: wait for that end before pausing, so the
                        // snapshot never holds an unreset buffer. A fact after the seal refuses.
                        if let Ok(Some(f)) = stream.next().await {
                            return Err(format!("fact after the seal: {f:?}"));
                        }
                        return Ok(snapshot::Sealed {
                            cohort_empty,
                            no_workload_started,
                            vmgenid_bound,
                            vmfork_notifications,
                            facts_reset,
                        });
                    }
                    Some(
                        openswarm_proto::Fact::Ready |
                        openswarm_proto::Fact::Restored { .. } |
                        openswarm_proto::Fact::Bound { .. } |
                        openswarm_proto::Fact::Sealed { .. } |
                        openswarm_proto::Fact::Done { .. } |
                        openswarm_proto::Fact::Survivors { .. },
                    ) => return Err("template guest left the seal path".into()),
                    Some(_) => {}
                    None => return Err("template facts ended before the seal".into()),
                }
            }
        })
    }
    fn kill(&self) -> Pin<Box<dyn Future<Output = Result<HostReadback, String>> + Send + '_>> {
        Box::pin(async move {
            // Link the outputs out of the jail (paused VMM, files complete after the synced
            // `/snapshot/create`), then the ordinary STOP removes the VMM, cgroup and jail.
            use std::os::unix::fs::DirBuilderExt;
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(&self.staging)
                .map_err(|e| format!("staging: {e}"))?;
            for name in [snapshot::STATE_FILE, snapshot::MEMORY_FILE] {
                std::fs::hard_link(self.root.join(name), self.staging.join(name))
                    .map_err(|e| format!("link {name}: {e}"))?;
            }
            let (uid, _) = crate::ownership::claimed_uid(&self.roots, &self.id);
            *self.claimed_uid.lock().map_err(|_| "uid lock poisoned")? =
                Some(uid.ok_or("template jail uid claim unreadable")?);
            self.stop().await.map_err(|e| format!("{e:#}"))
        })
    }
    fn cleanup(&self) -> Pin<Box<dyn Future<Output = Result<HostReadback, String>> + Send + '_>> {
        Box::pin(async move { self.full_cleanup().await.map_err(|e| format!("{e:#}")) })
    }
    fn finish_inputs<'a>(
        &'a self,
        inputs: &'a mut snapshot::BuildInputs,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'a>> {
        Box::pin(async move {
            use std::os::unix::fs::MetadataExt;
            let state = self.staging.join(snapshot::STATE_FILE);
            let uid = std::fs::symlink_metadata(&state).map_err(|e| format!("{e}"))?.uid();
            let claimed = *self.claimed_uid.lock().map_err(|_| "uid lock poisoned")?;
            if claimed != Some(uid) || uid < openswarm_sandbox::firecracker::UID_BASE {
                return Err(format!(
                    "template output owned by uid {uid}, not its jail's {claimed:?}"
                ));
            }
            inputs.vmm_uid = uid;
            let out = tokio::time::timeout(
                Duration::from_secs(30),
                tokio::process::Command::new(&self.firecracker)
                    .arg("--describe-snapshot")
                    .arg(&state)
                    .env_clear()
                    .stdin(std::process::Stdio::null())
                    .kill_on_drop(true)
                    .output(),
            )
            .await
            .map_err(|_| "describe-snapshot deadline".to_string())?
            .map_err(|e| format!("describe-snapshot: {e}"))?;
            let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !out.status.success() || text.is_empty() || text.len() > 64 {
                return Err(format!("describe-snapshot: {:?}", out.status));
            }
            inputs.snapshot_data_version = text;
            Ok(())
        })
    }
}

impl Machine for NativeMachine {
    fn bind_realtime_s(&self) -> Option<i64> {
        let s = self.restore.as_ref()?.bind_realtime_s.load(std::sync::atomic::Ordering::Acquire);
        (s > 0).then_some(s)
    }

    fn start_timings(&self) -> Vec<(&'static str, u64)> {
        self.timings.lock().map(|t| t.clone()).unwrap_or_default()
    }

    fn start(&self) -> Task<'_, Result<StartupReadback>> {
        self.start_observed(None)
    }

    fn start_observed<'a>(
        &'a self,
        mut observed: Option<&'a mut crate::startup::Attempt>,
    ) -> Task<'a, Result<StartupReadback>> {
        Box::pin(async move {
            if let Some(observed) = &mut observed {
                observed.begin(crate::startup::Stage::NativeSetup);
            }
            if let Some(plan) = &self.restore {
                // Verify by descriptor (and rehash) before anything is created for the clone.
                let (store, id, expect, verify) = (
                    plan.store.clone(),
                    plan.template_id.clone(),
                    plan.expect.clone(),
                    plan.verify_memory,
                );
                let kernel = self.kernel.clone().context("restore kernel missing")?;
                let vmm = self.vmm.clone().context("restore VMM missing")?;
                let line =
                    openswarm_sandbox::firecracker::version(&vmm.display().to_string()).await?;
                let version = line.split_whitespace().last().unwrap_or_default().to_string();
                snapshot::probe_vmgenid(&version, &kernel).map_err(|e| anyhow::anyhow!("{e}"))?;
                let verified =
                    tokio::task::spawn_blocking(move || store.verify(&id, &expect, verify))
                        .await?
                        .map_err(|e| anyhow::anyhow!("{e}"))?;
                *plan.slot.lock().map_err(|_| anyhow::anyhow!("slot poisoned"))? = Some(verified);
            }
            let events = self.events.lock().await.take().context("facts sender already taken")?;
            let host_events = events.clone();
            let control = self.control.clone();
            let mut cancelled = control.cancellation_signal();
            // Retain the fault observer before dispatch so early and post-Survivors faults
            // cannot disappear when the ordinary guest facts producer ends.
            *self.host_fault.lock().await = Some(tokio::spawn(async move {
                if !*cancelled.borrow() {
                    let _changed = cancelled.changed().await;
                }
                if control.relay_fault() {
                    host_events
                        .send(GuestEvent::HostFault)
                        .await
                        .context("root fault collector disappeared")?;
                }
                Ok(())
            }));
            if let Some(delay) = self.faults.slow_start {
                // Injected: nothing exists yet; a STOP's interrupt ends the wait at once.
                let mut cancel = self.control.cancellation_signal();
                tokio::select! {
                    _ = tokio::time::sleep(delay) => {}
                    _ = async {
                        if !*cancel.borrow() {
                            let _changed = cancel.changed().await;
                        }
                    } => bail!("cancelled during an injected slow start"),
                }
            }
            let limits =
                Arc::new(openswarm_admission::limits_for(&self.admitted, self.role).clone());
            if let Some(observed) = &mut observed {
                observed.end(crate::startup::Stage::NativeSetup, true);
            }
            let (sandbox, startup) = {
                let progress = observed.as_mut().and_then(|observed| observed.provider());
                let start = self.provider.start_admitted_observed(
                    &self.agent,
                    &self.id,
                    self.control.clone(),
                    self.upstream_uid,
                    limits,
                    self.recipe.clone(),
                    progress,
                );
                tokio::pin!(start);
                // A restore (stage, load, readback, bind) is bounded by `restore_budget_s`: past it
                // the start is interrupted and still awaited, so its own failure
                // cleanup runs.
                let budget = self.restore_budget.unwrap_or(Duration::MAX);
                tokio::select! {
                    r = &mut start => r?,
                    _ = tokio::time::sleep(budget) => {
                        let _interrupted = self.control.interrupt();
                        let _ended = (&mut start).await;
                        bail!("restore exceeded restore_budget_s");
                    }
                }
            };
            if let Some(observed) = &mut observed {
                observed.begin(crate::startup::Stage::NativeReadback);
            }
            let mut marks: Vec<(&'static str, u64)> = sandbox
                .start_steps()
                .iter()
                .map(|s| (s.phase, crate::server::unix_ms(s.end)))
                .collect();
            // Preserve cleanup ownership even if taking facts fails.
            *self.sandbox.lock().await = Some(sandbox);
            openswarm_admission::validate_start_readback(
                &self.admitted,
                self.role,
                &format!("0::/firecracker/{}", self.id),
                Some(&startup.pit),
                &startup.admitted,
            )?;
            startup.validate_shape()?;
            marks.push(("start.readback", crate::server::unix_ms(std::time::Instant::now())));
            if let Some(observed) = &mut observed {
                observed.end(crate::startup::Stage::NativeReadback, true);
                observed.begin(crate::startup::Stage::NativeFacts);
            }
            let mut stream = self
                .sandbox
                .lock()
                .await
                .as_mut()
                .context("retained sandbox missing")?
                .facts()
                .await?;
            marks.push(("start.facts", crate::server::unix_ms(std::time::Instant::now())));
            if let Ok(mut held) = self.timings.lock() {
                *held = marks;
            }
            let stall = self.faults.stall_facts;
            *self.facts.lock().await = Some(tokio::spawn(async move {
                let mut complete = false;
                let mut forwarded = 0u64;
                let result = async {
                    while let Some(fact) = stream.next().await? {
                        // Injected: after its first fact the guest's facts stop reaching the
                        // collector; the stream is still read so it ends when the VMM does.
                        if stall && forwarded >= 1 {
                            continue;
                        }
                        forwarded += 1;
                        complete |= matches!(fact, openswarm_proto::Fact::Survivors { .. });
                        events
                            .send(GuestEvent::Fact(RootFact::from(fact)))
                            .await
                            .context("root facts collector disappeared")?;
                    }
                    Ok::<(), anyhow::Error>(())
                }
                .await;
                let closed = stream.close().await;
                let end = if result.is_ok() && closed.is_ok() && complete {
                    FactsState::Complete
                } else {
                    FactsState::Failed
                };
                events
                    .send(GuestEvent::End(end))
                    .await
                    .context("root terminal facts collector disappeared")?;
                result.and(closed)
            }));
            if let Some(observed) = &mut observed {
                observed.end(crate::startup::Stage::NativeFacts, true);
            }
            Ok(startup)
        })
    }

    fn interrupt(&self) -> Result<()> {
        self.control.interrupt()
    }

    fn cleanup(&self) -> Task<'_, Result<HostReadback>> {
        Box::pin(async move {
            let mut cleaned = self.cleaned.lock().await;
            if let Some(proof) = cleaned.as_ref() {
                return Ok(proof.clone());
            }
            if self.faults.fail_stop &&
                !self.stop_refused.swap(true, std::sync::atomic::Ordering::AcqRel)
            {
                // Injected: the first cleanup refuses before removing anything; a later STOP
                // (the controller's or the helper's shutdown) must finish it.
                bail!("injected stop failure: the first cleanup refused");
            }
            let interrupted = self.control.interrupt();
            self.events.lock().await.take();
            let fact_task = { self.facts.lock().await.take() };
            let mut drained = true;
            let mut inner_facts_joined = true;
            if let Some(mut task) = fact_task {
                match tokio::time::timeout(Duration::from_secs(5), &mut task).await {
                    // Completion (including a task error/panic) means the owned task was joined.
                    // The collector independently retains failed/missing guest evidence.
                    Ok(Ok(_)) => {}
                    // A panic joined the consumer but did not prove its inner reader joined.
                    // Host task drainage and claim-release authority remain separate.
                    Ok(Err(_)) => {
                        inner_facts_joined = false;
                    }
                    Err(_) => {
                        task.abort();
                        let _joined = task.await;
                        drained = false;
                        inner_facts_joined = false;
                    }
                }
            }
            if let Some(mut task) = self.host_fault.lock().await.take() {
                match tokio::time::timeout(Duration::from_secs(5), &mut task).await {
                    Ok(Ok(_)) => {}
                    Ok(Err(_)) => drained = false,
                    Err(_) => {
                        task.abort();
                        let _joined = task.await;
                        drained = false;
                    }
                }
            }
            if inner_facts_joined && drained {
                self.control.facts_drained();
            }
            let stopped = if let Some(sandbox) = self.sandbox.lock().await.as_mut() {
                sandbox.stop(Duration::ZERO).await.map(|_| ())
            } else {
                Ok(())
            };
            stopped?;
            interrupted?;
            let transient = self.agent.facts.parent().context("owned facts directory")?;
            if drained {
                match std::fs::remove_dir_all(transient) {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error.into()),
                }
            }
            let proof = HostReadback {
                vmm_gone: self.control.process_exited()?,
                cgroup_removed: absent(&Path::new("/sys/fs/cgroup/firecracker").join(&self.id))?,
                jail_removed: absent(&self.base.join("firecracker").join(&self.id))?,
                namespace_removed: absent(&Path::new("/run/netns").join(&self.id))?,
                uid_claim_released: self.control.claim_released()?,
                uid_processes_gone: self.control.uid_processes_gone()?,
                tasks_drained: drained,
                transient_files_removed: absent(transient)?,
            };
            if proof.complete() {
                *cleaned = Some(proof.clone());
            }
            Ok(proof)
        })
    }
}

fn absent(path: &Path) -> Result<bool> {
    match std::fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(true),
        Ok(_) => Ok(false),
        Err(error) => Err(error.into()),
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use crate::{fs::root_uid, protocol::RecipeDigest};
    use sha2::{Digest, Sha256};
    use std::os::unix::fs::MetadataExt;

    struct Cleanup(PathBuf);

    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _cleanup = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    #[ignore = "Linux root only, explicit OPENSWARM_NATIVE_TEST_ROOT, no guests"]
    fn native_stage_hands_off_new_and_existing_sealed_verification() {
        assert_eq!(root_uid(), 0);
        let base =
            std::env::var_os("OPENSWARM_NATIVE_TEST_ROOT").expect("explicit dedicated test root");
        let root = Directory::root(Path::new(&base)).unwrap();
        let owned = root
            .child(&format!("handoff-{}", hex::encode(rand::random::<[u8; 8]>())), 0o700, 0)
            .unwrap();
        let _cleanup = Cleanup(owned.path().into());
        let source = owned.child("source", 0o700, 0).unwrap();
        let target = owned.child("sealed", 0o700, 0).unwrap();
        std::fs::write(source.path().join("image"), b"image bytes").unwrap();
        let artifact = Artifact {
            file: "image".into(),
            sha256: RecipeDigest::from_bytes(Sha256::digest(b"image bytes").into()),
            max_bytes: 11,
        };
        // First copy and retained-file verification must both produce a proof whose captured
        // identity matches the final, guest-readable file accepted by the pinned provider.
        for _ in 0..2 {
            let (path, proof) =
                stage(&source, &target, &artifact, "rootfs.ext4", false, Class::Rootfs, None)
                    .unwrap();
            let metadata = std::fs::metadata(&path).unwrap();
            assert_eq!((metadata.uid(), metadata.nlink(), metadata.mode() & 0o777), (0, 1, 0o444));
            assert_ne!(
                metadata.ino(),
                std::fs::metadata(source.path().join("image")).unwrap().ino()
            );
            Firecracker::pinned(
                openswarm_sandbox::firecracker::Config {
                    kernel: path.clone(),
                    drives: target.path().into(),
                    chroot_base: owned.path().into(),
                },
                // Construction only: no tool is executed and no guest is started by this test.
                PinnedTools { firecracker: path.clone(), jailer: path.clone(), ip: path.clone() },
                8,
            )
            .unwrap()
            .with_verified_artifacts([(path, proof)])
            .unwrap();
        }
        let path = target.path().join("rootfs.ext4");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::write(&path, b"other bytes").unwrap();
        let error = stage(&source, &target, &artifact, "rootfs.ext4", false, Class::Rootfs, None)
            .err()
            .unwrap()
            .to_string();
        assert!(error.contains("differs from its registration"), "{error}");
    }

    #[test]
    #[ignore = "Linux root only, explicit OPENSWARM_NATIVE_TEST_ROOT, no guests"]
    fn native_factory_profile_preserves_staging_results_and_failures() {
        assert_eq!(root_uid(), 0);
        let base = std::env::var_os("OPENSWARM_NATIVE_TEST_ROOT").expect("dedicated root");
        let root = Directory::root(Path::new(&base)).unwrap();
        let owned = root
            .child(&format!("factory-profile-{}", hex::encode(rand::random::<[u8; 8]>())), 0o700, 0)
            .unwrap();
        let _cleanup = Cleanup(owned.path().into());
        let source = owned.child("source", 0o700, 0).unwrap();
        std::fs::write(source.path().join("image"), b"image bytes").unwrap();
        let artifact = Artifact {
            file: "image".into(),
            sha256: RecipeDigest::from_bytes(Sha256::digest(b"image bytes").into()),
            max_bytes: 11,
        };
        let mut failures = Vec::new();
        for enabled in [false, true] {
            let target = owned.child(if enabled { "observed" } else { "plain" }, 0o700, 0).unwrap();
            let (sender, records) = factory::channel();
            let mut profile = enabled.then(|| sender.profile(std::time::Instant::now()));
            if let Some(profile) = &mut profile {
                profile.enter();
            }
            for (name, executable, class, mode) in
                [("tool", true, Class::Tool, 0o500), ("rootfs.ext4", false, Class::Rootfs, 0o444)]
            {
                for _ in 0..2 {
                    let (path, _proof) = stage(
                        &source,
                        &target,
                        &artifact,
                        name,
                        executable,
                        class,
                        profile.as_mut(),
                    )
                    .unwrap();
                    let metadata = std::fs::metadata(&path).unwrap();
                    assert_eq!(
                        (metadata.uid(), metadata.nlink(), metadata.mode() & 0o777),
                        (0, 1, mode)
                    );
                    assert_eq!(std::fs::read(&path).unwrap(), b"image bytes");
                    assert_ne!(
                        metadata.ino(),
                        std::fs::metadata(source.path().join("image")).unwrap().ino()
                    );
                }
            }
            let path = target.path().join("rootfs.ext4");
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
            std::fs::write(&path, b"other bytes").unwrap();
            let reused = stage(
                &source,
                &target,
                &artifact,
                "rootfs.ext4",
                false,
                Class::Rootfs,
                profile.as_mut(),
            )
            .err()
            .unwrap()
            .to_string();
            let bad = Artifact { sha256: RecipeDigest::from_bytes([0; 32]), ..artifact.clone() };
            let fresh =
                stage(&source, &target, &bad, "bad.ext4", false, Class::Rootfs, profile.as_mut())
                    .err()
                    .unwrap()
                    .to_string();
            assert!(reused.contains("differs from its registration"));
            assert!(fresh.contains("differs from its registration"));
            failures.push((reused, fresh));
            if let Some(profile) = &mut profile {
                profile.finish(false);
                profile.returned();
            }
            drop(profile);
            if !enabled {
                assert!(matches!(records.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty)));
                continue;
            }
            let summary = records.try_recv().unwrap();
            assert_eq!(summary.worker_success, Some(false));
            let fresh_tool = summary.classes[Class::Tool as usize][Mode::Fresh as usize];
            assert_eq!((fresh_tool.attempted, fresh_tool.completed, fresh_tool.bytes), (1, 1, 11));
            assert!(fresh_tool.operations.iter().all(|v| v.calls == 1 && v.completed == 1));
            let reused_tool = summary.classes[Class::Tool as usize][Mode::Reused as usize];
            assert_eq!(
                (reused_tool.attempted, reused_tool.completed, reused_tool.bytes),
                (1, 1, 11)
            );
            for operation in factory::OPERATIONS {
                let total = reused_tool.operations[operation as usize];
                let expected = u64::from(matches!(operation, Operation::Verify));
                assert_eq!((total.calls, total.completed), (expected, expected));
            }
            let fresh = summary.classes[Class::Rootfs as usize][Mode::Fresh as usize];
            let reused = summary.classes[Class::Rootfs as usize][Mode::Reused as usize];
            for aggregate in [fresh, reused] {
                assert_eq!((aggregate.attempted, aggregate.completed, aggregate.bytes), (2, 1, 22));
                let verify = aggregate.operations[Operation::Verify as usize];
                assert_eq!((verify.calls, verify.completed), (2, 1));
            }
            for operation in [
                Operation::Copy,
                Operation::SyncBeforeMode,
                Operation::SetMode,
                Operation::SyncAfterMode,
            ] {
                let total = fresh.operations[operation as usize];
                assert_eq!((total.calls, total.completed), (2, 2));
            }
            let sync = fresh.operations[Operation::DirectorySync as usize];
            assert_eq!((sync.calls, sync.completed), (1, 1));
            for operation in [
                Operation::Copy,
                Operation::SyncBeforeMode,
                Operation::SyncAfterMode,
                Operation::DirectorySync,
            ] {
                assert_eq!(reused.operations[operation as usize].calls, 0);
            }
            assert_eq!(reused.operations[Operation::SetMode as usize].completed, 2);
        }
        assert_eq!(failures[0], failures[1], "profiling changed the staging errors");
    }
}
