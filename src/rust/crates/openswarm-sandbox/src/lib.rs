//! openswarm-sandbox: the sandbox providers (SPEC §3.3, §5; ADR 0002; `docs/SANDBOXES.md`).
//!
//! A provider's whole job: given an agent, its edge socket and its facts socket path, start a
//! sandbox in which the guest's `swarm-init` can reach exactly that edge socket and nothing else,
//! stream the guest's facts back, and stop it with proof. The orchestrator (`openswarm run`) holds
//! a `Box<dyn Provider>` and never knows which backend it has; on the native profile the root
//! lifecycle helper (`openswarm-lifecycle`) drives the Firecracker backend, and the orchestrator
//! sees a remote adapter with the same traits. The crate depends on `openswarm-proto` (the
//! [`openswarm_proto::Fact`] types and the settings bounds) and `openswarm-admission` (readback
//! validation).
//!
//! ```text
//!   Provider::prepare(image) ──a digest, once per run──► PreparedImage (into manifest.json)
//!   Provider::start(AgentSandbox {edge, facts, settings}) ──► Sandbox
//!   Sandbox::facts() ──root's JSON lines, bounded──► FactStream ──► facts.jsonl, probes.jsonl
//!   Sandbox::stop(grace) ──kill, tear down, read back──► StopProof (into manifest.json)
//! ```
//!
//! Backends: [`firecracker::Firecracker`] (a KVM microVM per agent under the jailer: chroot, its
//! own uid and gid, an empty network namespace, a cgroup v2 leaf, seccomp; vsock only; Linux, as
//! root), [`apple::Apple`] (a Virtualization.framework VM per agent via `container`, the edge
//! socket relayed in, `--network none`), [`docker::Docker`] (prototyping only, shared kernel, no
//! network, read-only root, capabilities dropped) and [`process::Process`] (rehearsal only, no
//! isolation, a host-side facts shim). [`provider`] picks one by the spec's `sandbox.kind` with
//! [`Options`]; [`doctor`] is the host check per provider; [`snapshot`] the pristine Firecracker
//! templates and their restore. [`SETTINGS`] lists what a caller may pass to `swarm-init`;
//! [`valid_agent`] and [`sandbox_name`] are the name rules; [`StartStep`] times each step of a
//! start for `timings.jsonl`.
//!
//! Trust and invariants. The guest is the attacker: no backend gives it a network device, and the
//! edge socket is its one path out ([`EdgeAddr`]). Facts are believed because they arrive on root's
//! channel, not because of their content; the reader ([`FactStream`], bounded by [`FactsLimits`])
//! parses each line strictly on its raw bytes, checks the VMM's peer uid before the vsock
//! handshake, never reconnects once it succeeded, and ends cleanly only on `survivors`; anything
//! else is a [`FactsError`]. No silent fallback: `docker` and `process` are refused without the
//! spec's `sandbox.reason`, and `firecracker` fails closed. Every provider resolves the image to a
//! digest once per run, reads a started sandbox back before using it, and proves each stop by
//! reading back that nothing is left ([`StopProof`]). A setting a caller passes is checked against
//! [`SETTINGS`] and bounded; `agent`, `transport` and `facts` are the provider's own. A runtime's
//! CLI runs with a time limit, bounded output and no shell. The one `unsafe` module signals a
//! sandbox's processes and asks whether they are gone.

use std::{
    collections::BTreeMap,
    future::Future,
    net::SocketAddr,
    path::{Path, PathBuf},
    pin::Pin,
    time::{Duration, Instant},
};

use anyhow::{bail, Result};
use serde::Serialize;

pub mod apple;
mod cli;
pub mod docker;
mod docker_host;
pub mod doctor;
mod facts;
pub mod firecracker;
pub mod process;
pub mod snapshot;
pub mod startup;
mod sys;

pub use facts::{FactStream, FactsError, Limits as FactsLimits, LineError};

/// A boxed future: the provider traits are object safe, so the orchestrator holds a `Box<dyn
/// Provider>`.
pub type BoxFut<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// The guest image as the spec names it: a tag or a digest reference.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageSpec {
    pub reference: String,
}

