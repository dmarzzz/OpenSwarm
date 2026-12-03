//! `process`: rehearsal only, no isolation (SPEC §3.3). `swarm rehearse` runs directly as a child
//! of the host, in its own process group, with `OPENSWARM_EDGE` pointing at the agent's loopback
//! TCP edge port. There is no `swarm-init`, so the facts come from a host-side shim: it reports
//! `ready` and `done` itself (from the child's exit status; on a non-zero exit, with the runner's
//! own last `{"done":true,"why":…}` line from its log, the reason it gave) and marks every probe
//! `skipped: process provider: no confinement`. Refused without the spec's `sandbox.reason` (P14).

use std::{
    path::PathBuf,
    process::Stdio,
    time::{Duration, Instant},
};

use anyhow::{bail, Context, Result};
use openswarm_proto::Fact;
use sha2::{Digest, Sha256};
use tokio::{
    io::AsyncReadExt,
    process::Command,
    sync::{mpsc, watch},
};

use crate::{
    sys, AgentSandbox, BoxFut, EdgeAddr, FactStream, ImageSpec, PreparedImage, Provider, Sandbox,
    StopProof,
};

/// The probes `swarm-init` runs in a guest (docs/GUEST.md), each reported skipped here.
pub const PROBES: &[&str] = &[
    "root/no-iface",
    "root/no-tcp-out",
    "root/no-dns",
    "root/edge-rules",
    "root/facts-private",
    "agent/no-iface",
    "agent/no-tcp-out",
    "agent/no-dns",
    "agent/edge-rules",
    "agent/forged-agent-ignored",
    "agent/facts-closed",
    "agent/no-privs",
    "agent/no-root-files",
    "agent/path-readonly",
];
/// The detail of every probe here: no check ran, so nothing is confined.
pub const SKIPPED: &str = "skipped: process provider: no confinement";
/// Settings the runner reads on the host; the rest are `swarm-init`'s limits, which nothing
/// enforces here.
const RUNNER_SETTINGS: &[&str] =
    &["client", "policy", "model", "thinking", "episodes", "episode_timeout_s", "command"];
/// The most of the runner's own output kept in `<home>/runner.log`.
const RUNNER_LOG_CAP: u64 = 1 << 20;

/// The test-only setting that makes the shim fail one probe, as a guest whose confinement is broken
/// would.
pub const FAIL_PROBE_ENV: &str = "OPENSWARM_TEST_FAIL_PROBE";

pub struct Process {
    reason: String,
    swarm: PathBuf,
    work_root: PathBuf,
    fail_probe: Option<String>,
}

impl Process {
    /// `swarm`: the host build of the `swarm` binary. `work_root`: per-agent home directories are
    /// made under it.
    pub fn new(reason: Option<&str>, swarm: PathBuf, work_root: PathBuf) -> Result<Process> {
        let reason = crate::require_reason("process", reason)?;
        Ok(Process { reason, swarm, work_root, fail_probe: None })
    }

    /// Tests only: report probe `name` failed (one of [`PROBES`]), so the preflight path can be
    /// driven end to end. It can only make a run stop, never let one start.
    pub fn fail_probe(mut self, name: Option<String>) -> Result<Process> {
        if let Some(n) = &name &&
            !PROBES.contains(&n.as_str())
        {
            bail!("{FAIL_PROBE_ENV}={n:?} is not a probe name ({})", PROBES.join(", "));
        }
        self.fail_probe = name;
        Ok(self)
    }
}

