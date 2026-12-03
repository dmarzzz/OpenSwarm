//! Portable, operator-owned native artifacts, separate from per-run state.
//!
//! A kit is a directory, not an executable recipe. Its externally pinned manifest
//! binds every artifact and a secret-free registration template. These commands
//! never execute an artifact, contact a provider, register a service or read a key.
//! The caller must trust the producer and ancestor directories. Hashes establish
//! byte identity, not provenance, compatibility or native admission.

use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::{Read as _, Write as _},
    os::unix::fs::{MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _},
    path::{Path, PathBuf},
};

use anyhow::{bail, ensure, Context as _, Result};
use clap::Subcommand;
use openswarm_proto::spec::SwarmSpec;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use super::{artifact_workers, lifecycle, register};

const SCHEMA: &str = "openswarm.native-kit.v1";
const TEXT_LIMIT: u64 = 1 << 20;
const FILE_LIMIT: u64 = 8 << 30;
const TOTAL_LIMIT: u64 = 32 << 30;
/// The admission planner of `src/native-fixture` (one source, also built standalone by its
/// `run.py`).
#[path = "../../../../../native-fixture/main.rs"]
#[allow(dead_code)]
mod fixture_plan;

const ARTIFACTS: &[&str] = &[
    "openswarm",
    "lifecycle-helper",
    "witness",
    "kernel",
    "firecracker",
    "jailer",
    "ip",
    "guest-image",
    "world-image",
    "nanocodex",
    "codex",
    "claude",
    "pi",
];

/// Offline preparation only. Native registration and admission remain separate.
#[derive(Subcommand)]
pub enum KitCmd {
    /// Copy installed build artifacts once. No spec, admission, key or run evidence is copied.
    Pack {
        #[arg(long)]
        input: PathBuf,
        /// The producer's exact Git commit, recorded as a declaration, not an attestation.
        #[arg(long)]
        source_revision: String,
        /// A new directory. Existing directories are never overwritten.
        #[arg(long)]
        out: PathBuf,
    },
    /// Rehash a kit against a digest obtained from its trusted producer.
    Verify {
        kit: PathBuf,
        #[arg(long)]
        digest: String,
    },
    /// Write fresh registration/spec/admission files using existing kit artifacts in place.
    Prepare {
        kit: PathBuf,
        #[arg(long)]
        digest: String,
        #[arg(long)]
        spec: PathBuf,
        /// Fresh admission for this host and workload; never inherited from the kit.
        #[arg(long)]
        admission: PathBuf,
        #[arg(long)]
        run_id: String,
        /// Optional host key path for real providers; contents are never read here.
        #[arg(long)]
        provider_key_source: Option<PathBuf>,
        /// A new directory on the eventual worker, separate from the kit and previous runs.
        #[arg(long)]
        out: PathBuf,
        /// A custom world: this run's world drive (`openswarm world drive`,
        /// `src/docs/WORLD_DRIVES.md`). It is decoded as data, copied to `<out>/world.drive` and
        /// becomes the identity both world guests verify; the world is never imported here.
        #[arg(long)]
        world_drive: Option<PathBuf>,
        /// Development lifecycle campaigns only: a JSON fault plan (`slow_start`,
        /// `slow_start_ms`, `stall_facts`, `fail_stop`, each naming agents such as
        /// `local/agent-3`) the root helper injects; refused outside a development admission.
        #[arg(long)]
        faults: Option<PathBuf>,
    },
    /// Admission for a resolved experiment from a fresh host probe and reviewed policy.
    /// Checks the externally pinned kit declaration before emitting any host-capacity plans;
    /// full artifact verification still runs after transfer. Reads data, writes JSON to stdout.
    Plan {
        #[arg(long)]
        probe: PathBuf,
        #[arg(long)]
        policy: PathBuf,
        #[arg(long)]
        artifacts: PathBuf,
        #[arg(long)]
        kit_manifest: PathBuf,
        #[arg(long)]
        digest: String,
        #[arg(long)]
        spec: PathBuf,
        /// A custom world's drive: its manifest resolves the spec and its bytes are charged as
        /// the world guests' private copy.
        #[arg(long)]
        world_drive: Option<PathBuf>,
    },
    /// Fork a native spec. Provider mode and sandbox are preserved.
    Fork {
        spec: PathBuf,
        #[arg(long)]
        out: PathBuf,
        #[arg(long)]
        name: String,
        #[arg(long)]
        agents: Option<u32>,
        #[arg(long)]
        episodes: Option<u32>,
        #[arg(long)]
        model: Option<String>,
    },
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    schema: String,
    declared_source_revision: String,
    registration_template: register::Input,
    artifacts: BTreeMap<String, Object>,
    /// A world's typed declaration, from kits built before per-run world drives; such kits are
    /// refused here (`read_manifest`) and run with their own binaries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    world_manifest: Option<serde_json::Value>,
}

