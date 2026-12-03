//! `apple`: one Virtualization.framework VM per agent via Apple's `container` CLI (macOS ≥ 26, CLI
//! 1.5.x). The edge socket is relayed in by `--ssh` (the CLI's `SSH_AUTH_SOCK` is the agent's edge
//! socket; it appears in the guest at `/var/host-services/ssh-auth.sock`), the guest's facts socket
//! is published out with `--publish-socket`, and the guest has no network (`--network none`). SPEC
//! §3.3, ADR 0002, `docs/SANDBOXES.md`.

use std::{
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{anyhow, bail, Context, Result};
use serde_json::Value;
use tokio::sync::{watch, OnceCell, Semaphore};

use crate::{
    cli::{self, run, run_args},
    facts::{facts_dir, read_unix},
    AgentSandbox, BoxFut, EdgeAddr, FactStream, ImageSpec, PreparedImage, Provider, Sandbox,
    StartStep, StopProof,
};

const CLI: &str = "container";
/// The CLI minor version this provider was verified against (flags, JSON shapes, the `--ssh`
/// relay).
pub const VERIFIED_CLI: (u32, u32) = (1, 5);
const MIN_MACOS: u32 = 26;
pub const PLATFORM: &str = "linux/arm64";
const CLI_LIMIT: Duration = Duration::from_secs(60);
const PULL_LIMIT: Duration = Duration::from_secs(600);

pub struct Apple {
    starts: Semaphore,
    host: OnceCell<String>,
}

impl Apple {
    pub fn new(start_parallel: u32) -> Result<Apple> {
        if !cfg!(target_os = "macos") {
            bail!("the apple provider runs on macOS ≥ {MIN_MACOS} only");
        }
        Ok(Apple {
            starts: Semaphore::new(start_parallel.clamp(1, 64) as usize),
            host: OnceCell::new(),
        })
    }

    /// The host checks, once: macOS ≥ 26, the CLI at 1.5.x, its system service running. The runtime
    /// line on success.
    async fn host(&self) -> Result<&str> {
        self.host.get_or_try_init(host_check).await.map(String::as_str)
    }
}

/// Refuse a host this provider cannot run on, with an error that names the fix.
pub async fn host_check() -> Result<String> {
    let macos = macos_version().await?;
    if macos.0 < MIN_MACOS {
        bail!("apple needs macOS {MIN_MACOS} or later (this is macOS {}.{})", macos.0, macos.1);
    }
    let cli = cli_version().await?;
    if (cli.0, cli.1) != VERIFIED_CLI {
        bail!(
            "apple was verified with the container CLI {}.{}.x; this is {}.{}.{} (install 1.5.x: brew install container)",
            VERIFIED_CLI.0,
            VERIFIED_CLI.1,
            cli.0,
            cli.1,
            cli.2
        );
    }
    let st = run_args(CLI, &["system", "status"], CLI_LIMIT).await?;
    if !st.ok {
        bail!(
            "container's system service is not running ({}): run `container system start`",
            st.why()
        );
    }
    Ok(format!("container CLI {}.{}.{} on macOS {}.{}", cli.0, cli.1, cli.2, macos.0, macos.1))
}

pub async fn macos_version() -> Result<(u32, u32, u32)> {
    let o = run_args("sw_vers", &["-productVersion"], CLI_LIMIT)
        .await
        .context("sw_vers (is this macOS?)")?;
    cli::version_in(&o.stdout).ok_or_else(|| anyhow!("sw_vers said {:?}", o.stdout.trim()))
}

pub async fn cli_version() -> Result<(u32, u32, u32)> {
    if cli::which(CLI).is_none() {
        bail!("the `container` CLI is not installed (brew install container, then `container system start`)");
    }
    let o = run_args(CLI, &["--version"], CLI_LIMIT).await?;
    cli::version_in(&o.stdout)
        .ok_or_else(|| anyhow!("container --version said {:?}", o.stdout.trim()))
}

/// `container image inspect` → (index digest, the linux/arm64 manifest digest), or None when the
/// image is absent.
pub async fn image_digests(reference: &str) -> Result<Option<(String, String)>> {
    let o = run_args(CLI, &["image", "inspect", reference], CLI_LIMIT).await?;
    if !o.ok {
        if o.why().contains("not found") {
            return Ok(None);
        }
        bail!("container image inspect {reference}: {}", o.why());
    }
    let v: Value = serde_json::from_str(&o.stdout).context("container image inspect: not JSON")?;
    let img = v.as_array().and_then(|a| a.first()).unwrap_or(&v);
    let index = img["configuration"]["descriptor"]["digest"]
        .as_str()
        .context("image inspect: no descriptor digest")?;
    let manifests: Vec<&str> = img["variants"]
        .as_array()
        .map(|vs| {
            vs.iter()
                .filter(|v| {
                    v["platform"]["os"] == "linux" && v["platform"]["architecture"] == "arm64"
                })
                .filter_map(|v| v["digest"].as_str())
                .collect()
        })
        .unwrap_or_default();
    match manifests[..] {
        [m] => Ok(Some((index.to_string(), m.to_string()))),
        _ => {
            bail!("image {reference}: expected one {PLATFORM} manifest, found {}", manifests.len())
        }
    }
}

/// A reference `container` would fetch from a registry (has a registry host or a digest), not a
/// local build.
fn remote(reference: &str) -> bool {
    reference.contains("@sha256:") ||
        reference.split('/').next().is_some_and(|h| reference.contains('/') && h.contains('.'))
}

/// The sha256 a reference pins, if any.
fn pinned(reference: &str) -> Option<&str> {
    reference.split_once("@sha256:").map(|(_, d)| d)
}

impl Provider for Apple {
    fn kind(&self) -> &'static str {
        "apple"
    }

    fn prepare<'a>(&'a self, image: &'a ImageSpec) -> BoxFut<'a, Result<PreparedImage>> {
        Box::pin(async move {
            let runtime = self.host().await?.to_string();
            let r = image.reference.as_str();
            let mut found = image_digests(r).await?;
            if found.is_none() && remote(r) {
                let o = run_args(CLI, &["image", "pull", "--platform", PLATFORM, r], PULL_LIMIT)
                    .await?;
                if !o.ok {
                    bail!("container image pull {r}: {}", o.why());
                }
                found = image_digests(r).await?;
            }
            let Some((index, manifest)) = found else {
                bail!("image {r} is not in container's store: build it with `just guest` (or pull it)");
            };
            if let Some(d) = pinned(r) &&
                format!("sha256:{d}") != index &&
                format!("sha256:{d}") != manifest
            {
                bail!("image {r}: the store has index {index}, manifest {manifest}, neither is the pinned digest");
            }
            Ok(PreparedImage {
                reference: r.to_string(),
                digest: manifest,
                digest_of: "manifest",
                index_digest: Some(index),
                runtime,
            })
        })
    }

    fn start<'a>(&'a self, a: &'a AgentSandbox) -> BoxFut<'a, Result<Box<dyn Sandbox>>> {
        Box::pin(async move {
            self.host().await?;
            let name = crate::sandbox_name(&a.run, &a.agent)?;
            let EdgeAddr::Unix(edge) = &a.edge else {
                bail!("{}: apple needs a unix edge socket", a.agent)
            };
            check_socket(edge).with_context(|| format!("{}: edge socket", a.agent))?;
            let dir = facts_dir(&a.facts)?;
            make_private_dir(dir)?;
            if a.facts.exists() {
                bail!(
                    "{}: {} already exists (another sandbox's facts?)",
                    a.agent,
                    a.facts.display()
                );
            }
            let mut args: Vec<String> = [
                "run",
                "--detach",
                "--progress",
                "none",
                "--name",
                &name,
                "--platform",
                PLATFORM,
                "--network",
                "none",
                "--ssh",
                "--publish-socket",
                &format!("{}:{}", a.facts.display(), openswarm_proto::GUEST_FACTS_SOCK),
                "--cpus",
                &a.cpus.to_string(),
                "--memory",
                &format!("{}M", a.memory_mib),
                // Not --read-only: --publish-socket cannot reach a socket on a tmpfs, and the
                // guest must create its facts socket in /run/openswarm. The root
                // filesystem is this container's own copy, deleted at stop.
                "--tmpfs",
                "/tmp",
                "--tmpfs",
                "/work",
                "--label",
                &format!("openswarm.run={}", a.run),
            ]
            .iter()
            .map(|s| s.to_string())
            .collect();
            let own = [
                ("agent", a.agent.clone()),
                ("transport", format!("unix:{}", openswarm_proto::GUEST_EDGE_SOCK_APPLE)),
                ("facts", format!("unix:{}", openswarm_proto::GUEST_FACTS_SOCK)),
            ];
            for (k, v) in crate::guest_env(a, &own)? {
                args.push("--env".into());
                args.push(format!("{k}={v}"));
            }
            args.push(a.image.reference.clone());
            // The relay's source: the CLI forwards whatever SSH_AUTH_SOCK names, so this agent's
            // edge socket only.
            let env = [("SSH_AUTH_SOCK".to_string(), edge.display().to_string())];
            let started = {
                let _permit = self.starts.acquire().await?;
                match run(CLI, &args, &env, CLI_LIMIT).await {
                    Ok(o) => o,
                    Err(e) => {
                        // The VM may have started before the CLI call failed; never leave it behind
                        // under this name.
                        let _ = run_args(CLI, &["delete", "--force", &name], CLI_LIMIT).await;
                        return Err(e.context(format!("{}: container run", a.agent)));
                    }
                }
            };
            if !started.ok {
                let _ = run_args(CLI, &["delete", "--force", &name], CLI_LIMIT).await;
                bail!("{}: container run: {}", a.agent, started.why());
            }
            // `container run --detach` returned: the VM exists and its guest is booting
            let mut sb = AppleSandbox::new(name, a.facts.clone());
            sb.steps.push(StartStep::now("start.run"));
            if let Err(e) = verify(&sb.name, a, edge).await {
                let _ = sb.teardown(Duration::ZERO).await;
                return Err(e.context(format!(
                    "{}: the started container is not what was asked for",
                    a.agent
                )));
            }
            sb.steps.push(StartStep::now("start.verify"));
            Ok(Box::new(sb) as Box<dyn Sandbox>)
        })
    }
}