impl Provider for Process {
    fn kind(&self) -> &'static str {
        "process"
    }

    fn prepare<'a>(&'a self, _image: &'a ImageSpec) -> BoxFut<'a, Result<PreparedImage>> {
        Box::pin(async move {
            // No image: the "image" is the host's `swarm` binary, pinned by its sha256.
            let bytes = tokio::fs::read(&self.swarm)
                .await
                .with_context(|| format!("{}", self.swarm.display()))?;
            Ok(PreparedImage {
                reference: self.swarm.display().to_string(),
                digest: format!("sha256:{}", hex::encode(Sha256::digest(&bytes))),
                digest_of: "binary",
                index_digest: None,
                runtime: format!("process (no isolation: {})", self.reason),
            })
        })
    }

    fn start<'a>(&'a self, a: &'a AgentSandbox) -> BoxFut<'a, Result<Box<dyn Sandbox>>> {
        Box::pin(async move {
            let id = crate::sandbox_name(&a.run, &a.agent)?;
            let EdgeAddr::Tcp(addr) = &a.edge else {
                bail!("{}: the process provider needs a TCP edge address", a.agent)
            };
            if !addr.ip().is_loopback() {
                bail!("{}: edge {addr} is not loopback", a.agent);
            }
            let mut ignored = Vec::new();
            let mut env = vec![
                ("PATH".to_string(), "/usr/bin:/bin".to_string()),
                ("LANG".to_string(), "C.UTF-8".to_string()),
                ("NO_COLOR".to_string(), "1".to_string()),
                ("OPENAI_BASE_URL".to_string(), format!("http://{addr}/v1")),
                ("OPENAI_API_KEY".to_string(), "openswarm-guest-has-no-key".to_string()),
                ("OPENSWARM_EDGE".to_string(), format!("http://{addr}")),
            ];
            for (k, v) in crate::guest_env(a, &[("agent", a.agent.clone())])? {
                let key = k.trim_start_matches("OPENSWARM_").to_lowercase();
                if key == "agent" || RUNNER_SETTINGS.contains(&key.as_str()) {
                    env.push((k, v));
                } else {
                    ignored.push(key);
                }
            }
            let home = self.work_root.join(&id);
            private_dir(&self.work_root)?;
            private_dir(&home)?;
            if let Some(name) = &self.fail_probe {
                return Ok(failed_probe(id, name, &self.reason));
            }
            env.push(("HOME".into(), home.display().to_string()));
            env.push(("TMPDIR".into(), home.display().to_string()));
            let t0 = Instant::now();
            let mut child = Command::new(&self.swarm)
                .arg("rehearse")
                .env_clear()
                .envs(env)
                .current_dir(&home)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .process_group(0)
                .kill_on_drop(true)
                .spawn()
                .with_context(|| format!("{}: {} rehearse", a.agent, self.swarm.display()))?;
            let pgid = child.id().context("the runner has no pid")?;
            // The runner's few lines go to a capped log, never to facts (it prints nothing
            // trusted).
            let log = tokio::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(home.join("runner.log"))
                .await?;
            let (o, e) = (child.stdout.take().expect("piped"), child.stderr.take().expect("piped"));
            let runner_log = home.join("runner.log");
            // done when the log is complete: the cap reached or both pipes closed
            let (logged_tx, mut logged) = watch::channel(false);
            tokio::spawn(async move {
                let mut log = log;
                let mut r = o.chain(e).take(RUNNER_LOG_CAP);
                let _ = tokio::io::copy(&mut r, &mut log).await;
                let _ = logged_tx.send(true);
                let _ = tokio::io::copy(&mut r.into_inner(), &mut tokio::io::sink()).await;
            });
            let (tx, rx) = mpsc::channel(64);
            let (exit_tx, exit_rx) = watch::channel(None::<String>);
            let mut facts = vec![
                Fact::Timing { phase: "boot".into(), ms: 0 },
                Fact::Log { line: format!("process provider: no isolation ({})", self.reason) },
            ];
            if !ignored.is_empty() {
                facts.push(Fact::Log {
                    line: format!("process provider: not enforced: {}", ignored.join(", ")),
                });
            }
            facts.extend(PROBES.iter().map(|n| Fact::Probe {
                name: n.to_string(),
                ok: true,
                detail: SKIPPED.into(),
            }));
            facts.push(Fact::Ready);
            facts.push(Fact::Timing { phase: "ready".into(), ms: t0.elapsed().as_millis() as u64 });
            facts.push(Fact::Timing {
                phase: "runner-start".into(),
                ms: t0.elapsed().as_millis() as u64,
            });
            tokio::spawn(async move {
                for f in facts {
                    let _ = tx.send(Ok(f)).await;
                }
                let why = match child.wait().await {
                    Ok(st) => match (st.code(), std::os::unix::process::ExitStatusExt::signal(&st))
                    {
                        (Some(0), _) => "runner exited 0".to_string(),
                        (Some(c), _) => {
                            // the runner's last words, once its log is written (a process it left
                            // holding the pipe does not hold the fact back for long)
                            let _ = tokio::time::timeout(
                                Duration::from_secs(2),
                                logged.wait_for(|done| *done),
                            )
                            .await;
                            match runner_why(&runner_log).await {
                                Some(w) => format!("runner exited {c}: {w}"),
                                None => format!("runner exited {c}"),
                            }
                        }
                        (None, Some(s)) => format!("runner killed by signal {s}"),
                        _ => "runner ended".into(),
                    },
                    Err(e) => format!("lost the runner: {e}"),
                };
                let _ = tx
                    .send(Ok(Fact::Timing {
                        phase: "runner-exit".into(),
                        ms: t0.elapsed().as_millis() as u64,
                    }))
                    .await;
                let _ = tx.send(Ok(Fact::Done { why: why.clone() })).await;
                // The cohort kill, as far as a host can: the runner's process group.
                let killed = sys::signal_group(pgid, sys::SIGKILL);
                let left = u64::from(!wait_group_empty(pgid, Duration::from_secs(5)).await);
                let _ = tx
                    .send(Ok(Fact::Log {
                        line: format!("cohort kill: process group {pgid} signalled: {killed}"),
                    }))
                    .await;
                let _ = tx.send(Ok(Fact::Survivors { n: left })).await;
                let _ = exit_tx.send(Some(why));
            });
            Ok(Box::new(ProcessSandbox {
                id,
                pgid,
                facts: Some(FactStream::new(rx)),
                exit: exit_rx,
            }) as Box<dyn Sandbox>)
        })
    }
}