/// The refusal for a kit that carries a world.
const KIT_WORLD: &str = "kits carry no world: the world drive is per run (`kit prepare --world-drive`, \
                         src/docs/WORLD_DRIVES.md); a kit built for one world runs with its own openswarm";

/// A run's world drive, read and decoded as data (never imported): the bytes, the registration
/// identity for a drive at `registered`, and the typed API 2 manifest.
pub struct RunDrive {
    pub bytes: Vec<u8>,
    pub bundle: register::WorldBundle,
    pub manifest: serde_json::Value,
}

/// Read `path` (one descriptor, bounded) and decode it strictly; `registered` is where the
/// registration will name it.
pub fn run_drive(path: &Path, registered: &Path) -> Result<RunDrive> {
    use openswarm_bundle::drive;
    let bytes = register::read_world_drive(path, false)?;
    let d = drive::decode(&bytes).map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))?;
    let manifest = d.bundle.manifest().clone();
    ensure!(
        manifest.get("api").and_then(serde_json::Value::as_u64) == Some(2),
        "world drive: an api 2 typed manifest is required"
    );
    let bundle = register::WorldBundle {
        bundle_sha256: d.bundle_sha256().as_str().to_owned(),
        entry: d.bundle.entry().to_owned(),
        drive_sha256: d.drive_sha256.as_str().to_owned(),
        drive: registered.to_path_buf(),
    };
    Ok(RunDrive { bytes, bundle, manifest })
}

/// The world guests' private copy of this run's drive, charged by its real size: `native-fixture`
/// charges `bundle` from a `world-bundle` artifact (`{path, bytes, sha256}`), and replaces any
/// such entry a caller's artifact list carried.
fn charge_drive(artifacts: &mut serde_json::Value, d: &RunDrive) {
    artifacts[register::WORLD_BUNDLE] = serde_json::json!({
        "path": d.bundle.drive, "bytes": d.bytes.len(), "sha256": d.bundle.drive_sha256,
    });
}