/// The image resolved once per run and recorded in `manifest.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PreparedImage {
    /// What the provider runs (a tag it verifies on start, an image id, or the `swarm` binary for
    /// `process`).
    pub reference: String,
    /// The pinned digest: the image manifest for the platform (`apple`), the image id (`docker`),
    /// the sha256 of the `swarm` binary (`process`).
    pub digest: String,
    /// What `digest` is a digest of: `manifest`, `image-id` or `binary`.
    pub digest_of: &'static str,
    /// The index (manifest list) digest when the image has one; `apple` checks a started container
    /// against it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub index_digest: Option<String>,
    /// The runtime and its version, e.g. `container CLI 1.5.0`.
    pub runtime: String,
}

/// Where the agent's edge listener is on the host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EdgeAddr {
    /// `run/sock/<agent>/edge.sock`: `apple` relays it in; `docker` bind-mounts only this socket
    /// read-only into the agent's container.
    Unix(PathBuf),
    /// A loopback port: `process` only.
    Tcp(SocketAddr),
}

/// One agent's sandbox, as the orchestrator asks for it.
#[derive(Debug, Clone)]
pub struct AgentSandbox {
    /// The run id; part of every sandbox name so a run's leftovers can be found.
    pub run: String,
    /// The agent id (`local/agent-1`).
    pub agent: String,
    pub edge: EdgeAddr,
    /// The host-side facts path, `<dir>/facts.sock`, in a directory of its own. Docker validates
    /// this request path but keeps facts in a private guest tmpfs and reads them through its
    /// fixed root-only exec helper; it does not mount this host directory into the container.
    pub facts: PathBuf,
    pub cpus: u32,
    pub memory_mib: u32,
    pub image: PreparedImage,
    /// `swarm-init` settings by key without the prefix (`client`, `episodes`, `pids`, …;
    /// docs/GUEST.md). `agent`, `transport` and `facts` are the provider's own and are refused
    /// here.
    pub settings: BTreeMap<String, String>,
}

/// What the provider read back after teardown.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StopProof {
    pub provider: &'static str,
    pub sandbox: String,
    /// Each read-back, in order (e.g. `container inspect os-x-agent-1: not found`).
    pub checks: Vec<String>,
}

/// The end of one step of a provider's start on the host's monotonic clock. The orchestrator
/// writes each as a `timings.jsonl` host line `start.<step>`, timed from the previous step's end
/// (the first from the start permit), before the `start` line (`docs/specs/LIVE_API.md` §9.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StartStep {
    /// The timings phase, e.g. `start.run` or `start.verify`.
    pub phase: &'static str,
    pub end: Instant,
}

impl StartStep {
    /// The step `phase` ends now.
    pub fn now(phase: &'static str) -> StartStep {
        StartStep { phase, end: Instant::now() }
    }
}

pub trait Provider: Send + Sync {
    /// `firecracker | apple | docker | process`
    fn kind(&self) -> &'static str;
    /// Resolve the image to a digest and record it (once per run).
    fn prepare<'a>(&'a self, image: &'a ImageSpec) -> BoxFut<'a, Result<PreparedImage>>;
    /// Start one sandbox. Parallel starts are bounded by the provider (`start_parallel`).
    fn start<'a>(&'a self, a: &'a AgentSandbox) -> BoxFut<'a, Result<Box<dyn Sandbox>>>;
}

pub trait Sandbox: Send {
    fn id(&self) -> &str;
    /// The steps [`Provider::start`] went through, in order; empty when the provider records none
    /// (`docker`, `process`).
    fn start_steps(&self) -> &[StartStep] {
        &[]
    }
    /// The guest's facts, from its root (or, for `process`, from the host-side shim). Can be taken
    /// once.
    fn facts(&mut self) -> BoxFut<'_, Result<FactStream>>;
    /// Export bounded client logs before teardown. The destination is a host-owned directory;
    /// providers must never extract guest-controlled archive paths into it.
    fn collect_logs<'a>(&'a mut self, _destination: &'a Path) -> BoxFut<'a, Result<()>> {
        Box::pin(async { Ok(()) })
    }
    /// Stop (after `grace`, by force), tear down, and read back that nothing is left.
    fn stop(&mut self, grace: Duration) -> BoxFut<'_, Result<StopProof>>;
}