/// The facts of a guest whose probe `name` failed: the probes, `done` with the failure (as
/// `swarm-init` says it), no `ready`, no runner, `survivors 0`.
fn failed_probe(id: String, name: &str, reason: &str) -> Box<dyn Sandbox> {
    let detail = format!("failed on purpose ({FAIL_PROBE_ENV}, tests only)");
    let mut facts = vec![
        Fact::Timing { phase: "boot".into(), ms: 0 },
        Fact::Log { line: format!("process provider: no isolation ({reason})") },
    ];
    facts.extend(PROBES.iter().map(|n| {
        if n == &name {
            Fact::Probe { name: n.to_string(), ok: false, detail: detail.clone() }
        } else {
            Fact::Probe { name: n.to_string(), ok: true, detail: SKIPPED.into() }
        }
    }));
    facts.push(Fact::Done { why: format!("probe failed: {name}: {detail}") });
    facts.push(Fact::Survivors { n: 0 });
    let (tx, rx) = mpsc::channel(facts.len());
    for f in facts {
        let _ = tx.try_send(Ok(f));
    }
    let (_, exit) = watch::channel(Some("never started: a probe failed".to_string()));
    Box::new(ProcessSandbox { id, pgid: 0, facts: Some(FactStream::new(rx)), exit })
}

/// The `why` of the runner's last `{"done":true,"why":…}` line in its log, cut to 256 bytes.
async fn runner_why(log: &std::path::Path) -> Option<String> {
    let text = tokio::fs::read(log).await.ok()?;
    let text = String::from_utf8_lossy(&text);
    let why = text.lines().rev().find_map(|l| {
        let v: serde_json::Value = serde_json::from_str(l).ok()?;
        (v["done"] == true).then(|| v["why"].as_str().map(String::from)).flatten()
    })?;
    let mut end = why.len().min(256);
    while !why.is_char_boundary(end) {
        end -= 1;
    }
    Some(why[..end].to_string())
}

/// Wait until group `pgid` is empty or `limit` passes. True when empty.
async fn wait_group_empty(pgid: u32, limit: Duration) -> bool {
    let end = Instant::now() + limit;
    while sys::group_alive(pgid) {
        if Instant::now() >= end {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    true
}

struct ProcessSandbox {
    id: String,
    pgid: u32,
    facts: Option<FactStream>,
    exit: watch::Receiver<Option<String>>,
}

impl Sandbox for ProcessSandbox {
    fn id(&self) -> &str {
        &self.id
    }

    fn facts(&mut self) -> BoxFut<'_, Result<FactStream>> {
        Box::pin(async move { self.facts.take().context("facts were already taken") })
    }

    fn stop(&mut self, grace: Duration) -> BoxFut<'_, Result<StopProof>> {
        Box::pin(async move {
            let mut checks = Vec::new();
            if self.exit.borrow().is_none() {
                sys::signal_group(self.pgid, sys::SIGTERM);
                if tokio::time::timeout(grace, self.exit.wait_for(Option::is_some)).await.is_err() {
                    sys::signal_group(self.pgid, sys::SIGKILL);
                    checks.push(format!(
                        "runner still running after {} s: SIGKILL to group {}",
                        grace.as_secs(),
                        self.pgid
                    ));
                }
            }
            let exit = &mut self.exit;
            let reaped = tokio::time::timeout(Duration::from_secs(10), async move {
                exit.wait_for(Option::is_some).await.map(|why| why.clone().unwrap_or_default())
            })
            .await;
            match reaped {
                Ok(Ok(why)) => checks.push(format!("runner reaped: {why}")),
                _ => bail!("{}: the runner was not reaped within 10 s", self.id),
            }
            if self.pgid == 0 {
                return Ok(StopProof { provider: "process", sandbox: self.id.clone(), checks });
            }
            if !wait_group_empty(self.pgid, Duration::from_secs(5)).await {
                bail!("{}: process group {} still has processes", self.id, self.pgid);
            }
            checks.push(format!("process group {}: empty (kill 0 says ESRCH)", self.pgid));
            Ok(StopProof { provider: "process", sandbox: self.id.clone(), checks })
        })
    }
}

/// Makes `dir` (and missing parents) and sets it to 0700: another local user must not read an
/// agent's home.
fn private_dir(dir: &std::path::Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(dir).with_context(|| format!("{}", dir.display()))?;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
        .with_context(|| format!("{}", dir.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_runners_last_done_line_is_its_why() {
        let d = std::env::temp_dir().join(format!("osp-why-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let log = d.join("runner.log");
        assert_eq!(runner_why(&log).await, None);
        std::fs::write(
            &log,
            "starting\n{\"done\":true,\"why\":\"first\"}\nnoise {\n\
             {\"done\":true,\"why\":\"client nanocodex not found\",\"episodes\":0}\ntrailing text\n",
        )
        .unwrap();
        assert_eq!(runner_why(&log).await.as_deref(), Some("client nanocodex not found"));
        std::fs::write(&log, format!("{{\"done\":true,\"why\":\"{}\"}}\n", "é".repeat(200)))
            .unwrap();
        assert_eq!(runner_why(&log).await.unwrap().len(), 256);
        std::fs::write(&log, "{\"done\":false,\"why\":\"x\"}\n").unwrap();
        assert_eq!(runner_why(&log).await, None);
        std::fs::remove_dir_all(&d).unwrap();
    }
}