/// Read the started container back: the pinned image, no network, the relay and the published
/// socket as asked.
async fn verify(name: &str, a: &AgentSandbox, _edge: &Path) -> Result<()> {
    let c = inspect(name)
        .await?
        .ok_or_else(|| anyhow!("container inspect {name}: not found right after start"))?;
    let cfg = &c["configuration"];
    let digest = cfg["image"]["descriptor"]["digest"].as_str().unwrap_or("");
    let want = a.image.index_digest.as_deref().unwrap_or(&a.image.digest);
    if digest != want && digest != a.image.digest {
        bail!("image digest {digest:?}, prepared {want}");
    }
    if cfg["networks"].as_array().is_none_or(|n| !n.is_empty()) {
        bail!("networks {} (want none)", cfg["networks"]);
    }
    if cfg["ssh"] != true {
        bail!("ssh relay off");
    }
    let socks = cfg["publishedSockets"].as_array().cloned().unwrap_or_default();
    let want_sock = serde_json::json!([{
        "containerPath": openswarm_proto::GUEST_FACTS_SOCK, "hostPath": a.facts.display().to_string()
    }]);
    if Value::Array(socks.clone()) != want_sock {
        bail!("published sockets {socks:?}");
    }
    if !cfg["publishedPorts"].as_array().is_none_or(Vec::is_empty) {
        bail!("published ports {}", cfg["publishedPorts"]);
    }
    Ok(())
}