/// Settings a caller may pass to `swarm-init`; `agent`, `transport` and `facts` are set by the
/// provider.
pub const SETTINGS: &[&str] = &[
    "client",
    "policy",
    "model",
    "thinking",
    "episodes",
    "episode_timeout_s",
    "command",
    "command_row",
    "pids",
    "nofile",
    "fsize_mib",
    "mem_mib",
    "work_mib",
    "linger_s",
    "role",
    "world",
    "bundle_sha256",
    // the custom world's raw drive pin, checked by the guest over the whole device before it
    // decodes anything (`src/docs/WORLD_DRIVES.md`)
    "drive_sha256",
    // a custom world's `module:Class`, beside its `bundle_sha256` (swarm-init `settings.rs`)
    "entry",
    // the custom world's unpacked-bundle tmpfs, charged to the world guest's memory budget
    "bundle_mib",
    "python_sha256",
    "sdk_sha256",
    "cpu_quota",
    "tmp_mib",
    "headroom_mib",
    "output_cap_kib",
    "cpu_s",
    "facts_v",
    "facts_budget",
    "bind_wait_s",
    "bind_retry_ms",
];

/// The `OPENSWARM_*` environment for `swarm-init`: the provider's own keys plus the checked caller
/// settings.
pub(crate) fn guest_env(a: &AgentSandbox, own: &[(&str, String)]) -> Result<Vec<(String, String)>> {
    let mut env: Vec<(String, String)> =
        own.iter().map(|(k, v)| (format!("OPENSWARM_{}", k.to_uppercase()), v.clone())).collect();
    for (k, v) in &a.settings {
        if !SETTINGS.contains(&k.as_str()) {
            bail!("{}: setting {k:?} is not one a caller may pass (docs/GUEST.md)", a.agent);
        }
        if v.len() > openswarm_proto::spec::MAX_SETTING_BYTES ||
            v.bytes().any(|b| b == 0 || b == b'\n' || b == b'\r')
        {
            bail!("{}: setting {k} is over 16 KiB or holds a NUL or a line break", a.agent);
        }
        env.push((format!("OPENSWARM_{}", k.to_uppercase()), v.clone()));
    }
    Ok(env)
}

/// An agent id as the guest checks it: `[A-Za-z0-9._-]` segments, at most one `/`, 1..=64 bytes.
pub fn valid_agent(s: &str) -> bool {
    !s.is_empty() &&
        s.len() <= 64 &&
        s.split('/').count() <= 2 &&
        s.split('/').all(|p| {
            !p.is_empty() &&
                p != "." &&
                p != ".." &&
                p.bytes().all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
        })
}

/// `os-<run>-<agent short name>`: a sandbox name the runtimes accept (`[A-Za-z0-9][A-Za-z0-9_.-]*`,
/// ≤ 128 bytes).
pub fn sandbox_name(run: &str, agent: &str) -> Result<String> {
    if !valid_agent(agent) {
        bail!("agent id {agent:?} is not [A-Za-z0-9._-] (one optional '/') of 1..=64 bytes");
    }
    let short = agent.rsplit('/').next().unwrap_or(agent);
    let name = format!("os-{run}-{short}");
    if run.is_empty() ||
        name.len() > 128 ||
        !name.bytes().all(|c| c.is_ascii_alphanumeric() || b"_.-".contains(&c))
    {
        bail!("run id {run:?} gives sandbox name {name:?}: [A-Za-z0-9_.-], at most 128 bytes");
    }
    Ok(name)
}