/// A custom world needs a drive and a built-in takes none.
fn check_drive_for(spec: &SwarmSpec, drive: Option<&RunDrive>) -> Result<()> {
    let builtin = openswarm_record::world::BUILTIN.contains(&spec.world.name.as_str());
    match drive {
        Some(_) if builtin => {
            bail!("--world-drive is for a custom world; {} is built in", spec.world.name)
        }
        None if !builtin => {
            bail!(
                "the custom world {} needs its --world-drive (`openswarm world drive`)",
                spec.world.name
            )
        }
        Some(d) => spec_names_entry(spec, &d.bundle.entry),
        None => Ok(()),
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Object {
    sha256: String,
    bytes: u64,
    executable: bool,
}

fn hex(value: &str, length: usize) -> bool {
    value.len() == length && value.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn regular(path: &Path, limit: u64) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .with_context(|| format!("open regular file {}", path.display()))?;
    let m = file.metadata()?;
    ensure!(m.is_file() && m.len() <= limit, "file type or size refused: {}", path.display());
    Ok(file)
}

fn text(path: &Path) -> Result<String> {
    let mut raw = String::new();
    regular(path, TEXT_LIMIT)?.take(TEXT_LIMIT + 1).read_to_string(&mut raw)?;
    ensure!(raw.len() as u64 <= TEXT_LIMIT, "text exceeds its byte bound");
    Ok(raw)
}

/// Copy/hash one opened regular file with bounded memory and a growth bound.
fn transfer(source: &Path, destination: Option<&Path>) -> Result<Object> {
    let mut source_file = regular(source, FILE_LIMIT)?;
    let before = source_file.metadata()?;
    let mut output = destination
        .map(|p| OpenOptions::new().write(true).create_new(true).mode(0o600).open(p))
        .transpose()?;
    let mut hash = Sha256::new();
    let mut size = 0_u64;
    let mut buffer = [0_u8; 65536];
    loop {
        let n = source_file.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        size += n as u64;
        ensure!(size <= before.len(), "artifact grew while being read");
        hash.update(&buffer[..n]);
        if let Some(output) = &mut output {
            output.write_all(&buffer[..n])?;
        }
    }
    let after = source_file.metadata()?;
    ensure!(
        size == before.len() &&
            after.len() == before.len() &&
            before.mtime() == after.mtime() &&
            before.mtime_nsec() == after.mtime_nsec() &&
            before.ctime() == after.ctime() &&
            before.ctime_nsec() == after.ctime_nsec(),
        "artifact changed while being read"
    );
    let executable = before.mode() & 0o111 != 0;
    if let Some(output) = output {
        output.set_permissions(fs::Permissions::from_mode(if executable {
            0o555
        } else {
            0o444
        }))?;
        output.sync_all()?;
    }
    Ok(Object { sha256: format!("{:x}", hash.finalize()), bytes: size, executable })
}

fn write_new(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut file = OpenOptions::new().write(true).create_new(true).mode(0o600).open(path)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(())
}

fn sync_dir(path: &Path) -> Result<()> {
    File::open(path)?.sync_all()?;
    Ok(())
}

fn output_path(path: &Path) -> Result<PathBuf> {
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let parent = parent.canonicalize()?;
    let leaf = path.file_name().context("output needs a directory name")?;
    let absolute = parent.join(leaf);
    ensure!(!absolute.try_exists()?, "output must be a new directory");
    Ok(absolute)
}

fn new_directory(path: &Path) -> Result<PathBuf> {
    let absolute = output_path(path)?;
    fs::create_dir(&absolute).context("output must be a new directory")?;
    sync_dir(absolute.parent().context("output needs a parent")?)?;
    Ok(absolute)
}

fn pack(input: &Path, revision: String, out: &Path) -> Result<String> {
    ensure!(hex(&revision, 40), "source revision must be an exact 40-character Git commit");
    let mut template = register::parse_input(&text(input)?)?;
    ensure!(template.warm.is_none(), "kits currently support the accepted cold profile only");
    for required in ["world-image", "witness", "lifecycle-helper"] {
        ensure!(
            template.artifacts.contains_key(required),
            "portable kit needs explicit {required} artifact"
        );
    }
    for name in template.artifacts.keys() {
        ensure!(ARTIFACTS.contains(&name.as_str()), "unknown kit artifact {name}");
    }
    ensure!(template.world.bundle.is_none() && template.world.manifest.is_none(), "{KIT_WORLD}");
    template.world.manifest = None;
    let out = new_directory(out)?;
    let objects = out.join("artifacts");
    fs::create_dir(&objects)?;
    let mut artifacts = BTreeMap::new();
    let mut total = 0;
    for (name, source) in &template.artifacts {
        let object = transfer(source, Some(&objects.join(name)))?;
        total += object.bytes;
        ensure!(total <= TOTAL_LIMIT, "kit exceeds its aggregate byte bound");
        artifacts.insert(name.clone(), object);
    }
    // The kit carries the host/guest profile, not a run, host admission or secret reference.
    template.run_id = "kit".into();
    template.spec = "/kit/spec.toml".into();
    template.admission = "/kit/admission.json".into();
    template.gateway = register::GatewayInput {
        mode: "mock".into(),
        upstream: None,
        models: vec![],
        provider_key_source: None,
    };
    for (name, path) in &mut template.artifacts {
        *path = Path::new("/kit/artifacts").join(name);
    }
    let manifest = Manifest {
        schema: SCHEMA.into(),
        declared_source_revision: revision,
        registration_template: template,
        artifacts,
        world_manifest: None,
    };
    let bytes = serde_json::to_vec_pretty(&manifest)?;
    ensure!(bytes.len() as u64 <= TEXT_LIMIT, "manifest exceeds its byte bound");
    sync_dir(&objects)?;
    // Manifest publication is last. An interrupted directory without it is not a kit.
    write_new(&out.join("kit.json"), &bytes)?;
    sync_dir(&out)?;
    Ok(format!("{:x}", Sha256::digest(bytes)))
}

fn read_manifest(path: &Path, digest: &str) -> Result<Manifest> {
    ensure!(hex(digest, 64), "kit digest must be 64 lowercase hex characters");
    let raw = text(path)?;
    ensure!(
        format!("{:x}", Sha256::digest(raw.as_bytes())) == digest,
        "kit manifest digest mismatch"
    );
    let value: serde_json::Value = serde_json::from_str(&raw)?;
    ensure!(
        value.get("world_manifest").is_none() &&
            value["registration_template"]["world"].get("bundle").is_none() &&
            !value["artifacts"]
                .as_object()
                .is_some_and(|a| a.contains_key(register::WORLD_BUNDLE)),
        "{KIT_WORLD}"
    );
    let manifest: Manifest = serde_json::from_value(value)?;
    ensure!(
        serde_json::to_vec_pretty(&manifest)? == raw.as_bytes(),
        "kit manifest is not canonical"
    );
    ensure!(
        manifest.schema == SCHEMA && hex(&manifest.declared_source_revision, 40),
        "unknown kit format or revision"
    );
    let template = &manifest.registration_template;
    ensure!(
        template.warm.is_none() && template.gateway.provider_key_source.is_none(),
        "kit contains run-only state"
    );
    ensure!(manifest.artifacts.keys().eq(template.artifacts.keys()), "kit artifact sets differ");
    register::parse_input(&toml::to_string(template)?)?;
    ensure!(template.world.manifest.is_none(), "kit template duplicates the world declaration");
    for required in ["world-image", "witness", "lifecycle-helper"] {
        ensure!(
            manifest.artifacts.contains_key(required),
            "portable kit needs explicit {required} artifact"
        );
    }
    Ok(manifest)
}

/// Check a local resolved preview against externally pinned kit metadata before provisioning.
/// Re-resolution uses the kit declaration; a caller's saved plan is never validation authority.
pub fn check_plan(
    plan: &crate::resolved::ResolvedPlan,
    manifest: &Path,
    digest: &str,
    world: Option<&serde_json::Value>,
) -> Result<()> {
    ensure!(
        plan.profile == crate::resolved::Profile::Native,
        "kit metadata requires the native profile"
    );
    let kit = read_manifest(manifest, digest)?;
    let resolved = register::resolve_native(&plan.spec, world)?;
    ensure!(
        resolved.effective_params == plan.effective_params,
        "world declaration differs from the run's world drive"
    );
    register::check_profile(&resolved.spec, &kit.registration_template)
}

fn verify(kit: &Path, digest: &str) -> Result<Manifest> {
    ensure!(fs::symlink_metadata(kit)?.is_dir(), "kit must be a real directory");
    let manifest = read_manifest(&kit.join("kit.json"), digest)?;
    ensure!(
        fs::symlink_metadata(kit.join("artifacts"))?.is_dir(),
        "artifact directory is not regular"
    );
    // Prefix totals belong to each ordered check. Pre-validating all pins here would let a
    // later malformed entry mask an earlier file failure. Saturation only affects already
    // invalid prefixes; the original per-file and aggregate bounds are checked before I/O.
    let mut total = 0_u64;
    let artifacts: Vec<_> = manifest
        .artifacts
        .iter()
        .map(|(name, expected)| {
            total = total.saturating_add(expected.bytes);
            (name, expected, total)
        })
        .collect();
    let results = artifact_workers::ordered(&artifacts, |&(name, expected, total)| -> Result<()> {
        ensure!(ARTIFACTS.contains(&name.as_str()), "unknown kit artifact {name}");
        ensure!(hex(&expected.sha256, 64) && expected.bytes <= FILE_LIMIT, "bad artifact pin");
        ensure!(total <= TOTAL_LIMIT, "kit exceeds its aggregate byte bound");
        let path = kit.join("artifacts").join(name);
        let actual = transfer(&path, None)?;
        ensure!(
            actual.sha256 == expected.sha256 &&
                actual.bytes == expected.bytes &&
                actual.executable == expected.executable,
            "kit artifact mismatch: {name}"
        );
        let m = fs::symlink_metadata(path)?;
        ensure!(
            m.is_file() && m.nlink() == 1 && m.mode() & 0o222 == 0,
            "kit artifacts must be read-only regular files without aliases"
        );
        Ok(())
    });
    for result in results {
        result?;
    }
    Ok(manifest)
}

/// The VMs a run starts: its agents and the live and replay world guests, within the helper's hard
/// bound (64). Registration sizes the helper's `guests` limit with it (a profile's fixed 8 refused
/// a 50-agent arm).
fn cohort_vms(agents: u32) -> Result<u32> {
    let vms = agents.checked_add(2).context("agent count overflows")?;
    let most = u32::try_from(openswarm_lifecycle::config::MAX_GUESTS).context("guest bound")?;
    ensure!(
        (3..=most).contains(&vms),
        "{agents} agents plus two world guests is outside the helper's 1..={most} guests"
    );
    Ok(vms)
}

/// A spec that names a world class (`path/to/task.py:Class`) must name the bundle entry's class.
fn spec_names_entry(spec: &SwarmSpec, entry: &str) -> Result<()> {
    if let Some((_, class)) = spec.world.name.rsplit_once(':') {
        let (_, entry_class) = entry.split_once(':').unwrap_or_default();
        ensure!(
            class == entry_class,
            "the spec's world class {class} is not the bundle's entry {entry}"
        );
    }
    Ok(())
}

fn native_spec(path: &Path) -> Result<SwarmSpec> {
    let spec = SwarmSpec::from_toml(&text(path)?).map_err(anyhow::Error::msg)?;
    ensure!(spec.sandbox.kind == "firecracker", "kit specs require sandbox.kind = firecracker");
    ensure!(
        spec.gateway.key_file.is_none(),
        "native specs cannot carry gateway.key_file; supply the host path at preparation"
    );
    ensure!(spec.agents.episodes > 0, "episodes must be positive");
    Ok(spec)
}

/// Validate the real gateway's URL/allowlist/caps parser without providing any file fields.
/// OpenAI/Anthropic key loading is deliberately excluded from this offline preparation.
fn check_gateway(spec: &SwarmSpec) -> Result<()> {
    use openswarm_gateway::config::{Config, Mode};

    let plans = crate::run::plan(spec)?;
    let mode: Mode =
        serde_json::from_value(serde_json::json!(spec.gateway.mode.as_deref().unwrap_or("mock")))?;
    let upstream = spec.gateway.upstream.as_deref().unwrap_or(match mode {
        Mode::Openai => "https://api.openai.com",
        Mode::Anthropic => "https://api.anthropic.com",
        Mode::Mock | Mode::Upstream => "",
    });
    ensure!(!upstream.contains('@'), "upstream must not include credentials");
    let config = Config::from_json(&serde_json::json!({
        "mode": if mode == Mode::Mock { "mock" } else { "upstream" },
        "upstream": upstream,
        "models": spec.gateway.models,
        "agent": {"rpm": spec.gateway.rpm,
            "tpm": spec.gateway.tpm, "max_output_tokens": spec.gateway.max_output_tokens.unwrap_or(openswarm_proto::spec::DEFAULT_MAX_OUTPUT_TOKENS)},
    }).to_string())?;
    if mode != Mode::Mock || !spec.gateway.models.is_empty() {
        for plan in plans.iter().filter(|p| p.client != "scripted") {
            let model = plan
                .settings
                .get("model")
                .context("agents with a gateway allowlist need an explicit model")?;
            ensure!(
                config.model_allowed(model),
                "agent model is absent from gateway.models; update the allowlist explicitly"
            );
        }
    }
    Ok(())
}

/// Dispatch portable kit operations. Printed results contain no provider key paths or contents.
pub fn run(command: KitCmd) -> Result<()> {
    match command {
        KitCmd::Pack { input, source_revision, out } => {
            let digest = pack(&input, source_revision, &out)?;
            println!("{}", serde_json::json!({"kit_digest": digest, "kit": out, "packed": true}));
        }
        KitCmd::Verify { kit, digest } => {
            let m = verify(&kit, &digest)?;
            println!(
                "{}",
                serde_json::json!({"verified": true, "kit_digest": digest, "artifacts": m.artifacts.len()})
            );
        }
        KitCmd::Fork { spec, out, name, agents, episodes, model } => {
            let base = spec.parent().unwrap_or(Path::new(".")).to_path_buf();
            let mut spec = native_spec(&spec)?;
            ensure!(!name.trim().is_empty(), "fork needs a name");
            spec.name = name;
            if let Some(value) = agents {
                spec.agents.count = value;
            }
            if let Some(value) = episodes {
                spec.agents.episodes = value;
            }
            if let Some(value) = model {
                // An unambiguous single-model fork changes the matching single allowlist entry.
                // Mixed-model runs keep their explicit allowlist and are checked below.
                if spec.gateway.models.len() == 1 &&
                    spec.agents.model.as_ref() == spec.gateway.models.first() &&
                    spec.agents.overrides.iter().all(|o| o.model.is_none())
                {
                    spec.gateway.models = vec![value.clone()];
                }
                spec.agents.model = Some(value);
            }
            let spec =
                crate::resolved::resolve(&spec, &base, crate::resolved::Profile::Native)?.spec;
            check_gateway(&spec)?;
            write_new(&out, toml::to_string_pretty(&spec)?.as_bytes())?;
            sync_dir(out.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new(".")))?;
            println!(
                "{}",
                serde_json::json!({"forked": out, "agents": spec.agents.count, "episodes": spec.agents.episodes, "build_required": false})
            );
        }
        KitCmd::Plan { probe, policy, artifacts, kit_manifest, digest, spec, world_drive } => {
            let kit = read_manifest(&kit_manifest, &digest)?;
            let spec = native_spec(&spec)?;
            let drive = world_drive
                .as_deref()
                .map(|p| run_drive(p, Path::new("/world-drive/world.drive")))
                .transpose()?;
            check_drive_for(&spec, drive.as_ref())?;
            let resolved = register::resolve_native(&spec, drive.as_ref().map(|d| &d.manifest))?;
            register::check_profile(&resolved.spec, &kit.registration_template)?;
            let agents = resolved.spec.agents.count;
            let load = |p: &Path| -> Result<serde_json::Value> {
                fixture_plan::read(p.to_str().context("a UTF-8 path")?)
                    .map_err(|e| anyhow::anyhow!("{}: {e}", p.display()))
            };
            let cohorts = fixture_plan::cohort(agents).map_err(|e| anyhow::anyhow!("{e}"))?;
            let mut artifacts = load(&artifacts)?;
            if let Some(d) = &drive {
                charge_drive(&mut artifacts, d);
            }
            let plans = fixture_plan::plans(&load(&probe)?, &load(&policy)?, &artifacts, &cohorts)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            println!("{}", serde_json::to_string(&plans)?);
        }
        KitCmd::Prepare {
            kit,
            digest,
            spec,
            admission,
            run_id,
            provider_key_source,
            out,
            world_drive,
            faults,
        } => {
            let manifest = verify(&kit, &digest)?;
            let spec = native_spec(&spec)?;
            let out = output_path(&out)?;
            let drive = world_drive
                .as_deref()
                .map(|p| run_drive(p, &out.join(register::WORLD_DRIVE_FILE)))
                .transpose()?;
            check_drive_for(&spec, drive.as_ref())?;
            let resolved = register::resolve_native(&spec, drive.as_ref().map(|d| &d.manifest))?;
            let spec = resolved.spec;
            check_gateway(&spec)?;
            let spec_bytes = toml::to_string_pretty(&spec)?.into_bytes();
            let admitted = register::load_admission(&admission)?;
            let mut input = manifest.registration_template;
            input.run_id = run_id;
            input.faults = faults
                .map(|p| -> Result<lifecycle::Faults> {
                    ensure!(fs::metadata(&p)?.len() <= 64 * 1024, "fault plan exceeds 64 KiB");
                    Ok(serde_json::from_slice(&fs::read(&p)?)?)
                })
                .transpose()?;
            input.gateway.mode = spec.gateway.mode.clone().unwrap_or_else(|| "mock".into());
            input.gateway.upstream = spec.gateway.upstream.clone();
            input.gateway.models = spec.gateway.models.clone();
            input.gateway.provider_key_source = provider_key_source;
            if input.gateway.mode != "mock" {
                ensure!(
                    input.gateway.provider_key_source.as_ref().is_some_and(|p| p.is_absolute()),
                    "real provider needs an absolute host provider-key-source path"
                );
            } else if input.gateway.provider_key_source.is_some() {
                bail!("mock runs must not carry a provider key path");
            }
            // the helper's guest bound comes from the spec, not the profile: its agents plus both
            // world guests the kit profile's bound stays the ceiling: a cohort larger
            // than the profile is refused here
            let wanted = spec.agents.count.saturating_add(2);
            ensure!(
                wanted <= input.limits.max_vms,
                "experiment needs {wanted} VMs including live/replay worlds; kit permits {}",
                input.limits.max_vms
            );
            input.limits.max_vms = cohort_vms(spec.agents.count)?;
            // the kit profile's guest is the ceiling; the spec sizes its own VMs within it (an
            // agent's memory budget is checked against the spec's size at
            // registration), so a 300-agent arm can run 512 MiB guests on a host that
            // could not hold 300 of the profile's 1024 MiB
            ensure!(spec.sandbox.cpus <= input.guest.cpus && spec.sandbox.memory_mib <= input.guest.memory_mib,
                "spec VM resources exceed the kit profile (cpus {} / {} MiB); prepare a separately reviewed profile",
                input.guest.cpus, input.guest.memory_mib);
            input.guest.cpus = spec.sandbox.cpus;
            input.guest.memory_mib = spec.sandbox.memory_mib;
            // registration takes the manifest from the drive itself (WORLD_DRIVES.md)
            input.world.bundle = drive.as_ref().map(|d| d.bundle.clone());
            let kit = kit.canonicalize()?;
            for (name, path) in &mut input.artifacts {
                *path = kit.join("artifacts").join(name);
            }
            // Resolve prospective paths without creating them. Every input, capacity and helper
            // constraint must pass the pure registration plan before any run state is written.
            input.spec = out.join("spec.toml");
            input.admission = out.join("admission.json");
            let input_text = toml::to_string_pretty(&input)?;
            let input = register::parse_input(&input_text)?;
            let digests = manifest
                .artifacts
                .iter()
                .map(|(name, object)| {
                    Ok((
                        name.clone(),
                        super::descriptor::Digest::parse(&format!("sha256:{}", object.sha256))?,
                    ))
                })
                .collect::<Result<BTreeMap<_, _>>>()?;
            register::plan_with_drive(
                input,
                spec_bytes.clone(),
                digests,
                admitted.clone(),
                drive.as_ref().map(|d| d.bytes.clone()),
            )?;
            let out = new_directory(&out)?;
            if let Some(d) = &drive {
                // the bytes decoded above, never the input path again
                write_new(&out.join(register::WORLD_DRIVE_FILE), &d.bytes)?;
                fs::set_permissions(
                    out.join(register::WORLD_DRIVE_FILE),
                    fs::Permissions::from_mode(0o444),
                )?;
            }
            write_new(&out.join("spec.toml"), &spec_bytes)?;
            write_new(&out.join("admission.json"), &serde_json::to_vec_pretty(&admitted)?)?;
            write_new(&out.join("registration.toml"), input_text.as_bytes())?;
            let receipt = serde_json::json!({"schema": "openswarm.native-kit-preparation.v1", "prepared": true,
                "kit_digest": digest, "spec_sha256": format!("{:x}", Sha256::digest(&spec_bytes)),
                "registration_sha256": format!("{:x}", Sha256::digest(input_text.as_bytes())),
                "world": drive.as_ref().map(|d| serde_json::json!({"bundle_sha256": d.bundle.bundle_sha256,
                    "drive_sha256": d.bundle.drive_sha256, "entry": d.bundle.entry})),
                "registered": false, "started": false, "native_acceptance": false});
            write_new(&out.join("prepared.json"), &serde_json::to_vec_pretty(&receipt)?)?;
            sync_dir(&out)?;
            println!("{receipt}");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const ECHO: &str =
        concat!(env!("CARGO_MANIFEST_DIR"), "/../../tests/fixtures/bundle-echo/bundle.json");

    fn spec(world: &str) -> SwarmSpec {
        SwarmSpec::from_toml(&format!(
            "name = \"t\"\n[world]\nname = \"{world}\"\n[agents]\ncount = 1\nclient = \"scripted\"\n\
             [sandbox]\nkind = \"firecracker\"\n"
        ))
        .unwrap()
    }

    struct Scratch(PathBuf);

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn packed(tag: &str) -> (Scratch, PathBuf, String) {
        let (root, mut input, _) = register::fixture::scratch(tag);
        let scratch = Scratch(root.clone());
        for name in ["witness", "lifecycle-helper"] {
            let path = root.join("bin").join(name);
            fs::write(&path, name).unwrap();
            input.artifacts.insert(name.into(), path);
        }
        let registration = root.join("registration.toml");
        fs::write(&registration, toml::to_string(&input).unwrap()).unwrap();
        let kit = root.join("kit");
        let digest = pack(&registration, "0".repeat(40), &kit).unwrap();
        (scratch, kit, digest)
    }

    fn replace_manifest(kit: &Path, manifest: &Manifest) -> String {
        let bytes = serde_json::to_vec_pretty(manifest).unwrap();
        let path = kit.join("kit.json");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        fs::write(&path, &bytes).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o444)).unwrap();
        format!("{:x}", Sha256::digest(bytes))
    }

    #[test]
    fn parallel_kit_verification_keeps_content_and_file_safety_checks() {
        let (scratch, kit, digest) = packed("kit-parallel-files");
        let valid = verify(&kit, &digest).unwrap();
        let artifact = kit.join("artifacts/firecracker");
        for field in ["sha256", "bytes", "executable"] {
            let mut changed = read_manifest(&kit.join("kit.json"), &digest).unwrap();
            let pin = changed.artifacts.get_mut("firecracker").unwrap();
            match field {
                "sha256" => pin.sha256 = "f".repeat(64),
                "bytes" => pin.bytes += 1,
                _ => pin.executable = !pin.executable,
            }
            let changed_digest = replace_manifest(&kit, &changed);
            assert_eq!(
                verify(&kit, &changed_digest).err().unwrap().to_string(),
                "kit artifact mismatch: firecracker"
            );
            assert_eq!(replace_manifest(&kit, &valid), digest);
        }
        fs::set_permissions(&artifact, fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(
            verify(&kit, &digest).err().unwrap().to_string(),
            "kit artifacts must be read-only regular files without aliases"
        );
        fs::set_permissions(&artifact, fs::Permissions::from_mode(0o444)).unwrap();
        let alias = kit.join("alias");
        fs::hard_link(&artifact, &alias).unwrap();
        assert_eq!(
            verify(&kit, &digest).err().unwrap().to_string(),
            "kit artifacts must be read-only regular files without aliases"
        );
        fs::remove_file(alias).unwrap();
        fs::remove_file(&artifact).unwrap();
        std::os::unix::fs::symlink(scratch.0.join("bin/firecracker"), &artifact).unwrap();
        assert_eq!(
            verify(&kit, &digest).err().unwrap().to_string(),
            format!("open regular file {}", artifact.display())
        );
    }

    #[test]
    fn earlier_file_error_precedes_later_pin_and_aggregate_refusals() {
        let (_scratch, kit, digest) = packed("kit-parallel-order");
        let mut manifest = read_manifest(&kit.join("kit.json"), &digest).unwrap();
        manifest.artifacts.get_mut("firecracker").unwrap().sha256 = "f".repeat(64);
        manifest.artifacts.get_mut("world-image").unwrap().sha256 = "invalid".into();
        let digest = replace_manifest(&kit, &manifest);
        assert_eq!(
            verify(&kit, &digest).err().unwrap().to_string(),
            "kit artifact mismatch: firecracker"
        );
        for expected in manifest.artifacts.values_mut() {
            expected.bytes = FILE_LIMIT;
        }
        let digest = replace_manifest(&kit, &manifest);
        assert_eq!(
            verify(&kit, &digest).err().unwrap().to_string(),
            "kit artifact mismatch: firecracker"
        );
        manifest.artifacts.get_mut("firecracker").unwrap().bytes = u64::MAX;
        let digest = replace_manifest(&kit, &manifest);
        assert_eq!(verify(&kit, &digest).err().unwrap().to_string(), "bad artifact pin");
    }

    #[test]
    fn the_guest_bound_is_the_specs_cohort() {
        assert_eq!(cohort_vms(5).unwrap(), 7);
        assert_eq!(cohort_vms(50).unwrap(), 52);
        assert_eq!(cohort_vms(1022).unwrap(), 1024, "the lifecycle's MAX_GUESTS with both worlds");
        assert!(cohort_vms(1023).is_err() && cohort_vms(0).is_err());
    }

    /// The generic host planner underlying `kit plan`: any cohort from a real probe (a
    /// g-16vcpu-64gb host, mapint-real2): 7 agents plan with and without their world pair; a
    /// cohort the host cannot hold is unavailable with the planner's reason; 0 agents is
    /// refused.
    #[test]
    fn generic_host_plan_can_hold_more_guests_than_a_particular_kit() {
        let f = |n: &str| {
            let p = format!(
                "{}/../../tests/fixtures/native-admission/{n}.json",
                env!("CARGO_MANIFEST_DIR")
            );
            fixture_plan::read(&p).unwrap()
        };
        let (probe, policy, artifacts) = (f("host-probe"), f("policy"), f("artifacts"));
        let plans = |n| {
            fixture_plan::plans(&probe, &policy, &artifacts, &fixture_plan::cohort(n).unwrap())
                .unwrap()
        };
        let seven = plans(7);
        let names: Vec<&str> = seven["plans"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["name"].as_str().unwrap())
            .collect();
        assert_eq!(
            names,
            ["7-agents-0-worlds", "7-agents-2-worlds"],
            "{}",
            seven["unavailable_plans"]
        );
        assert_eq!(seven["plans"][1]["manifest"]["agents"], 7);
        let big = plans(400);
        assert!(big["plans"].as_array().unwrap().is_empty());
        assert_eq!(big["unavailable_plans"].as_array().unwrap().len(), 2);
        assert!(fixture_plan::cohort(0).is_err());
    }

    /// `--world-drive`: the identity is the drive's own digests and the document's entry, read as
    /// data; a built-in world takes no drive, a custom world needs one, and a spec naming another
    /// class is refused. An API 1 document is refused.
    #[test]
    fn a_run_drive_is_read_as_data_and_matched_to_the_spec() {
        let dir = std::env::temp_dir().join(format!("osw-kit-drive-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let world = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../worlds/mapnet/world");
        let (doc, _) = crate::project::pack_dir(&world).unwrap();
        let bytes = openswarm_bundle::drive::encode(&doc).unwrap();
        let path = dir.join("mapnet.drive");
        fs::write(&path, &bytes).unwrap();
        let d = run_drive(&path, Path::new("/r/world.drive")).unwrap();
        assert_eq!(d.bundle.entry, "task:MapNet");
        assert_eq!(d.bundle.bundle_sha256, openswarm_bundle::drive::sha256(&doc));
        assert_eq!(d.bundle.drive_sha256, openswarm_bundle::drive::sha256(&bytes));
        assert_eq!(d.bundle.drive, Path::new("/r/world.drive"));
        check_drive_for(&spec("../world/task.py:MapNet"), Some(&d)).unwrap();
        let e = check_drive_for(&spec("w.py:Other"), Some(&d)).unwrap_err();
        assert!(e.to_string().contains("not the bundle's entry"), "{e}");
        let e = check_drive_for(&spec("market"), Some(&d)).unwrap_err();
        assert!(e.to_string().contains("built in"), "{e}");
        let e = check_drive_for(&spec("../world/task.py:MapNet"), None).unwrap_err();
        assert!(e.to_string().contains("--world-drive"), "{e}");
        check_drive_for(&spec("market"), None).unwrap();
        // an API 1 document (the echo fixture) is not a typed world
        let echo = openswarm_bundle::drive::encode(&fs::read(ECHO).unwrap()).unwrap();
        fs::write(dir.join("echo.drive"), echo).unwrap();
        let e = run_drive(&dir.join("echo.drive"), Path::new("/r")).err().unwrap();
        assert!(e.to_string().contains("api 2"), "{e}");
        // a file that is not a drive
        let e = run_drive(Path::new(ECHO), Path::new("/r")).err().unwrap();
        assert!(e.to_string().contains("world drive"), "{e}");
        // the planner charges the world guests' copy at the drive's real size
        let f = |n: &str| {
            fixture_plan::read(&format!(
                "{}/../../tests/fixtures/native-admission/{n}.json",
                env!("CARGO_MANIFEST_DIR")
            ))
            .unwrap()
        };
        let (probe, policy, mut artifacts) = (f("host-probe"), f("policy"), f("artifacts"));
        charge_drive(&mut artifacts, &d);
        let plans =
            fixture_plan::plans(&probe, &policy, &artifacts, &fixture_plan::cohort(3).unwrap())
                .unwrap();
        let world = plans["plans"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["manifest"]["live_world_guests"] == 1)
            .expect("3 agents with their world pair are admitted");
        let charged = world.to_string();
        assert!(
            charged.contains(&format!("\"cap_bytes\":{},\"name\":\"bundle\"", bytes.len())) ||
                charged.contains(&format!("\"name\":\"bundle\",\"cap_bytes\":{}", bytes.len())),
            "the bundle copy is charged at {} bytes",
            bytes.len()
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