/// `container inspect <name>`: the container, or None when it does not exist.
pub async fn inspect(name: &str) -> Result<Option<Value>> {
    let o = run_args(CLI, &["inspect", name], CLI_LIMIT).await?;
    if !o.ok {
        if o.why().contains("not found") {
            return Ok(None);
        }
        bail!("container inspect {name}: {}", o.why());
    }
    let v: Value = serde_json::from_str(&o.stdout).context("container inspect: not JSON")?;
    Ok(v.as_array().and_then(|a| a.first()).cloned())
}

fn check_socket(p: &Path) -> Result<()> {
    use std::os::unix::fs::FileTypeExt;
    let m = std::fs::symlink_metadata(p).with_context(|| format!("{}", p.display()))?;
    if !m.file_type().is_socket() {
        bail!("{} is not a unix socket", p.display());
    }
    Ok(())
}

/// The host's facts directory: the provider's alone, 0700.
pub(crate) fn make_private_dir(dir: &Path) -> Result<()> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .with_context(|| format!("{}", dir.display()))?;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    Ok(())
}

struct AppleSandbox {
    name: String,
    facts: PathBuf,
    stop: watch::Sender<bool>,
    taken: bool,
    /// `start.run` (`container run` returned), `start.verify` (`container inspect` matched).
    steps: Vec<StartStep>,
}

