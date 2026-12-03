//! One validated experiment plan for the CLI, development launch and native registration.
//! Resolution reads bounded declarative data only; it never starts a world or a provider.

use std::{collections::BTreeMap, io::Read, os::unix::fs::OpenOptionsExt, path::Path};

use anyhow::{bail, Context, Result};
use clap::ValueEnum;
use openswarm_proto::spec::SwarmSpec;
use serde::Serialize;
use serde_json::Value;

use crate::run::{self, AgentPlan};

/// The launch contract, independent of which machine resolves it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Profile {
    Development,
    Native,
}

impl Profile {
    pub fn for_spec(spec: &SwarmSpec) -> Self {
        if spec.sandbox.kind == "firecracker" {
            Self::Native
        } else {
            Self::Development
        }
    }
}

/// Validated settings, with defaults made explicit. Requested world parameters remain separate
/// from their effective display values: presence can itself be meaningful to a world.
#[derive(Debug, Clone, Serialize)]
pub struct ResolvedPlan {
    pub schema: &'static str,
    pub profile: Profile,
    pub spec: SwarmSpec,
    pub agents: Vec<AgentPlan>,
    pub effective_params: BTreeMap<String, Value>,
    pub required_vms: u32,
    pub required_sandboxes: u32,
    /// Process rehearsal enforces no resource isolation; Docker limits the whole container.
    pub resource_scope: &'static str,
    pub observe_live: bool,
    /// Built-ins declare these as data. Custom worlds report them at their guest handshake.
    pub effective_budget: Option<BTreeMap<String, Value>>,
    pub effective_channels: Option<Value>,
}

/// Resolve a spec using the built-in declarations or its adjacent custom `manifest.json`.
pub fn resolve(spec: &SwarmSpec, base: &Path, profile: Profile) -> Result<ResolvedPlan> {
    spec.check().map_err(anyhow::Error::msg)?;
    if openswarm_record::world::BUILTIN.contains(&spec.world.name.as_str()) {
        return finish(
            spec,
            profile,
            openswarm_proto::params::validate_world_params(
                &spec.world.name,
                &spec.world.params,
                spec.agents.count,
            )
            .map_err(anyhow::Error::msg)?,
        );
    }
    let (file, _) = spec.world.name.rsplit_once(':').context(
        "world.name is not a built-in; use path/to/world.py:Class with a typed manifest.json",
    )?;
    let path = base.join(file);
    let manifest =
        path.parent().context("world.name has no parent directory")?.join("manifest.json");
    // a code mod's manifest extends its base's declaration (`mods`)
    let data = crate::mods::effective_manifest(&manifest)?;
    resolve_with_schema(spec, profile, &data)
}

/// Resolve custom parameters against a manifest already bound to a verified native kit.
/// Callers must check its identity against the kit's world bundle before admitting resources.
pub fn resolve_with_schema(
    spec: &SwarmSpec,
    profile: Profile,
    manifest: &Value,
) -> Result<ResolvedPlan> {
    spec.check().map_err(anyhow::Error::msg)?;
    if openswarm_record::world::BUILTIN.contains(&spec.world.name.as_str()) {
        bail!("world manifest cannot replace a built-in world's pinned parameter declaration");
    }
    let (file, class) = spec
        .world
        .name
        .rsplit_once(':')
        .context("world.name must name a file.py:Class for a custom manifest")?;
    let module = Path::new(file)
        .file_stem()
        .and_then(|v| v.to_str())
        .context("world.name has no module name")?;
    if manifest.get("entry").and_then(Value::as_str) != Some(format!("{module}:{class}").as_str()) {
        bail!("world manifest entry does not match world.name");
    }
    openswarm_bundle::validate_manifest(manifest).map_err(anyhow::Error::msg)?;
    if manifest.get("api").and_then(Value::as_u64) != Some(2) {
        bail!("world manifest api 2 with typed params is required for new launches; rebuild the world bundle and kit");
    }
    let effective = openswarm_proto::params::validate_schema_params(
        manifest,
        &spec.world.params,
        spec.agents.count,
    )
    .map_err(anyhow::Error::msg)?;
    finish(spec, profile, effective)
}