/// A provider by kind. `docker` and `process` need the spec's `sandbox.reason` (P14): checked again
/// here.
pub fn provider(kind: &str, reason: Option<&str>, opts: Options) -> Result<Box<dyn Provider>> {
    if opts.fail_probe.is_some() && kind != "process" {
        bail!("{}: the process provider only (tests)", process::FAIL_PROBE_ENV);
    }
    match kind {
        "apple" => Ok(Box::new(apple::Apple::new(opts.start_parallel)?)),
        "docker" => Ok(Box::new(docker::Docker::new(reason, opts.start_parallel)?)),
        "process" => Ok(Box::new(
            process::Process::new(
                reason,
                opts.swarm_bin.ok_or_else(|| {
                    anyhow::anyhow!("process provider needs the host's swarm binary")
                })?,
                opts.work_root
                    .ok_or_else(|| anyhow::anyhow!("process provider needs a work directory"))?,
            )?
            .fail_probe(opts.fail_probe)?,
        )),
        "firecracker" => Ok(Box::new(firecracker::Firecracker::new(
            firecracker::Config::from_env(),
            opts.start_parallel,
        )?)),
        k => bail!("unknown sandbox kind {k:?}: firecracker, apple, docker or process"),
    }
}

/// What [`provider`] needs beyond the kind.
#[derive(Debug, Clone, Default)]
pub struct Options {
    pub start_parallel: u32,
    /// `process`: the host build of `swarm`.
    pub swarm_bin: Option<PathBuf>,
    /// `process`: per-agent home directories go under it.
    pub work_root: Option<PathBuf>,
    /// `process`, tests only: a probe to report failed ([`process::FAIL_PROBE_ENV`]).
    pub fail_probe: Option<String>,
}

/// P14 for the weaker providers: a non-empty reason or no provider.
pub(crate) fn require_reason(kind: &str, reason: Option<&str>) -> Result<String> {
    match reason.map(str::trim) {
        Some(r) if !r.is_empty() => Ok(r.to_string()),
        _ => bail!("sandbox.kind = \"{kind}\" is weaker than a microVM and needs sandbox.reason (no silent fallback)"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn agent(settings: &[(&str, &str)]) -> AgentSandbox {
        AgentSandbox {
            run: "r1".into(),
            agent: "local/agent-1".into(),
            edge: EdgeAddr::Unix("/tmp/e/edge.sock".into()),
            facts: "/tmp/f/facts.sock".into(),
            cpus: 1,
            memory_mib: 512,
            image: PreparedImage {
                reference: "i".into(),
                digest: "sha256:0".into(),
                digest_of: "manifest",
                index_digest: None,
                runtime: "t".into(),
            },
            settings: settings.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
        }
    }

    #[test]
    fn guest_env_takes_known_settings_only() {
        let a = agent(&[("client", "scripted"), ("episodes", "2")]);
        let e = guest_env(&a, &[("agent", "local/agent-1".into())]).unwrap();
        assert_eq!(
            e,
            [
                ("OPENSWARM_AGENT", "local/agent-1"),
                ("OPENSWARM_CLIENT", "scripted"),
                ("OPENSWARM_EPISODES", "2")
            ]
            .map(|(k, v)| (k.to_string(), v.to_string()))
        );
        let e = guest_env(&agent(&[("transport", "unix:/x")]), &[]).unwrap_err().to_string();
        assert_eq!(
            e,
            "local/agent-1: setting \"transport\" is not one a caller may pass (docs/GUEST.md)"
        );
        let e = guest_env(&agent(&[("model", "a\nb")]), &[]).unwrap_err().to_string();
        assert_eq!(e, "local/agent-1: setting model is over 16 KiB or holds a NUL or a line break");
    }

    #[test]
    fn sandbox_names() {
        assert_eq!(
            sandbox_name("market-8-20261013t1200", "local/agent-1").unwrap(),
            "os-market-8-20261013t1200-agent-1"
        );
        assert!(sandbox_name("r", "../x").is_err());
        assert!(sandbox_name("r un", "a").is_err());
        assert!(sandbox_name("", "a").is_err());
        assert!(sandbox_name(&"r".repeat(130), "a").is_err());
    }

    #[test]
    fn weaker_providers_need_a_reason() {
        let e = require_reason("process", Some("  ")).unwrap_err().to_string();
        assert_eq!(
            e,
            "sandbox.kind = \"process\" is weaker than a microVM and needs sandbox.reason (no silent fallback)"
        );
        assert_eq!(require_reason("docker", Some(" ci has no KVM ")).unwrap(), "ci has no KVM");
        assert!(provider("docker", None, Options::default()).is_err());
        assert!(provider("process", None, Options::default()).is_err());
        assert!(provider("vm", Some("x"), Options::default()).is_err());
    }
}