impl AppleSandbox {
    fn new(name: String, facts: PathBuf) -> AppleSandbox {
        AppleSandbox { name, facts, stop: watch::channel(false).0, taken: false, steps: Vec::new() }
    }

    /// `container stop -t <grace>`, `container delete --force`, then read back: inspect must say
    /// not found.
    async fn teardown(&mut self, grace: Duration) -> Result<StopProof> {
        let _ = self.stop.send(true);
        let mut checks = Vec::new();
        let t = grace.as_secs().max(1).to_string();
        // A failed stop (even an Err from the CLI call) still goes on to `delete --force`.
        let stopped =
            match run_args(CLI, &["stop", "--time", &t, &self.name], CLI_LIMIT + grace).await {
                Ok(o) if o.ok => "ok".to_string(),
                Ok(o) => o.why(),
                Err(e) => format!("{e:#}"),
            };
        checks.push(format!("container stop --time {t} {}: {stopped}", self.name));
        let o = run_args(CLI, &["delete", "--force", &self.name], CLI_LIMIT).await?;
        if !o.ok && !o.why().contains("not found") {
            bail!("container delete --force {}: {}", self.name, o.why());
        }
        checks.push(format!("container delete --force {}: ok", self.name));
        if inspect(&self.name).await?.is_some() {
            bail!("container inspect {}: still there after delete", self.name);
        }
        checks.push(format!("container inspect {}: not found", self.name));
        let _ = std::fs::remove_file(&self.facts);
        if self.facts.exists() {
            bail!("{} is still there", self.facts.display());
        }
        checks.push(format!("{}: removed", self.facts.display()));
        Ok(StopProof { provider: "apple", sandbox: self.name.clone(), checks })
    }
}

impl Sandbox for AppleSandbox {
    fn id(&self) -> &str {
        &self.name
    }

    fn start_steps(&self) -> &[StartStep] {
        &self.steps
    }

    fn facts(&mut self) -> BoxFut<'_, Result<FactStream>> {
        Box::pin(async move {
            if std::mem::replace(&mut self.taken, true) {
                bail!("facts were already taken");
            }
            Ok(read_unix(self.facts.clone(), self.stop.subscribe()))
        })
    }

    fn stop(&mut self, grace: Duration) -> BoxFut<'_, Result<StopProof>> {
        Box::pin(self.teardown(grace))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn references() {
        assert!(!remote("openswarm-guest:dev"));
        assert!(remote("ghcr.io/dmarzzz/openswarm-guest:0.1"));
        assert!(remote("openswarm-guest@sha256:abcd"));
        assert_eq!(pinned("x@sha256:abcd"), Some("abcd"));
        assert_eq!(pinned("x:tag"), None);
    }
}