/// Read a bounded declaration without importing or executing the world it describes.
pub fn read_manifest(path: &Path) -> Result<Value> {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .with_context(|| {
            format!(
                "world manifest {}: provide an api 2 typed manifest before launch",
                path.display(),
            )
        })?;
    if !file.metadata()?.is_file() {
        bail!("world manifest must be a regular file");
    }
    let mut bytes = Vec::new();
    file.take(1_048_577).read_to_end(&mut bytes)?;
    if bytes.len() > 1_048_576 {
        bail!("world manifest exceeds 1 MiB");
    }
    let data = openswarm_record::strict::parse(&bytes)
        .context("world manifest JSON must be unambiguous and bounded")?;
    Ok(data.get("manifest").unwrap_or(&data).clone())
}

fn finish(
    spec: &SwarmSpec,
    profile: Profile,
    effective_params: BTreeMap<String, Value>,
) -> Result<ResolvedPlan> {
    if let Some(upstream) = &spec.gateway.upstream {
        openswarm_gateway::config::validate_upstream(upstream)?;
    }
    if spec.limits.max_body_bytes.is_some() {
        bail!("limits.max_body_bytes is unsupported; the edge has separate fixed world/model body bounds");
    }
    if spec.limits.tool_output_bytes.is_some() {
        bail!(
            "limits.tool_output_bytes is unsupported; remove it instead of assuming it is enforced"
        );
    }
    match profile {
        Profile::Native => {
            if spec.sandbox.start_parallel > 8 {
                bail!("sandbox.start_parallel must be 1..=8 for the native helper");
            }
            if spec.gateway.key_file.is_some() {
                bail!("gateway.key_file is unsupported for native; use the host's --provider-key-file sealing flow");
            }
            if spec.sandbox.kind != "firecracker" {
                bail!("native profile requires sandbox.kind = firecracker");
            }
            if !spec.observe.live {
                bail!("observe.live = false is unsupported by the native profile");
            }
            if spec.sandbox.image.is_some() {
                bail!("sandbox.image is unsupported for native; the verified kit pins its guest images");
            }
        }
        Profile::Development => {
            if spec.sandbox.kind == "firecracker" {
                bail!("firecracker requires the native profile and a registered deployment");
            }
            if !openswarm_record::world::BUILTIN.contains(&spec.world.name.as_str()) &&
                spec.sandbox.kind != "docker"
            {
                bail!("a world of your own runs in a Docker world container (sandbox.kind = \"docker\") or a native world guest");
            }
            if spec.sandbox.kind == "process" && spec.sandbox.image.is_some() {
                bail!("sandbox.image is unsupported by the process rehearsal profile");
            }
        }
    }
    let mut spec = spec.clone();
    spec.world.seed.get_or_insert(serde_json::json!(0));
    let edge = openswarm_edge::config::Limits::default();
    spec.limits.edge_rps.get_or_insert(edge.rps);
    spec.limits.edge_burst.get_or_insert(edge.burst);
    if profile == Profile::Development {
        spec.limits.pids.get_or_insert(256);
    }
    if profile == Profile::Native {
        spec.gateway.mode.get_or_insert_with(|| "mock".into());
    }
    if spec.gateway.upstream.is_none() &&
        let Some(mode) = &spec.gateway.mode
    {
        let mode: openswarm_gateway::config::Mode =
            serde_json::from_value(serde_json::json!(mode))?;
        spec.gateway.upstream = mode.default_upstream().map(str::to_owned);
    }
    let mut agents = run::plan(&spec)?;
    if spec.gateway.mode.is_some() {
        spec.gateway
            .max_output_tokens
            .get_or_insert(openswarm_proto::spec::DEFAULT_MAX_OUTPUT_TOKENS);
        spec.gateway.record_bodies.get_or_insert(profile == Profile::Development);
        if spec.gateway.models.is_empty() {
            spec.gateway.models = agents
                .iter()
                .filter_map(|a| a.settings.get("model"))
                .cloned()
                .collect::<std::collections::BTreeSet<_>>()
                .into_iter()
                .collect();
        }
    } else if spec.gateway.key_file.is_some() ||
        spec.gateway.upstream.is_some() ||
        spec.gateway.rpm.is_some() ||
        spec.gateway.tpm.is_some() ||
        spec.gateway.max_output_tokens.is_some() ||
        !spec.gateway.models.is_empty() ||
        spec.gateway.record_bodies.is_some()
    {
        bail!("gateway.mode is required when gateway settings are supplied");
    }
    if spec.gateway.mode.as_deref().is_some_and(|m| m != "mock") && spec.gateway.models.is_empty() {
        bail!(
            "gateway.models must allow at least one model outside mock mode (or set agents.model)"
        );
    }
    if profile == Profile::Development {
        let limits = run::guest_limits(&spec)?;
        for agent in &mut agents {
            for (k, v) in &limits {
                agent.settings.entry(k.clone()).or_insert_with(|| v.clone());
            }
            if spec.sandbox.kind == "docker" {
                openswarm_sandbox::docker::prototype_budgets(&agent.settings)
                    .context("Docker prototype cannot retain this agents.episodes workload")?;
            }
        }
        if spec.sandbox.kind != "process" {
            spec.sandbox.image.get_or_insert_with(|| run::DEFAULT_IMAGE.into());
        }
    }
    let builtin = openswarm_record::world::BUILTIN.contains(&spec.world.name.as_str());
    let (effective_budget, effective_channels) = if builtin {
        let (mut budget, mut channels) = openswarm_proto::params::world_defaults(&spec.world.name)
            .map_err(anyhow::Error::msg)?;
        budget.extend(spec.world.budget.clone());
        channels.extend(spec.world.channels.clone());
        let config = openswarm_engine::config::expand(&serde_json::json!({
            "agents": spec.agents.count, "teams": spec.world.teams,
        }))?;
        let ids: Vec<String> = config["agents"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect();
        let teams: Vec<(String, Vec<String>)> = config
            .get("teams")
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
            .map(|(name, members)| {
                (
                    name.clone(),
                    members
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|v| v.as_str().unwrap().to_string())
                        .collect(),
                )
            })
            .collect();
        let channel_config = serde_json::to_value(channels)?;
        let effective =
            openswarm_engine::channels::Channels::new(Some(&channel_config), &ids, &teams)?.terms();
        (Some(budget), Some(effective))
    } else {
        (None, None)
    };
    if spec.world.name == "relay" &&
        effective_channels
            .as_ref()
            .is_some_and(|c| c["topology"] != "none" || c["public"] != false)
    {
        bail!("world.channels: relay requires topology = none and public = false");
    }
    let required_sandboxes = spec.agents.count + if profile == Profile::Native { 2 } else { 0 };
    let (required_vms, resource_scope) = match spec.sandbox.kind.as_str() {
        "process" => (0, "none: trusted unsandboxed rehearsal"),
        "docker" => (0, "container: shared kernel, prototyping only"),
        _ => (required_sandboxes, "guest: native acceptance requires independent host evidence"),
    };
    let plan = ResolvedPlan {
        schema: "openswarm.resolved-plan/1",
        profile,
        required_vms,
        required_sandboxes,
        resource_scope,
        observe_live: spec.observe.live,
        effective_budget,
        effective_channels,
        spec,
        agents,
        effective_params,
    };
    // The host wrapper consumes this exact compact document. Count its real encoding,
    // including escaping of command JSON inside per-agent settings, before any launch.
    if serde_json::to_vec(&plan)?.len() >= 4 * 1024 * 1024 {
        bail!("resolved plan exceeds 4 MiB; reduce agents.count, command size or parameter data");
    }
    Ok(plan)
}

/// CLI check/preview entry: validation completes before any output directory is created.
pub fn load(
    path: &Path,
    profile: Option<Profile>,
    manifest: Option<&Path>,
) -> Result<ResolvedPlan> {
    let text = read_spec(path)?;
    let spec = SwarmSpec::from_toml(&text).map_err(anyhow::Error::msg)?;
    let profile = profile.unwrap_or_else(|| Profile::for_spec(&spec));
    match manifest {
        Some(path) => resolve_with_schema(&spec, profile, &read_manifest(path)?),
        None => resolve(&spec, path.parent().unwrap_or(Path::new(".")), profile),
    }
}

/// Bound source input before TOML parsing; named pipes and symlinks are refused.
pub fn read_spec(path: &Path) -> Result<String> {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .with_context(|| path.display().to_string())?;
    if !file.metadata()?.is_file() {
        bail!("spec must be a regular file");
    }
    let mut text = String::new();
    file.take(1_048_577).read_to_string(&mut text)?;
    if text.len() > 1_048_576 {
        bail!("spec exceeds 1 MiB");
    }
    // a spec with `[[sweep]]` tables is its base arm here; `openswarm sweep` expands the arms
    Ok(crate::sweep::strip(&text).0)
}
