//! `openswarm run <spec.toml>`: the orchestrator (SPEC §3.1). It checks the spec, makes the run
//! directory and a private socket directory, starts the gateway, the world server and the edge as
//! separate processes, prepares the image, starts every sandbox, and opens the world only when
//! every guest is ready and no probe failed. It watches the game to its close, then runs the
//! endgame: the last facts, every sandbox stopped with proof, the host processes stopped, replay,
//! `manifest.json`, `report.md`. `docs/RUNNING.md` is the user's guide.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    io::Write as _,
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{anyhow, bail, Context, Result};
use openswarm_proto::{
    guest_memory::{
        available_mib, MemoryBudget, DEFAULT_HEADROOM_MIB as GUEST_HEADROOM_MIB,
        DEFAULT_OUTPUT_CAP_KIB as GUEST_OUTPUT_CAP_KIB, PROMPT_KIB as GUEST_PROMPT_KIB,
        RUNNER_MIB as GUEST_RUNNER_MIB,
    },
    probes::{required_for, GuestKind},
    spec::SwarmSpec,
    Fact, GuestClock,
};
use openswarm_record::{
    digest, files, format,
    probes::{ProbeLedger, ProbeSummary, RequiredProbesError},
    publish,
    world::WorldRecord,
    RecordError,
};
use openswarm_sandbox::{
    AgentSandbox, EdgeAddr, ImageSpec, PreparedImage, Provider, Sandbox, StartStep, StopProof,
};
use serde_json::{json, Map, Value};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::{Child, Command},
    sync::{mpsc, watch, Semaphore},
};

use crate::uds;

mod ledger;

/// The guest image when the spec names none (`just guest` builds it).
pub const DEFAULT_IMAGE: &str = "openswarm-guest:dev";
/// The close reason when a guest is not ready or a probe fails.
pub const PREFLIGHT_FAILED: &str = "preflight failed";
/// The close reason once every agent's runner has ended.
pub const ALL_DONE: &str = "all agents done";
/// The close reason on Ctrl-C or SIGTERM.
pub const INTERRUPTED: &str = "interrupted by the operator";
/// The clients the guest runner has (`codex`, `claude`, `pi` run as `command` recipes,
/// docs/GUEST.md).
const CLIENTS: &[&str] = &["scripted", "nanocodex", "command"];
const CONTROL: Duration = Duration::from_secs(10);

/// `openswarm run`'s options.
#[derive(Debug, Clone)]
pub struct Opts {
    pub spec: PathBuf,
    /// Run directories go under it.
    pub runs: PathBuf,
    /// How long every guest has, from its start, to say `ready`.
    pub ready_timeout: Duration,
    /// After the close, how long the guests have to report `done` and `survivors` before they are
    /// stopped.
    pub endgame_timeout: Duration,
    /// The guest image, over the spec's `sandbox.image`.
    pub image: Option<String>,
    /// A root-registered deployment: the native controller path (`crate::native::controller`).
    pub deployment: Option<PathBuf>,
    /// Where the native controller writes its evidence.
    pub evidence: PathBuf,
    /// The run's rid (a ULID the operator's `openswarm run --on` minted at the plan, LIVE_API §3),
    /// for the native controller to write into `public/plan.json` and `public/seal.json` (N2) so
    /// the collector names the run as the operator does. Absent: the controller reads
    /// `<deployment>/config.json`'s `rid` when there is one, else the plan carries none and the
    /// collector falls back to the directory's name.
    pub rid: Option<String>,
    /// `--no-archive`: opt this run out of the spec's `[archive]`.
    pub no_archive: bool,
}

/// An explicitly selected development SDK checkout. Installed binaries never
/// discover or depend on the machine path from which they were compiled.
pub fn repo() -> Option<PathBuf> {
    let r = PathBuf::from(std::env::var_os("OPENSWARM_DEV_ROOT")?);
    r.canonicalize().ok().filter(|r| r.join("Cargo.toml").is_file())
}

/// `scripts/build-guest.sh`'s `inputs.json` in a development checkout (`OPENSWARM_DEV_ROOT` is
/// `src/rust`; the script's default `OUT` is the repository's `.runs/guest-image`).
fn guest_build_inputs(dev_root: &Path) -> Option<PathBuf> {
    Some(dev_root.parent()?.parent()?.join(".runs/guest-image/inputs.json"))
}

/// The most bytes read from the image build's `inputs.json`.
const BUILD_INPUTS_MAX: u64 = 64 << 10;

/// The image build's `launches_digest` as `sha256:<hex>`, only when that build's
/// `image_manifest_digest` is `image_digest`, the digest the run pinned: the link between a
/// development image's OCI manifest digest and the launch-manifest digest a native run records
/// (`provenance.json`'s `image.launchesDigest`, #8 A5). It comes from the build on this machine,
/// never from guest output; a missing, unreadable, oversized or other build's file gives `None`.
pub fn build_launches(image_digest: &str, inputs: &Path) -> Option<String> {
    use std::io::Read as _;
    let f = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(inputs)
        .ok()?;
    if !f.metadata().ok()?.is_file() {
        return None;
    }
    let mut raw = Vec::new();
    f.take(BUILD_INPUTS_MAX + 1).read_to_end(&mut raw).ok()?;
    if raw.len() as u64 > BUILD_INPUTS_MAX {
        return None;
    }
    let v: Value = serde_json::from_slice(&raw).ok()?;
    if v["image_manifest_digest"].as_str()? != image_digest {
        return None;
    }
    let l = v["launches_digest"].as_str()?;
    let hex = l.strip_prefix("sha256:").unwrap_or(l);
    (hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
        .then(|| format!("sha256:{hex}"))
}

fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64)
}

/// What one agent runs: its id, its client and settings, its policy.
#[derive(Debug, Clone, serde::Serialize)]
pub struct AgentPlan {
    /// `local/agent-N`
    pub id: String,
    /// `agent-N`
    pub short: String,
    pub client: String,
    pub policy: String,
    pub settings: BTreeMap<String, String>,
}

/// Every agent's client, model, policy and runner settings, overrides applied (1-based inclusive
/// index ranges).
pub fn plan(spec: &SwarmSpec) -> Result<Vec<AgentPlan>> {
    let a = &spec.agents;
    for o in &a.overrides {
        if o.from < 1 || o.to < o.from || o.to > a.count {
            bail!(
                "agents.overrides: from = {}, to = {} is not a range within 1..={}",
                o.from,
                o.to,
                a.count
            );
        }
    }
    (1..=a.count)
        .map(|i| {
            let mut client = a.client.clone();
            let mut policy = a.policy.clone();
            let mut model = a.model.clone();
            for o in a.overrides.iter().filter(|o| (o.from..=o.to).contains(&i)) {
                client = o.client.clone().unwrap_or(client);
                policy = o.policy.clone().or(policy);
                model = o.model.clone().or(model);
            }
            if !CLIENTS.contains(&client.as_str()) {
                bail!(
                    "agent-{i}: client {client:?} is not built in ({}); run codex, claude or pi as client = \"command\" \
                     with the recipe in docs/GUEST.md",
                    CLIENTS.join(", ")
                );
            }
            let mut settings = BTreeMap::new();
            settings.insert("client".into(), client.clone());
            settings.insert("episodes".into(), a.episodes.to_string());
            settings.insert("episode_timeout_s".into(), a.episode_timeout_s.to_string());
            if let Some(m) = &model {
                settings.insert("model".into(), m.clone());
            }
            if client == "command" {
                let c = a.command.as_ref().filter(|c| !c.is_empty()).with_context(|| {
                    format!("agent-{i}: client \"command\" needs agents.command (an argv template)")
                })?;
                settings.insert("command".into(), serde_json::to_string(c)?);
                if spec.sandbox.kind != "process" {
                    let row = a.command_row.as_ref().filter(|s| !s.is_empty()).context(
                        "guest command clients need agents.command_row naming a pinned image launch row",
                    )?;
                    settings.insert("command_row".into(), row.clone());
                }
            }
            if let Some(p) = spec.limits.pids {
                settings.insert("pids".into(), p.to_string());
            }
            let policy = policy.unwrap_or_else(|| "greedy".into());
            if client == "scripted" {
                settings.insert("policy".into(), policy.clone());
            }
            Ok(AgentPlan {
                id: format!("local/agent-{i}"),
                short: format!("agent-{i}"),
                client,
                policy,
                settings,
            })
        })
        .collect()
}

/// swarm-init's default `pids` (docs/GUEST.md).
const GUEST_PIDS: u32 = 256;

/// The limits swarm-init requires (`pids`, `mem_mib`, `cpu_quota`, `work_mib`, `tmp_mib`), sized
/// from the spec for a dev guest: `pids` from `limits.pids` (else 256); `cpu_quota` from
/// `sandbox.cpus` (`<cpus x 100000> 100000`); what is left of `sandbox.memory_mib` after a kernel
/// reserve (8%, at least 64 MiB), the runner, the episodes' prompt and output allowance and the
/// headroom split 1/2 to the agent's
/// `mem_mib`, 1/8 to `/tmp` and the rest to `/work`, so swarm-init's memory budget check holds.
pub fn guest_limits(spec: &SwarmSpec) -> Result<BTreeMap<String, String>> {
    let sb = &spec.sandbox;
    let episodes_mib = (u64::from(spec.agents.episodes) *
        (GUEST_PROMPT_KIB + 2 * GUEST_OUTPUT_CAP_KIB))
        .div_ceil(1024);
    // a Linux guest's MemTotal (what swarm-init checks the budget against) is below its
    // configured RAM: keep a kernel reserve out of the split
    let available = available_mib(u64::from(sb.memory_mib));
    let reserve = u64::from(sb.memory_mib) - available;
    let fixed = MemoryBudget {
        mem_mib: 0,
        work_mib: 0,
        tmp_mib: 0,
        episodes: spec.agents.episodes,
        output_cap_kib: GUEST_OUTPUT_CAP_KIB,
        headroom_mib: GUEST_HEADROOM_MIB,
        bundle_mib: 0,
    }
    .required_mib();
    let left = available.saturating_sub(fixed);
    if left < 64 {
        bail!(
            "sandbox.memory_mib = {} leaves {left} MiB after the runner ({GUEST_RUNNER_MIB}), {} episodes ({episodes_mib}) \
             the headroom ({GUEST_HEADROOM_MIB}) and the kernel reserve ({reserve}): give the guest more memory or fewer episodes",
            sb.memory_mib,
            spec.agents.episodes
        );
    }
    let mem = left / 2;
    let tmp = left / 8;
    let work = left - mem - tmp;
    let cpus = u64::from(sb.cpus);
    Ok(BTreeMap::from([
        ("pids".to_string(), spec.limits.pids.unwrap_or(GUEST_PIDS).to_string()),
        ("cpu_quota".to_string(), format!("{} 100000", cpus * 100_000)),
        ("mem_mib".to_string(), mem.to_string()),
        ("work_mib".to_string(), work.to_string()),
        ("tmp_mib".to_string(), tmp.to_string()),
    ]))
}

/// `config.json`: the engine config (SPEC §3.4). `stubMoves` when any agent is scripted or the
/// model is the mock.
pub fn engine_config(spec: &SwarmSpec, plans: &[AgentPlan], world: &WorldRecord) -> Value {
    let w = &spec.world;
    let mut c = Map::new();
    if openswarm_record::world::BUILTIN.contains(&world.name.as_str()) {
        c.insert("task".into(), json!(world.name));
    }
    if let Some(s) = &w.seed {
        c.insert("seed".into(), s.clone());
    }
    c.insert("agents".into(), json!(plans.iter().map(|p| &p.short).collect::<Vec<_>>()));
    if let Some(t) = &w.teams {
        c.insert("teams".into(), t.clone());
    }
    for (k, v) in [("params", &w.params), ("budget", &w.budget), ("channels", &w.channels)] {
        if !v.is_empty() {
            c.insert(k.into(), json!(v));
        }
    }
    c.insert("durationS".into(), json!(w.duration_s));
    c.insert("standingsEveryS".into(), json!(w.standings_every_s));
    // the world state record (openswarm-world's `state`): only when the run records it, so a run
    // without it has the config, and the world server, it always had
    if let Some(state) = world_state(spec) {
        c.insert("state".into(), state);
    }
    let stub = plans.iter().any(|p| p.client == "scripted") ||
        spec.gateway.mode.as_deref() == Some("mock");
    c.insert("stubMoves".into(), json!(stub));
    c.insert(
        "policies".into(),
        plans.iter().map(|p| (p.short.clone(), json!(p.policy))).collect::<Map<_, _>>().into(),
    );
    Value::Object(c)
}

/// The world state record a run asks its world server for (`{every, maxBytes}`, run-record.md "The
/// world state record"), or `None` when the run records no world state: `[world] state`, else
/// `[archive] enabled`. The engine config and both plans (`plan.json`, native `public/plan.json`)
/// carry the same object, so a reader of the plan sees whether the record was asked for.
pub fn world_state(spec: &SwarmSpec) -> Option<Value> {
    let w = &spec.world;
    w.records_state(&spec.archive)
        .then(|| json!({"every": w.state_every, "maxBytes": w.state_max_bytes}))
}

/// `plan.json` (SPEC events/1 §5.3 `run.plan`, P1): what this run is about to start, written
/// before the first VM start. It names services only: no endpoint, port, socket or key path.
/// `rid` is the run's id, minted when the run directory was made (`openswarm_record::rid`);
/// `source_name` the directory's name, kept for people and paths.
#[allow(clippy::too_many_arguments)]
fn plan_json(
    rid: &str,
    source_name: &str,
    spec: &SwarmSpec,
    plans: &[AgentPlan],
    world: &WorldRecord,
    image: &PreparedImage,
    gateway: Option<&Value>,
    concurrent: Vec<String>,
    load1: Option<f64>,
    host: Option<String>,
) -> Value {
    let w = &spec.world;
    let agents: Vec<Value> = plans
        .iter()
        .enumerate()
        .map(|(i, p)| {
            json!({
                "agent": p.short,
                "slot": i + 1,
                "client": p.client,
                "model": p.settings.get("model"),
                "policy": p.policy,
            })
        })
        .collect();
    let mut services = Vec::new();
    if gateway.is_some() {
        services.push("gateway");
    }
    services.extend(["world", "edge"]);
    let g = &spec.gateway;
    let gw = gateway.map(|c| {
        json!({
            "mode": c["mode"],
            "models": c.get("models").cloned().unwrap_or_else(|| json!([])),
            "rpm": g.rpm,
            // whether `bodies.jsonl` is written: the provider's `/calls/{n}` reads it only when this says so
            "recordBodies": c.get("record_bodies").and_then(Value::as_bool).unwrap_or(false),
        })
    });
    let mut plan = json!({
        "schema": "openswarm.plan/1",
        "rid": rid,
        "sourceName": source_name,
        "live": spec.observe.live,
        "spec": spec.name,
        "world": {"name": world.name, "seed": w.seed, "durationS": w.duration_s, "channels": w.channels},
        "agents": agents,
        "services": services,
        "sandbox": {"kind": spec.sandbox.kind, "runtime": image.runtime},
        "image": {"reference": image.reference, "digest": image.digest},
        "gateway": gw,
        "host": {"name": host, "os": std::env::consts::OS},
        "concurrent": concurrent,
        "hostLoad": {"load1": load1},
        "atMs": now_ms(),
    });
    if let Some(state) = world_state(spec) {
        plan["world"]["state"] = state;
    }
    if spec.sandbox.kind == "docker" {
        plan["sandbox"]["profile"] = json!("prototype");
        plan["sandbox"]["prototypeOnly"] = json!(true);
        plan["sandbox"]["securityAcceptance"] = json!(false);
        plan["sandbox"]["resourceScope"] = json!("container");
        plan["sandbox"]["episodeCleanup"] = json!("uid-cohort");
    }
    plan
}

/// The other run directories under `runs` that have no `manifest.json` yet: runs live (or
/// abandoned) when this one starts.
fn concurrent_runs(runs: &Path, me: &str) -> Vec<String> {
    let Ok(rd) = std::fs::read_dir(runs) else { return Vec::new() };
    let mut v: Vec<String> = rd
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let live = name != me &&
                !name.starts_with('.') &&
                std::fs::symlink_metadata(e.path().join(files::MANIFEST)).is_err();
            live.then_some(name)
        })
        .collect();
    v.sort();
    v
}

/// The host's one-minute load average: `/proc/loadavg`, else `sysctl -n vm.loadavg`; `None` when
/// neither answers.
fn load1() -> Option<f64> {
    let text = std::fs::read_to_string("/proc/loadavg").ok().or_else(|| {
        std::process::Command::new("sysctl")
            .args(["-n", "vm.loadavg"])
            .stderr(Stdio::null())
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
    })?;
    parse_load1(&text)
}

/// The first number of `/proc/loadavg` (`0.52 0.58 ...`) or of macOS's `{ 1.92 2.10 2.31 }`.
fn parse_load1(text: &str) -> Option<f64> {
    text.split_whitespace().find(|t| *t != "{")?.parse().ok()
}

fn host_name() -> Option<String> {
    let o = std::process::Command::new("uname").arg("-n").stderr(Stdio::null()).output().ok()?;
    let n = String::from_utf8_lossy(&o.stdout).trim().to_string();
    (o.status.success() && !n.is_empty()).then_some(n)
}

/// Write `v` to `path` atomically: a temporary beside it, then a rename. No fsync (it is for
/// watchers, not the sealed record's durability); a failure is logged and ignored.
fn write_atomic(path: &Path, v: &Value) {
    let tmp = path.with_file_name(format!(
        ".{}.{}.pending",
        path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
        std::process::id()
    ));
    let r = serde_json::to_vec_pretty(v)
        .map_err(anyhow::Error::from)
        .and_then(|b| write_new(&tmp, &b, 0o644))
        .and_then(|()| Ok(std::fs::rename(&tmp, path)?));
    if let Err(e) = r {
        let _ = std::fs::remove_file(&tmp);
        eprintln!("openswarm run: {} was not written: {e:#}", path.display());
    }
}

/// `~/x` → `$HOME/x`.
pub fn expand_home(p: &str) -> PathBuf {
    match (p.strip_prefix("~/"), std::env::var_os("HOME")) {
        (Some(rest), Some(h)) => PathBuf::from(h).join(rest),
        _ => PathBuf::from(p),
    }
}

/// The provider key file: a regular file, not readable by group or others. Never read here (only
/// the gateway reads it). The error names the fix.
pub fn check_key_file(path: &Path) -> Result<()> {
    let m =
        std::fs::metadata(path).with_context(|| format!("gateway.key_file {}", path.display()))?;
    if !m.is_file() {
        bail!("gateway.key_file {} is not a regular file", path.display());
    }
    if m.permissions().mode() & 0o077 != 0 {
        bail!(
            "gateway.key_file {} is readable by group or others: chmod 600 {}",
            path.display(),
            path.display()
        );
    }
    if m.len() == 0 {
        bail!("gateway.key_file {} is empty", path.display());
    }
    Ok(())
}

/// This path's host profile: `openswarm run` without a registered deployment is the development
/// profile (native runs go through `crate::native::controller`, whose gateway config never records
/// bodies).
const DEV_PROFILE: bool = true;

/// `gateway.json` from the spec (docs/GATEWAY.md). `dev`: the host profile is development, where
/// call bodies are recorded unless the spec says `record_bodies = false`; elsewhere only when it
/// says `true`.
fn gateway_config(spec: &SwarmSpec, dev: bool) -> Result<Option<Value>> {
    let g = &spec.gateway;
    let Some(mode) = g.mode.as_deref() else { return Ok(None) };
    let mut c = Map::new();
    c.insert("mode".into(), json!(mode));
    c.insert("record_bodies".into(), json!(g.record_bodies.unwrap_or(dev)));
    if let Some(k) = &g.key_file {
        let k = expand_home(k);
        check_key_file(&k)?;
        c.insert("key_file".into(), json!(k));
    } else if matches!(mode, "openai" | "anthropic") {
        bail!("gateway.mode = {mode:?} needs gateway.key_file");
    }
    if let Some(u) = &g.upstream {
        c.insert("upstream".into(), json!(u));
    }
    if !g.models.is_empty() {
        c.insert("models".into(), json!(g.models));
    } else if mode != "mock" {
        let m: BTreeSet<&str> = spec.agents.model.iter().map(String::as_str).collect();
        c.insert("models".into(), json!(m));
    }
    let mut agent = Map::new();
    for (k, v) in [("rpm", g.rpm.map(|v| json!(v))), ("tpm", g.tpm.map(|v| json!(v)))] {
        if let Some(v) = v {
            agent.insert(k.into(), v);
        }
    }
    if let Some(m) = g.max_output_tokens {
        agent.insert("max_output_tokens".into(), json!(m));
    }
    if !agent.is_empty() {
        c.insert("agent".into(), Value::Object(agent));
    }
    Ok(Some(Value::Object(c)))
}

/// `services.jsonl` (events/1 P3): one line per host service transition, `{svc, state, pid?, code?,
/// atMs}`. Append, no fsync; a failed write is logged and ignored (it is for watchers, not the
/// sealed record's checks).
pub const SERVICES: &str = "services.jsonl";

struct Services(Option<std::fs::File>);

impl Services {
    fn open(run: &Path) -> Services {
        match create(&run.join(SERVICES)) {
            Ok(f) => Services(Some(f)),
            Err(e) => {
                eprintln!("openswarm run: {SERVICES} was not created: {e:#}");
                Services(None)
            }
        }
    }

    fn line(&mut self, svc: &str, state: &str, pid: Option<u32>, code: Option<i32>) {
        let Some(f) = &mut self.0 else { return };
        let mut v = json!({"svc": svc, "state": state});
        if let Some(p) = pid {
            v["pid"] = json!(p);
        }
        if let Some(c) = code {
            v["code"] = json!(c);
        }
        v["atMs"] = json!(now_ms());
        let mut b = v.to_string().into_bytes();
        b.push(b'\n');
        if let Err(e) = f.write_all(&b) {
            eprintln!("openswarm run: a {SERVICES} write failed: {e}");
        }
    }

    /// `up`, with the process id, on a service's ready line.
    fn up(&mut self, p: &HostProc) {
        self.line(p.name, "up", p.child.id(), None);
    }
}

/// A host process of the run: its own process group (a terminal's Ctrl-C reaches the orchestrator
/// only, which closes the world first), stderr to `logs/<name>.log`, killed if the orchestrator
/// dies.
struct HostProc {
    name: &'static str,
    child: Child,
    /// Its end is in `services.jsonl`.
    ended: bool,
    /// It had to be SIGKILLed after its grace: its end is `failed`.
    killed: bool,
}

impl HostProc {
    fn spawn(name: &'static str, exe: &Path, args: &[String], logs: &Path) -> Result<HostProc> {
        // a new file through the logs directory's verified descriptor, never an existing entry or a
        // symlink
        let log = publish::create_new(&logs.join(format!("{name}.log")), 0o600)?;
        let child = Command::new(exe)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::from(log))
            .process_group(0)
            .kill_on_drop(true)
            .spawn()
            .with_context(|| format!("start openswarm {name}"))?;
        Ok(HostProc { name, child, ended: false, killed: false })
    }

    /// [`HostProc::spawn`], with a `failed` line when it cannot start.
    fn spawn_logged(
        name: &'static str,
        exe: &Path,
        args: &[String],
        logs: &Path,
        svcs: &mut Services,
    ) -> Result<HostProc> {
        HostProc::spawn(name, exe, args, logs)
            .inspect_err(|_| svcs.line(name, "failed", None, None))
    }

    /// Its end into `services.jsonl`, once, if it has ended: `exited` when it was asked to stop or
    /// exited 0, `failed` when it exited otherwise or had to be SIGKILLed.
    fn log_end(&mut self, svcs: &mut Services, asked: bool) {
        if self.ended {
            return;
        }
        let Ok(Some(st)) = self.child.try_wait() else { return };
        self.ended = true;
        let state = if !self.killed && (asked || st.success()) { "exited" } else { "failed" };
        svcs.line(self.name, state, None, st.code());
    }

    /// It never came up: `failed`, once, with its exit code if it has one.
    fn log_failed(&mut self, svcs: &mut Services) {
        if !self.ended {
            self.ended = true;
            let code = self.child.try_wait().ok().flatten().and_then(|st| st.code());
            svcs.line(self.name, "failed", None, code);
        }
    }

    /// The first stdout line, as JSON, within `limit`.
    async fn ready_line(&mut self, limit: Duration) -> Result<Value> {
        let out = self.child.stdout.take().context("stdout taken")?;
        let mut r = BufReader::new(out);
        let mut line = String::new();
        let n = tokio::time::timeout(limit, r.read_line(&mut line)).await.map_err(|_| {
            anyhow!(
                "{} was not ready within {} s (see logs/{}.log)",
                self.name,
                limit.as_secs(),
                self.name
            )
        })??;
        if n == 0 {
            bail!("{} exited before it was ready (see logs/{}.log)", self.name, self.name);
        }
        // the rest of stdout is drained, so the process never blocks on a full pipe
        tokio::spawn(async move {
            let _ = tokio::io::copy(&mut r, &mut tokio::io::sink()).await;
        });
        let v: Value = serde_json::from_str(&line)
            .with_context(|| format!("{}'s ready line {line:?}", self.name))?;
        if v["ok"] != true {
            bail!("{} said {line}", self.name);
        }
        Ok(v)
    }

    fn exited(&mut self) -> Option<String> {
        match self.child.try_wait() {
            Ok(Some(st)) => Some(format!("{} exited ({st})", self.name)),
            Ok(None) => None,
            Err(e) => Some(format!("{}: {e}", self.name)),
        }
    }

    /// SIGTERM, then SIGKILL after `grace`. What happened, for the manifest.
    async fn stop(&mut self, grace: Duration) -> String {
        if let Some(e) = self.exited() {
            return format!("{e} before the stop");
        }
        if let Some(pid) = self.child.id() {
            let _ = Command::new("kill").args(["-TERM", &pid.to_string()]).status().await;
        }
        match tokio::time::timeout(grace, self.child.wait()).await {
            Ok(Ok(st)) => format!("{}: stopped ({st})", self.name),
            _ => {
                self.killed = true;
                let _ = self.child.kill().await;
                format!("{}: killed after {} s", self.name, grace.as_secs())
            }
        }
    }
}

/// From the sandboxes to the orchestrator.
enum Msg {
    /// `ms` from the start permit to the facts handed over; `phases` are its sub-phases
    /// ([`start_phases`]).
    Started {
        agent: String,
        sandbox: Box<dyn Sandbox>,
        ms: u64,
        phases: Vec<StartPhase>,
    },
    StartFailed {
        agent: String,
        why: String,
    },
    Fact {
        agent: String,
        fact: Fact,
        clock: GuestClock,
        since_start: u64,
    },
    FactsEnded {
        agent: String,
        why: Option<String>,
    },
}

/// One sub-phase of a host `start`: its phase, its ms, and its end in ms after the start permit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct StartPhase {
    phase: &'static str,
    ms: u64,
    end: u64,
}

/// The sub-phases of a start that took from `t0` (the permit) to `end`: each provider step from
/// the previous boundary, then `start.facts` (the last step until the facts stream was handed
/// over). Every boundary is taken in whole ms after `t0` and each `ms` is the difference of two,
/// so they sum to the `start` line's `(end − t0)` ms exactly. None when the provider recorded no
/// steps.
fn start_phases(t0: Instant, steps: &[StartStep], end: Instant) -> Vec<StartPhase> {
    if steps.is_empty() {
        return Vec::new();
    }
    let since = |i: Instant| i.saturating_duration_since(t0).as_millis() as u64;
    let total = since(end);
    let mut prev = 0;
    let mut out = Vec::with_capacity(steps.len() + 1);
    for (phase, at) in steps.iter().map(|s| (s.phase, s.end)).chain([("start.facts", end)]) {
        let e = since(at).clamp(prev, total);
        out.push(StartPhase { phase, ms: e - prev, end: e });
        prev = e;
    }
    out
}

/// Allocation owns its provider future until it returns. Facts readers are separate tasks so
/// they cannot conceal a failed allocator or cause a pending allocation to be aborted.
struct Allocation {
    started_at: Instant,
    sandbox: Result<Box<dyn Sandbox>>,
}

/// What the orchestrator knows of each agent, from its facts.
#[derive(Debug, Default, Clone)]
struct AgentState {
    started: bool,
    /// The host `start` ms, until its first fact arrives (`facts.first`).
    start_ms: Option<u64>,
    start_failed: Option<String>,
    ready: bool,
    done: Option<String>,
    survivors: Option<u64>,
    probe_failed: Option<String>,
    /// Its probes by name, for the required-set check at `ready` under an isolating provider.
    probes: ProbeLedger,
    /// Under an isolating provider (`apple`), why its probes did not satisfy the agent guest's
    /// required set when it became ready; the world never opens.
    required_probes: Option<Box<RequiredProbesError>>,
    facts_ended: bool,
    /// Episodes root reported without a cleanup proof (`docs/RUST_GUEST.md` §4): each one fails
    /// the run.
    episodes_unclean: u64,
    /// Root's completed prototype episodes and observed output counts, for export reconciliation.
    prototype_episodes: BTreeMap<u32, (u64, u64)>,
    /// A fact without the guest's clocks (`up`, `guestT`) was flagged: once per agent per run.
    clock_flagged: bool,
    /// Its runner was still going when the endgame stopped its sandbox (no `done`, facts open):
    /// whatever it says after that is the stop's doing, never a client that did not run.
    stopped_by_endgame: bool,
    /// The facts reader refused one of its lines: flagged once per agent per run.
    facts_flagged: bool,
    /// The endgame stopped its sandbox, with proof.
    stopped: bool,
}

/// A successful export must cover every completed episode, including empty streams. Compare
/// byte counts to root's facts so a missing final directory cannot masquerade as complete data.
fn verify_prototype_logs(directory: &Path, episodes: &BTreeMap<u32, (u64, u64)>) -> Result<()> {
    let mut count = 0;
    for entry in std::fs::read_dir(directory)? {
        let entry = entry?;
        let name = entry.file_name();
        let n = name
            .to_str()
            .and_then(|s| s.parse::<u32>().ok())
            .filter(|n| name == n.to_string().as_str())
            .context("invalid exported episode directory")?;
        let &(stdout, stderr) =
            episodes.get(&n).context("exported episode has no completion fact")?;
        if !entry.file_type()?.is_dir() {
            bail!("exported episode is not a directory");
        }
        for (stream, bytes) in [("stdout", stdout), ("stderr", stderr)] {
            let cap = GUEST_OUTPUT_CAP_KIB * 1024;
            let stored = bytes.min(cap) +
                if bytes > cap {
                    format!("\n[openswarm: truncated after {cap} bytes]\n").len() as u64
                } else {
                    0
                };
            let file = openswarm_record::safe::open(&entry.path().join(stream), stored)?;
            if file.metadata()?.len() != stored {
                bail!("episode {n} {stream} does not match its completed output count");
            }
        }
        count += 1;
    }
    if count != episodes.len() {
        bail!("Docker client log export is missing completed episodes");
    }
    Ok(())
}

/// The record writers for facts, probes and timings, and the first write that failed (the run's
/// failure).
struct Records {
    facts: std::fs::File,
    probes: std::fs::File,
    timings: std::fs::File,
    error: Option<String>,
}

#[derive(Clone, Copy)]
enum Rec {
    Facts,
    Probes,
    Timings,
}

impl Records {
    /// fsync every record: what the manifest digests is on disk.
    fn sync(&mut self) -> Result<(), String> {
        for (name, f) in [
            (files::FACTS, &self.facts),
            (files::PROBES, &self.probes),
            (files::TIMINGS, &self.timings),
        ] {
            f.sync_all().map_err(|e| format!("{name}: fsync: {e}"))?;
        }
        Ok(())
    }
}

/// One JSON line into a record. A write that fails is kept as the record's error; the endgame fails
/// the run on it.
fn line(rec: &mut Records, which: Rec, v: &Value) {
    let (name, f) = match which {
        Rec::Facts => (files::FACTS, &mut rec.facts),
        Rec::Probes => (files::PROBES, &mut rec.probes),
        Rec::Timings => (files::TIMINGS, &mut rec.timings),
    };
    let mut b = match serde_json::to_vec(v) {
        Ok(b) => b,
        Err(e) => {
            rec.error.get_or_insert(format!("{name}: encode: {e}"));
            return;
        }
    };
    b.push(b'\n');
    if let Err(e) = f.write_all(&b) {
        eprintln!("openswarm run: a record write failed: {name}: {e}");
        rec.error.get_or_insert(format!("{name}: write: {e}"));
    }
}

/// A new record file through the run directory's verified descriptor (never an existing entry or a
/// symlink).
fn create(path: &Path) -> Result<std::fs::File> {
    Ok(publish::create_new(path, 0o644)?)
}

/// Ctrl-C or SIGTERM, as a flag.
fn interrupts() -> Result<watch::Receiver<bool>> {
    let (tx, rx) = watch::channel(false);
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let mut int = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = term.recv() => {}
                _ = int.recv() => {}
            }
            eprintln!("openswarm run: interrupted: closing the world");
            let _ = tx.send(true);
        }
    });
    Ok(rx)
}

/// Where one run lives while it runs: the run directory (the record) and a private socket directory
/// (0700) with short paths (unix sockets are limited to 104 bytes on macOS), removed at the end.
struct Dirs {
    run: PathBuf,
    private: PathBuf,
}

impl Dirs {
    fn make(runs: &Path, id: &str) -> Result<Dirs> {
        std::fs::create_dir_all(runs).with_context(|| format!("{}", runs.display()))?;
        let run = runs.join(id);
        std::fs::DirBuilder::new()
            .mode(0o755)
            .create(&run)
            .with_context(|| format!("create {}", run.display()))?;
        let run = run.canonicalize()?;
        std::fs::create_dir(run.join("logs"))?;
        let mut rand = [0u8; 6];
        std::io::Read::read_exact(&mut std::fs::File::open("/dev/urandom")?, &mut rand)?;
        // exclusive create (never an existing path or a symlink someone planted), then canonical
        let private = std::env::temp_dir().join(format!("os-{}", hex::encode(rand)));
        let private = if private.as_os_str().len() > 40 {
            PathBuf::from(format!("/tmp/os-{}", hex::encode(rand)))
        } else {
            private
        };
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&private)
            .with_context(|| format!("create {}", private.display()))?;
        let private = private.canonicalize()?;
        Ok(Dirs { run, private })
    }
}

/// Write `bytes` to a new file with `mode`.
fn write_new(path: &Path, bytes: &[u8], mode: u32) -> Result<()> {
    let mut f = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(mode)
        .open(path)
        .with_context(|| format!("{}", path.display()))?;
    f.write_all(bytes)?;
    Ok(())
}

/// Set with [`openswarm_sandbox::process::FAIL_PROBE_ENV`] by the e2e harness: without it that
/// variable is ignored, so a stray value in an operator's environment can never change a real run.
pub const TEST_HARNESS_ENV: &str = "OPENSWARM_TEST_HARNESS";

/// The tests-only probe to fail: only when the harness flag is `1` too.
fn test_fail_probe(get: impl Fn(&str) -> Option<String>) -> Option<String> {
    let name = get(openswarm_sandbox::process::FAIL_PROBE_ENV).filter(|v| !v.is_empty())?;
    if get(TEST_HARNESS_ENV).as_deref() != Some("1") {
        eprintln!(
            "openswarm run: ignoring {} (tests only; it needs {TEST_HARNESS_ENV}=1)",
            openswarm_sandbox::process::FAIL_PROBE_ENV
        );
        return None;
    }
    Some(name)
}

fn exe_sibling(name: &str) -> Option<PathBuf> {
    let me = std::env::current_exe().ok()?;
    let p = me.parent()?.join(name);
    p.is_file().then_some(p)
}

/// How the run ended, for the manifest and the exit status.
#[derive(Debug, Clone, Default)]
struct Outcome {
    phase: &'static str,
    failure: Option<String>,
}

impl Outcome {
    fn fail(&mut self, phase: &'static str, why: impl Into<String>) {
        if self.failure.is_none() {
            self.phase = phase;
            self.failure = Some(why.into());
        }
    }
}

/// Run one swarm spec. Returns the process exit status (0: the run completed, replay matched,
/// nothing survived).
pub async fn run(opts: Opts) -> Result<i32> {
    let t_start = Instant::now();
    let started_ms = now_ms();
    let text = crate::resolved::read_spec(&opts.spec)?;
    let spec = SwarmSpec::from_toml(&text).map_err(|e| anyhow!("{}: {e}", opts.spec.display()))?;
    // the spec's bytes by digest, so `repeat` finds them without trusting a recorded path
    let _ = crate::cas::put(text.as_bytes());
    // A registered controller validates the kit-bound schema before creating its evidence.
    if let Some(deployment) = opts.deployment.clone() {
        if opts.image.is_some() {
            bail!("sandbox.image (--image) is unsupported for native; the verified kit pins its guest images");
        }
        return crate::native::controller::run(&opts, &deployment).await;
    }
    let base = opts.spec.parent().unwrap_or(Path::new("."));
    let mut requested = spec;
    if let Some(image) = &opts.image {
        requested.sandbox.image = Some(image.clone());
    }
    let resolved =
        crate::resolved::resolve(&requested, base, crate::resolved::Profile::for_spec(&requested))?;
    let spec = resolved.spec.clone();
    let plans = resolved.agents.clone();
    // the archive policy, before anything is planned: a missing token refuses here, like a
    // missing provider key (ARCHIVE_CONTRACT.md §3); nothing below runs with no [archive]
    let archive_policy = crate::archive::Archive::policy(&spec, opts.no_archive)?;
    if spec.sandbox.kind == "firecracker" {
        // no fallback: native firecracker runs only through a registered deployment
        bail!("{}", crate::native::controller::Refusal::NoDeployment);
    }
    let custom = !openswarm_record::world::BUILTIN.contains(&spec.world.name.as_str());
    if spec.sandbox.kind == "docker" {
        eprintln!("openswarm: Docker — PROTOTYPING USE ONLY; shared kernel, container resource limits, no native security acceptance");
    } else if custom {
        bail!("a world of your own runs in a Docker world container (sandbox.kind = \"docker\") or a native world guest");
    }
    // a checkout's SDK through uv, else the one this binary carries
    let hosts = crate::knobs::world_hosts();
    // a typed world runs as its bundle (a code mod flattened with its base), as a world guest gets
    // it
    let flattened =
        if custom { crate::worldbox::bundled_target(&spec.world.name, base)? } else { None };
    let mut world = openswarm_record::world::resolve(
        flattened.as_deref().unwrap_or(&spec.world.name),
        base,
        &hosts,
    )?;
    world.name = spec.world.name.clone();
    if custom {
        // never imported on this host: the world program runs in its own container (no network,
        // read-only, unprivileged), as a world guest would on a native host
        crate::worldbox::box_run_world(&mut world, &hosts)?;
        eprintln!("openswarm: the world runs in a Docker world container ({})", world.target);
    }
    let gateway = gateway_config(&spec, DEV_PROFILE)?;
    let fail_probe = test_fail_probe(|k| std::env::var(k).ok());
    let me = std::env::current_exe().context("this binary's path")?;
    let swarm_bin = if spec.sandbox.kind == "process" {
        let p = std::env::var_os("OPENSWARM_SWARM_BIN")
            .map(PathBuf::from)
            .or_else(|| exe_sibling("swarm"));
        Some(p.context("the process provider runs the host's `swarm` binary: build it (cargo build --release -p swarm) or set OPENSWARM_SWARM_BIN")?)
    } else {
        None
    };

    let id = openswarm_record::run_id(&spec.name, (started_ms / 1000) as u64)?;
    // the run's id for every envelope, row, plan and archive notice: minted here, at the plan,
    // so two controllers starting runs in the same second never collide (ADR-0006, #8 A1)
    let rid = openswarm_record::rid::mint(started_ms as u64).context("mint the run id")?;
    let dirs = Dirs::make(&opts.runs, &id)?;
    if std::fs::metadata(&dirs.private)?.uid() == 0 {
        let _ = std::fs::remove_dir_all(&dirs.private);
        bail!(
            "openswarm run as root is refused: the host processes would all run as root (one user per process is not \
             built yet); run as a normal user"
        );
    }
    // register this machine, ask the grant and announce the run, all in the background: the run
    // never waits for the archive service (ARCHIVE_CONTRACT.md §5.1 to §5.3). After the refusal
    // above, so a refused start is never left `planned` at the service (#8 A13)
    let archive_host = crate::archive::HostKey::dev();
    let announced = archive_policy.client().map(|a| {
        crate::archive::announce(
            a.clone(),
            &archive_host,
            &rid,
            &id,
            &spec,
            &text,
            archive_policy.archives(),
        )
    });
    eprintln!("openswarm run: {} (rid {rid})", dirs.run.display());
    let run = &dirs.run;
    let logs = run.join("logs");
    publish::publish(&run.join(files::SPEC), text.as_bytes())?;
    if let Some(l) = crate::project::lineage_of(&opts.spec) {
        // the project's claimed lineage; `compare` labels from the record's bytes, not this
        publish::publish(&run.join("lineage.json"), &serde_json::to_vec_pretty(&l)?)?;
    }
    let mut public_plan = serde_json::to_value(&resolved)?;
    public_plan["spec"]["gateway"].as_object_mut().unwrap().remove("key_file");
    public_plan["spec"]["gateway"].as_object_mut().unwrap().remove("upstream");
    publish::publish(&run.join("resolved-plan.json"), &serde_json::to_vec_pretty(&public_plan)?)?;
    let mut config = engine_config(&spec, &plans, &world);
    // the recording format, declared before anything is recorded (the replay dispatches on it)
    config["recordFormat"] = format::declaration();
    publish::publish(&run.join(files::CONFIG), &serde_json::to_vec(&config)?)?;
    publish::publish(&run.join(files::WORLD), &serde_json::to_vec_pretty(&world)?)?;

    // the edge secret: 32 random bytes, hex, 0600, in the private directory (never in the record)
    let mut secret = [0u8; 32];
    std::io::Read::read_exact(&mut std::fs::File::open("/dev/urandom")?, &mut secret)?;
    let secret_file = dirs.private.join("edge.secret");
    write_new(&secret_file, hex::encode(secret).as_bytes(), 0o600)?;

    let mut outcome = Outcome::default();
    let mut st = Session::new(&dirs, &spec, &plans, rid.clone(), archive_policy.plan_block())?;
    st.lock = Some(crate::check::base_of(&opts.spec).join(crate::project::LOCK));
    let result = st
        .drive(
            &opts,
            &spec,
            &plans,
            &world,
            gateway,
            &me,
            swarm_bin.as_deref(),
            fail_probe,
            &secret_file,
            &mut outcome,
        )
        .await;
    if let Err(e) = &result {
        outcome.fail("setup", format!("{e:#}"));
    }
    // the endgame runs whatever happened above
    st.endgame(&opts, &mut outcome).await;
    // process-provider client logs into the record, capped, before the private directory goes
    if spec.sandbox.kind == "process" {
        for p in &plans {
            let home = dirs
                .private
                .join("homes")
                .join(openswarm_sandbox::sandbox_name(&id, &p.id).unwrap_or_default());
            for (from, to) in [
                (home.join(".openswarm/client.log"), logs.join(format!("{}.log", p.short))),
                (home.join("runner.log"), logs.join(format!("{}.runner.log", p.short))),
            ] {
                if let Err(e) = copy_capped(&from, &to, 1 << 20) {
                    st.rec.error.get_or_insert(format!("{}: {e}", to.display()));
                }
            }
        }
    }
    if let Err(e) = std::fs::remove_dir_all(&dirs.private) {
        outcome.fail(
            "endgame",
            format!("the private directory {} was not removed: {e}", dirs.private.display()),
        );
    }
    if let Some(e) = st.rec.error.take() {
        outcome.fail("record", e);
    }

    // the replay, through the trusted registry (never the recorded argv)
    let t_replay = Instant::now();
    let replayed = tokio::task::spawn_blocking({
        let run = run.clone();
        move || {
            // the SDK the world ran with: a checkout's, else the one this binary carries
            openswarm_record::replay::replay_run(&run, &crate::knobs::world_hosts(), Some(&run))
        }
    })
    .await?;
    st.time_phase("replay", t_replay.elapsed().as_millis() as u64);
    let verdict = match replayed {
        Ok(v) => v,
        Err(e) => {
            outcome.fail("replay", format!("{e}"));
            openswarm_record::replay::Verdict::refused(&e, Vec::new())
        }
    };
    if !verdict.matched {
        outcome.fail(
            "replay",
            format!(
                "replay does not match: {}",
                verdict.error.clone().unwrap_or_else(|| format!("{:?}", verdict.first_mismatch))
            ),
        );
    }
    let survivors: u64 = st.agents.values().filter_map(|a| a.survivors).sum();
    if survivors > 0 {
        outcome.fail("endgame", format!("{survivors} processes survived the cohort kill"));
    }
    let unclean: u64 = st.agents.values().map(|a| a.episodes_unclean).sum();
    if unclean > 0 {
        outcome.fail("endgame", format!("{unclean} episodes ended without a cleanup proof"));
    }
    if let Some(f) = agent_failure(&st.agents) {
        outcome.fail("agent", f);
    }
    let stopped = endgame_stopped(&st.agents);
    if !stopped.is_empty() {
        eprintln!(
            "openswarm run: warning: stopped by the endgame while still running: {}",
            stopped.join(", ")
        );
    }
    // the closed record: final.json present and closed, or the run did not complete
    let fin = match publish::final_state(run) {
        Ok(f) => f,
        Err(e) => {
            outcome.fail("record", format!("{e}"));
            Value::Null
        }
    };
    // the gateway's books: reconciled, or the run did not complete; no gateway counts only when the
    // spec gave no model access at all (then spend.jsonl must be empty), never as a fallback
    let access = if spec.gateway.mode.is_none() &&
        plans.iter().all(|p| p.client == "scripted") &&
        !st.gateway_ran
    {
        openswarm_record::ledger::ModelAccess::Disabled
    } else {
        openswarm_record::ledger::ModelAccess::Configured
    };
    // Shutdown has joined the development gateway. Only its durable, reconciled seal bound to
    // this run can supply completion evidence; live or missing journals remain refusals.
    let ledger = openswarm_record::ledger::ledger(run, access, Some(&ledger::DevelopmentLedger));
    if let Err(e) = &ledger.verdict {
        outcome.fail("ledger", format!("{e}"));
    }
    let (ok, sealed) = seal_run(
        run,
        &mut st,
        &spec,
        &world,
        &me,
        swarm_bin.as_deref(),
        &mut outcome,
        started_ms,
        t_start,
        &fin,
        ledger.block,
    );
    if let Err(e) = sealed {
        eprintln!("openswarm run: the record was not sealed: {e}");
    }
    // after the seal, with archiving on: the collector's bundle, then the push and the notice.
    // Reported, never part of the run's outcome: the archive gate catches what failed here.
    if let (Some(a), Some(announced)) = (archive_policy.client(), announced) {
        if archive_policy.archives() {
            crate::archive::after_seal(a, &archive_host, run, &rid, &id, announced).await;
        } else {
            announced.finish().await;
        }
    }

    let top = fin["ranks"]
        .as_object()
        .and_then(|r| r.iter().find(|(_, v)| v.as_i64() == Some(1)))
        .map(|(a, _)| a.clone());
    let acted = fin["actionsUsed"]
        .as_object()
        .map_or(0, |m| m.values().filter(|v| v.as_i64().unwrap_or(0) > 0).count());
    let summary = format!(
        "{}: {} agents ({} acted), {}, replay {}, survivors {survivors}{}; {}{}",
        if ok { "ok" } else { "FAILED" },
        plans.len(),
        acted,
        fin["closeReason"].as_str().map_or("never closed".to_string(), |r| format!("closed: {r}")),
        if verdict.matched { "match" } else { "MISMATCH" },
        top.filter(|_| acted > 0).map(|t| format!(", top {t}")).unwrap_or_default(),
        probe_counts(run),
        outcome
            .failure
            .as_ref()
            .map(|f| format!("; {} failed: {f}", outcome.phase))
            .unwrap_or_default(),
    );
    println!("{}", run.display());
    println!("{summary}");
    Ok(if ok { 0 } else { 1 })
}

/// The run's probe counts as `report.md` gives them: the same records (`probes.jsonl`) through
/// the same [`ProbeSummary`], so the terminal and the report never disagree.
fn probe_counts(run: &Path) -> String {
    match ProbeSummary::read_run(run) {
        Ok(s) => s.to_string(),
        Err(e) => format!("probes: unreadable: {e:#}"),
    }
}

/// The line before the world opens: every guest is ready and no probe failed. It gives the
/// counts, never "passed" for a probe that was skipped (a process run's are all skipped).
fn opening_line(guests: usize, probes: &str) -> String {
    format!("openswarm run: {guests} guests ready, {probes}: opening the world")
}

/// The client that never ran (events/1 §5.3 rule 2, P4): the first agent that reached ready and
/// then ended with any `done` but "runner exited 0", or whose facts ended with no `done` at all.
/// An agent the endgame stopped mid-run is exempt (see [`endgame_stopped`]).
fn agent_failure(agents: &BTreeMap<String, AgentState>) -> Option<String> {
    let mut judged = agents.iter().filter(|(_, s)| s.ready && !s.stopped_by_endgame);
    judged.find_map(|(a, s)| match s.done.as_deref() {
        Some("runner exited 0") => None,
        Some(why) => Some(format!("{a}: {why}")),
        None if s.facts_ended => Some(format!("{a}: its facts ended without done")),
        None => None,
    })
}

/// Before the endgame's stop: every started agent with no `done` and its facts still open is
/// stopped by the endgame, not failed by its client.
fn mark_endgame_stopped(agents: &mut BTreeMap<String, AgentState>, started: &[String]) {
    for a in started {
        let s = agents.entry(a.clone()).or_default();
        if s.done.is_none() && !s.facts_ended {
            s.stopped_by_endgame = true;
        }
    }
}

/// The agents the endgame stopped while their runners were still going, with what they said after,
/// for a warning.
fn endgame_stopped(agents: &BTreeMap<String, AgentState>) -> Vec<String> {
    agents
        .iter()
        .filter(|(_, s)| s.stopped_by_endgame)
        .map(|(a, s)| format!("{a} ({})", s.done.as_deref().unwrap_or("no done")))
        .collect()
}

/// Seal the record: the manifest (with the outcome so far) and the report, published durably. The
/// run is ok only when nothing failed before and the seal itself succeeded; a seal that fails is
/// the run's failure, and no manifest or report then says ok. Answers `(ok, the seal's result)`.
///
/// The last timings lines come first, since `timings.jsonl` is digested: `seal` (ms to build the
/// manifest: the binaries' digests, provenance, git) and `record` (the record's size so far), then
/// the orchestrator's records are synced, then digested and published.
#[allow(clippy::too_many_arguments)]
fn seal_run(
    run: &Path,
    st: &mut Session,
    spec: &SwarmSpec,
    world: &WorldRecord,
    me: &Path,
    swarm_bin: Option<&Path>,
    outcome: &mut Outcome,
    started_ms: i64,
    t0: Instant,
    fin: &Value,
    ledger: Value,
) -> (bool, Result<(), RecordError>) {
    let t_seal = Instant::now();
    let mut manifest = match st.manifest(spec, world, me, swarm_bin, started_ms, t0, ledger) {
        Ok(m) => m,
        Err(e) => {
            outcome.fail("record", format!("{e}"));
            json!({})
        }
    };
    st.close_records(t_seal, outcome);
    manifest["outcome"] = outcome_json(outcome, fin, st.opened);
    match publish::seal(run, &manifest) {
        Ok(()) => (outcome.failure.is_none(), Ok(())),
        Err(e) => {
            outcome.fail("record", format!("{e}"));
            // say so in the record, best effort: a manifest already on disk carries the failure
            manifest["outcome"] = outcome_json(outcome, fin, st.opened);
            let again = publish::seal(run, &manifest);
            (false, again.and(Err(e)))
        }
    }
}

/// The manifest's `outcome` block.
fn outcome_json(outcome: &Outcome, fin: &Value, opened: bool) -> Value {
    json!({
        "ok": outcome.failure.is_none(),
        "phase": if outcome.failure.is_some() { outcome.phase } else { "done" },
        "why": outcome.failure,
        "closeReason": fin["closeReason"],
        "opened": opened,
    })
}

/// Copy a client's log (the private directory's, trusted) into the record, capped, through the
/// publication helper (a new regular file, never through a symlink). A missing source is nothing to
/// copy; any other failure is the record's error.
fn copy_capped(from: &Path, to: &Path, cap: u64) -> Result<(), String> {
    let f = match std::fs::File::open(from) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(format!("{}: {e}", from.display())),
    };
    let mut buf = Vec::new();
    std::io::Read::read_to_end(&mut std::io::Read::take(f, cap), &mut buf)
        .map_err(|e| format!("{}: {e}", from.display()))?;
    publish::publish(to, &buf).map_err(|e| e.to_string())
}

/// One run's live state.
struct Session {
    run: PathBuf,
    /// The run id (`openswarm_record::rid`), in the plan and the manifest.
    rid: String,
    /// The plan's `archive` block, when the spec has an `[archive]` table.
    plan_archive: Option<Value>,
    private: PathBuf,
    kind: String,
    gateway: Option<HostProc>,
    /// A gateway was started: its ledger must reconcile before the run completes.
    gateway_ran: bool,
    world: Option<HostProc>,
    edge: Option<HostProc>,
    control: PathBuf,
    observer: Option<String>,
    image: Option<PreparedImage>,
    rec: Records,
    services: Services,
    agents: BTreeMap<String, AgentState>,
    sandboxes: Vec<(String, Box<dyn Sandbox>)>,
    rx: Option<mpsc::Receiver<Msg>>,
    facts_tx: Option<mpsc::Sender<Msg>>,
    start_cancel: watch::Sender<bool>,
    start_tasks: tokio::task::JoinSet<Allocation>,
    start_agents: HashMap<tokio::task::Id, String>,
    facts_tasks: tokio::task::JoinSet<()>,
    facts_agents: HashMap<tokio::task::Id, String>,
    starts_at: BTreeMap<String, Instant>,
    opened: bool,
    /// The last guest's `ready`, for the `open` timing.
    last_ready: Option<Instant>,
    /// When the close was decided (asked for, or seen closed), for the `close` timing.
    close_at: Option<Instant>,
    /// The `close` timing is written, once.
    close_timed: bool,
    stops: Vec<StopProof>,
    stop_errors: Vec<String>,
    host_stops: Vec<String>,
    interrupt: Option<watch::Receiver<bool>>,
    /// The project's `openswarm.lock` beside the spec, digested into the manifest at the seal when
    /// it exists (`provenance.json`'s `lock`, #8 A5).
    lock: Option<PathBuf>,
}

impl Session {
    fn new(
        dirs: &Dirs,
        spec: &SwarmSpec,
        plans: &[AgentPlan],
        rid: String,
        plan_archive: Option<Value>,
    ) -> Result<Session> {
        Ok(Session {
            run: dirs.run.clone(),
            rid,
            plan_archive,
            private: dirs.private.clone(),
            kind: spec.sandbox.kind.clone(),
            gateway: None,
            gateway_ran: false,
            world: None,
            edge: None,
            control: dirs.private.join("control.sock"),
            observer: None,
            image: None,
            rec: Records {
                facts: create(&dirs.run.join(files::FACTS))?,
                probes: create(&dirs.run.join(files::PROBES))?,
                timings: create(&dirs.run.join(files::TIMINGS))?,
                error: None,
            },
            services: Services::open(&dirs.run),
            agents: plans.iter().map(|p| (p.short.clone(), AgentState::default())).collect(),
            sandboxes: Vec::new(),
            rx: None,
            facts_tx: None,
            start_cancel: watch::channel(false).0,
            start_tasks: tokio::task::JoinSet::new(),
            start_agents: HashMap::new(),
            facts_tasks: tokio::task::JoinSet::new(),
            facts_agents: HashMap::new(),
            starts_at: BTreeMap::new(),
            opened: false,
            last_ready: None,
            close_at: None,
            close_timed: false,
            stops: Vec::new(),
            stop_errors: Vec::new(),
            host_stops: Vec::new(),
            interrupt: None,
            lock: None,
        })
    }

    fn interrupted(&self) -> bool {
        self.interrupt.as_ref().is_some_and(|r| *r.borrow())
    }

    fn start_agent(
        &mut self,
        provider: Arc<dyn Provider>,
        a: AgentSandbox,
        short: String,
        gate: Arc<Semaphore>,
    ) {
        let mut cancelled = self.start_cancel.subscribe();
        let task = self.start_tasks.spawn(async move {
            let permit = tokio::select! {
                _ = cancelled.wait_for(|stop| *stop) => Err(anyhow!("start cancelled before allocation")),
                permit = gate.acquire_owned() => permit.context("start admission gate closed"),
            };
            let started_at = Instant::now();
            let sandbox = match permit {
                Ok(_permit) if !*cancelled.borrow() => {
                    // Once entered, never select cancellation against this future: it may hold
                    // a live resource or a durable ownership claim that needs its own cleanup.
                    provider.start(&a).await
                }
                Ok(_) => Err(anyhow!("start cancelled before allocation")),
                Err(e) => Err(e),
            };
            Allocation { started_at, sandbox }
        });
        self.start_agents.insert(task.id(), short);
    }

    async fn allocated(
        &mut self,
        outcome: Result<(tokio::task::Id, Allocation), tokio::task::JoinError>,
    ) {
        let (id, allocation) = match outcome {
            Ok(result) => result,
            Err(e) => {
                let agent =
                    self.start_agents.remove(&e.id()).unwrap_or_else(|| "unknown allocator".into());
                let why = format!("allocation task failed; cleanup is unverified: {e}");
                self.stop_errors.push(format!("{agent}: {why}"));
                self.take(Msg::StartFailed { agent, why });
                if self.start_tasks.is_empty() {
                    self.facts_tx = None;
                }
                return;
            }
        };
        let agent = self
            .start_agents
            .remove(&id)
            .expect("every allocator is registered before it is joined");
        match allocation.sandbox {
            Err(e) => self.take(Msg::StartFailed { agent, why: format!("{e:#}") }),
            Ok(sandbox) => {
                // The controller owns this handle before it requests facts. A late success is
                // included in endgame's stop set even after startup cancellation was requested.
                self.sandboxes.push((agent.clone(), sandbox));
                let facts =
                    self.sandboxes.last_mut().expect("just inserted sandbox").1.facts().await;
                let end = Instant::now();
                let (_, sandbox) =
                    self.sandboxes.pop().expect("retained sandbox during facts handoff");
                let ms = end.saturating_duration_since(allocation.started_at).as_millis() as u64;
                let phases = start_phases(allocation.started_at, sandbox.start_steps(), end);
                self.take(Msg::Started { agent: agent.clone(), sandbox, ms, phases });
                match facts {
                    Err(e) => self.take(Msg::FactsEnded { agent, why: Some(format!("{e:#}")) }),
                    Ok(mut facts) => {
                        let tx = self
                            .facts_tx
                            .as_ref()
                            .expect("sender retained until all allocations join")
                            .clone();
                        let short = agent.clone();
                        let task = self.facts_tasks.spawn(async move {
                            let why = loop {
                                match facts.next_clocked().await {
                                    Ok(Some((fact, clock))) => {
                                        let since_start =
                                            allocation.started_at.elapsed().as_millis() as u64;
                                        if tx
                                            .send(Msg::Fact {
                                                agent: short.clone(),
                                                fact,
                                                clock,
                                                since_start,
                                            })
                                            .await
                                            .is_err()
                                        {
                                            return;
                                        }
                                    }
                                    Ok(None) => break None,
                                    Err(e) => break Some(format!("{e:#}")),
                                }
                            };
                            let _ = tx.send(Msg::FactsEnded { agent: short, why }).await;
                        });
                        self.facts_agents.insert(task.id(), agent);
                    }
                }
            }
        }
        if self.start_tasks.is_empty() {
            self.facts_tx = None;
        }
    }

    fn facts_task_ended(&mut self, outcome: Result<(tokio::task::Id, ()), tokio::task::JoinError>) {
        match outcome {
            Ok((id, ())) => {
                self.facts_agents.remove(&id);
            }
            Err(e) => {
                let agent = self
                    .facts_agents
                    .remove(&e.id())
                    .unwrap_or_else(|| "unknown facts reader".into());
                let why = format!("guest facts task failed: {e}");
                self.rec.error.get_or_insert_with(|| format!("{agent}: {why}"));
                self.take(Msg::FactsEnded { agent, why: Some(why) });
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn drive(
        &mut self,
        opts: &Opts,
        spec: &SwarmSpec,
        plans: &[AgentPlan],
        world: &WorldRecord,
        gateway: Option<Value>,
        me: &Path,
        swarm_bin: Option<&Path>,
        fail_probe: Option<String>,
        secret: &Path,
        outcome: &mut Outcome,
    ) -> Result<()> {
        self.interrupt = Some(interrupts()?);
        let logs = self.run.join("logs");
        let p = self.private.clone();
        let s = |x: &Path| x.display().to_string();

        // gateway
        let gw_sock = p.join("gateway.sock");
        if let Some(g) = &gateway {
            publish::publish(&self.run.join("gateway.json"), &serde_json::to_vec_pretty(g)?)?;
            let args = [
                "gateway".into(),
                "--socket".into(),
                s(&gw_sock),
                "--config".into(),
                s(&self.run.join("gateway.json")),
                "--spend".into(),
                s(&self.run.join(files::SPEND)),
                "--edge-secret-file".into(),
                s(secret),
                "--run".into(),
                run_name(&self.run),
            ];
            let g = self.gateway.insert(HostProc::spawn_logged(
                "gateway",
                me,
                &args,
                &logs,
                &mut self.services,
            )?);
            self.gateway_ran = true;
            let until = Instant::now() + Duration::from_secs(10);
            while tokio::net::UnixStream::connect(&gw_sock).await.is_err() {
                if let Some(e) = g.exited() {
                    g.log_failed(&mut self.services);
                    bail!("{e} (see logs/gateway.log)");
                }
                if Instant::now() > until {
                    g.log_failed(&mut self.services);
                    bail!(
                        "the gateway's socket did not come up within 10 s (see logs/gateway.log)"
                    );
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            self.services.up(g);
        }

        // world server
        let args = vec![
            "world".into(),
            "--config".into(),
            s(&self.run.join(files::CONFIG)),
            "--socket".into(),
            s(&p.join("world.sock")),
            "--control".into(),
            s(&self.control),
            "--observer".into(),
            "127.0.0.1:0".into(),
            "--out".into(),
            s(&self.run),
            "--edge-secret-file".into(),
            s(secret),
            "--program".into(),
            serde_json::to_string(&world.argv)?,
        ];
        let mut w = HostProc::spawn_logged("world", me, &args, &logs, &mut self.services)?;
        let ready = w.ready_line(Duration::from_secs(90)).await;
        match &ready {
            Ok(_) => self.services.up(&w),
            Err(_) => w.log_failed(&mut self.services),
        }
        self.world = Some(w);
        let ready = ready?;
        self.observer = ready["observer"].as_str().map(String::from);
        eprintln!(
            "openswarm run: world server up, observer http://{}",
            self.observer.as_deref().unwrap_or("?")
        );

        // edge
        let mut listeners = Vec::new();
        for pl in plans {
            if self.kind == "process" {
                listeners.push(json!({"agent": pl.id, "tcp": "127.0.0.1:0"}));
            } else {
                listeners.push(json!({"agent": pl.id, "unix": p.join("sock").join(&pl.short).join("edge.sock")}));
            }
        }
        let mut limits = Map::new();
        if let Some(r) = spec.limits.edge_rps {
            limits.insert("rps".into(), json!(r));
        }
        if let Some(b) = spec.limits.edge_burst {
            limits.insert("burst".into(), json!(b));
        }
        let mut edge_cfg = json!({"auth": {"profile": "development"}, "agents": listeners, "world": p.join("world.sock"), "secret_file": secret, "limits": limits});
        if gateway.is_some() {
            edge_cfg["gateway"] = json!(gw_sock);
        }
        publish::publish(&self.run.join("edge.json"), &serde_json::to_vec_pretty(&edge_cfg)?)?;
        let args = [
            "edge".into(),
            "--config".into(),
            s(&self.run.join("edge.json")),
            "--access".into(),
            s(&self.run.join(files::ACCESS)),
        ];
        let mut e = HostProc::spawn_logged("edge", me, &args, &logs, &mut self.services)?;
        let ready = e.ready_line(Duration::from_secs(15)).await;
        match &ready {
            Ok(_) => self.services.up(&e),
            Err(_) => e.log_failed(&mut self.services),
        }
        self.edge = Some(e);
        let ready = ready?;
        let mut tcp: BTreeMap<String, std::net::SocketAddr> = BTreeMap::new();
        for l in ready["listeners"].as_array().into_iter().flatten() {
            if let (Some(a), Some(t)) = (l["agent"].as_str(), l["tcp"].as_str()) {
                tcp.insert(a.to_string(), t.parse()?);
            }
        }

        // probe 9, the host's: the gateway refuses an untagged request (and no guest has a path to
        // its socket)
        let (name, ok, detail) = match &gateway {
            None => (
                "host/gateway-untagged-refused",
                true,
                "skipped: no gateway in this run".to_string(),
            ),
            Some(_) => match uds::call(&gw_sock, "GET", "/v1/models", "", CONTROL).await {
                Ok((401, _)) => (
                    "host/gateway-untagged-refused",
                    true,
                    "GET /v1/models without an edge tag: 401".into(),
                ),
                Ok((st, _)) => (
                    "host/gateway-untagged-refused",
                    false,
                    format!("GET /v1/models without an edge tag: {st}"),
                ),
                Err(e) => ("host/gateway-untagged-refused", false, format!("{e:#}")),
            },
        };
        line(
            &mut self.rec,
            Rec::Probes,
            &json!({"agent": "host", "atMs": now_ms(), "name": name, "ok": ok, "detail": detail}),
        );
        if !ok {
            outcome.fail("preflight", format!("probe failed: host {name}: {detail}"));
            return Ok(());
        }

        // provider and image
        let provider: Arc<dyn Provider> = Arc::from(openswarm_sandbox::provider(
            &spec.sandbox.kind,
            spec.sandbox.reason.as_deref(),
            openswarm_sandbox::Options {
                start_parallel: spec.sandbox.start_parallel,
                swarm_bin: swarm_bin.map(Path::to_path_buf),
                work_root: Some(p.join("homes")),
                fail_probe,
            },
        )?);
        let reference = opts
            .image
            .clone()
            .or_else(|| spec.sandbox.image.clone())
            .unwrap_or_else(|| DEFAULT_IMAGE.into());
        let image = ImageSpec { reference };
        // once per run, before any start permit: the `image` timing has no agent
        let t_image = Instant::now();
        let prepared = provider.prepare(&image).await?;
        self.time_phase("image", t_image.elapsed().as_millis() as u64);
        eprintln!(
            "openswarm run: image {} ({} {})",
            prepared.reference, prepared.digest_of, prepared.digest
        );
        self.image = Some(prepared.clone());
        let mut plan = plan_json(
            &self.rid,
            &run_name(&self.run),
            spec,
            plans,
            world,
            &prepared,
            gateway.as_ref(),
            concurrent_runs(&opts.runs, &run_name(&self.run)),
            load1(),
            host_name(),
        );
        // the archive block (ARCHIVE_CONTRACT.md §3): the collector bundles only when it says so;
        // absent with no [archive] in the spec, so the plan reads exactly as before
        if let Some(a) = &self.plan_archive {
            plan["archive"] = a.clone();
        }
        write_atomic(&self.run.join("plan.json"), &plan);

        // sandboxes, at most start_parallel starting at once
        let (tx, rx) = mpsc::channel(1024);
        self.rx = Some(rx);
        self.facts_tx = Some(tx);
        let gate = Arc::new(Semaphore::new(spec.sandbox.start_parallel as usize));
        for pl in plans {
            let edge = if self.kind == "process" {
                EdgeAddr::Tcp(
                    *tcp.get(&pl.id)
                        .with_context(|| format!("the edge reported no port for {}", pl.id))?,
                )
            } else {
                EdgeAddr::Unix(p.join("sock").join(&pl.short).join("edge.sock"))
            };
            let a = AgentSandbox {
                run: run_name(&self.run),
                agent: pl.id.clone(),
                edge,
                facts: p.join("facts").join(&pl.short).join("facts.sock"),
                cpus: spec.sandbox.cpus,
                memory_mib: spec.sandbox.memory_mib,
                image: prepared.clone(),
                settings: pl.settings.clone(),
            };
            let short = pl.short.clone();
            self.starts_at.insert(short.clone(), Instant::now());
            // asked for now; the start itself may wait for a permit
            line(
                &mut self.rec,
                Rec::Timings,
                &json!({"agent": short, "source": "host", "phase": "starting", "atMs": now_ms()}),
            );
            self.start_agent(provider.clone(), a, short, gate.clone());
        }

        // preflight: every guest ready and no probe failed, or no open
        let deadline = Instant::now() + opts.ready_timeout;
        loop {
            if let Some(f) = self.preflight_failure() {
                outcome.fail("preflight", f);
                return Ok(());
            }
            if self.agents.values().all(|a| a.ready) {
                break;
            }
            if self.interrupted() {
                outcome.fail("preflight", INTERRUPTED);
                return Ok(());
            }
            if Instant::now() >= deadline {
                let late: Vec<&String> =
                    self.agents.iter().filter(|(_, a)| !a.ready).map(|(k, _)| k).collect();
                outcome.fail(
                    "preflight",
                    format!("not ready within {} s: {}", opts.ready_timeout.as_secs(), list(&late)),
                );
                return Ok(());
            }
            if let Some(e) = self.host_exited() {
                bail!(e);
            }
            self.pump(Duration::from_millis(200)).await;
        }
        eprintln!("{}", opening_line(self.agents.len(), &probe_counts(&self.run)));

        // open, then watch to the close
        let (st, v) = uds::json(&self.control, "POST", "/control/open", "", CONTROL).await?;
        if st != 200 || v["opened"] != true {
            bail!("the world did not open: {st} {v}");
        }
        self.opened = true;
        self.time_open();
        let mut asked_close = false;
        let mut last_poll = Instant::now() - Duration::from_secs(1);
        loop {
            self.pump(Duration::from_millis(100)).await;
            if let Some(e) = self.host_exited() {
                outcome.fail("run", e.clone());
                if self.world.as_mut().and_then(HostProc::exited).is_none() {
                    self.close_at.get_or_insert_with(Instant::now);
                    let _ = self.close(&format!("stopped: {e}")).await;
                }
                return Ok(());
            }
            if !asked_close && self.interrupted() {
                outcome.fail("run", INTERRUPTED);
                self.close_at.get_or_insert_with(Instant::now);
                self.close(INTERRUPTED).await?;
                asked_close = true;
            }
            if !asked_close && self.agents.values().all(|a| a.done.is_some() || a.facts_ended) {
                self.close_at.get_or_insert_with(Instant::now);
                self.close(ALL_DONE).await?;
                asked_close = true;
            }
            if last_poll.elapsed() >= Duration::from_millis(500) {
                last_poll = Instant::now();
                let (_, v) = uds::json(&self.control, "GET", "/control/state", "", CONTROL).await?;
                if v["state"] == "closed" {
                    // closed by the world itself (its duration): decided by this poll at the latest
                    self.close_at.get_or_insert_with(Instant::now);
                    self.time_close();
                    eprintln!(
                        "openswarm run: closed: {}",
                        v["closeReason"].as_str().unwrap_or("?")
                    );
                    return Ok(());
                }
            }
        }
    }

    /// One host timing line without an agent (`source`, `phase`, `ms`, `atMs`): the run's own
    /// phases. Append, no fsync (the seal's sync covers it), the same writer as the agents' lines.
    fn time_phase(&mut self, phase: &str, ms: u64) {
        line(
            &mut self.rec,
            Rec::Timings,
            &json!({"source": "host", "phase": phase, "ms": ms, "atMs": now_ms()}),
        );
    }

    /// `open`: ms from the last guest's `ready` to the world's open.
    fn time_open(&mut self) {
        if let Some(r) = self.last_ready {
            self.time_phase("open", r.elapsed().as_millis() as u64);
        }
    }

    /// `close`, once: ms from the close decision to every started agent done (its `done`, or its
    /// facts ended) or stopped. Only for a run that opened.
    fn time_close(&mut self) {
        let Some(at) = self.close_at else { return };
        if self.close_timed || !self.opened {
            return;
        }
        let finished = |a: &AgentState| a.done.is_some() || a.facts_ended || a.stopped;
        if self.agents.values().filter(|a| a.started).all(finished) {
            self.close_timed = true;
            self.time_phase("close", at.elapsed().as_millis() as u64);
        }
    }

    /// The orchestrator's last timings lines, `seal` (ms since `t_seal`) and `record`, then its
    /// records synced. A record write that failed since the endgame (these lines, the replay's)
    /// fails the run here, before the seal digests a torn record.
    fn close_records(&mut self, t_seal: Instant, outcome: &mut Outcome) {
        self.time_phase("seal", t_seal.elapsed().as_millis() as u64);
        self.time_record();
        if let Some(e) = self.rec.error.take() {
            outcome.fail("record", e);
        }
        // the orchestrator's own records are on disk before they are digested and sealed
        if let Err(e) = self.rec.sync() {
            outcome.fail("record", e);
        }
    }

    /// `record`: `{source, phase, atMs, bytes, files}`, the regular files the seal digests (all but
    /// the manifest, the report and what the collector owns) as they stand before this line.
    fn time_record(&mut self) {
        let (bytes, n) = record_size(&self.run);
        line(
            &mut self.rec,
            Rec::Timings,
            &json!({"source": "host", "phase": "record", "atMs": now_ms(), "bytes": bytes, "files": n}),
        );
    }

    async fn close(&self, why: &str) -> Result<Value> {
        let (st, v) = uds::json(
            &self.control,
            "POST",
            "/control/close",
            &json!({"why": why}).to_string(),
            CONTROL,
        )
        .await?;
        if st != 200 {
            bail!("close: {st} {v}");
        }
        Ok(v)
    }

    fn host_exited(&mut self) -> Option<String> {
        let mut first = None;
        for p in [&mut self.world, &mut self.edge, &mut self.gateway].into_iter().flatten() {
            if let Some(e) = p.exited() {
                p.log_end(&mut self.services, false);
                first.get_or_insert(e);
            }
        }
        first
    }

    /// The first reason the world must not open: a failed start, a failed probe, a guest that ended
    /// before ready.
    fn preflight_failure(&self) -> Option<String> {
        self.agents.iter().find_map(|(a, s)| {
            if let Some(w) = &s.start_failed {
                return Some(format!("{a} did not start: {w}"));
            }
            if let Some(p) = &s.probe_failed {
                return Some(format!("probe failed: {a} {p}"));
            }
            if let Some(e) = &s.required_probes {
                return Some(format!("{a}: {e}"));
            }
            if !s.ready && (s.done.is_some() || s.facts_ended) {
                return Some(format!(
                    "{a} ended before it was ready: {}",
                    s.done.as_deref().unwrap_or("its facts ended")
                ));
            }
            None
        })
    }

    /// Take messages for up to `wait` (at least one if any arrives).
    async fn pump(&mut self, wait: Duration) {
        let mut rx = self.rx.take();
        let until = tokio::time::Instant::now() + wait;
        loop {
            tokio::select! {
                _ = tokio::time::sleep_until(until) => break,
                outcome = self.start_tasks.join_next_with_id(), if !self.start_tasks.is_empty() => {
                    if let Some(outcome) = outcome { self.allocated(outcome).await; }
                }
                outcome = self.facts_tasks.join_next_with_id(), if !self.facts_tasks.is_empty() => {
                    if let Some(outcome) = outcome { self.facts_task_ended(outcome); }
                }
                message = async {
                    match rx.as_mut() {
                        Some(rx) => rx.recv().await,
                        None => std::future::pending().await,
                    }
                } => {
                    match message { Some(m) => self.take(m), None => rx = None }
                }
            }
        }
        self.rx = rx;
    }

    fn take(&mut self, m: Msg) {
        self.take_one(m);
        // a `done` or the end of its facts may be the last agent's after the close
        self.time_close();
    }

    fn take_one(&mut self, m: Msg) {
        let at = now_ms();
        match m {
            Msg::Started { agent, sandbox, ms, phases } => {
                let s = self.agents.entry(agent.clone()).or_default();
                s.started = true;
                s.start_ms = Some(ms);
                // the sub-phases first, each `atMs` its end on the clock of the `start` line
                for p in phases {
                    let end_at = at - ms.saturating_sub(p.end) as i64;
                    line(
                        &mut self.rec,
                        Rec::Timings,
                        &json!({"agent": agent, "source": "host", "phase": p.phase, "ms": p.ms, "atMs": end_at}),
                    );
                }
                line(
                    &mut self.rec,
                    Rec::Timings,
                    &json!({"agent": agent, "source": "host", "phase": "start", "ms": ms, "atMs": at}),
                );
                self.sandboxes.push((agent, sandbox));
            }
            Msg::StartFailed { agent, why } => {
                eprintln!("openswarm run: {agent} did not start: {why}");
                line(
                    &mut self.rec,
                    Rec::Facts,
                    &json!({"agent": agent, "atMs": at, "k": "host", "line": format!("start failed: {why}")}),
                );
                self.agents.entry(agent).or_default().start_failed = Some(why);
            }
            Msg::FactsEnded { agent, why } => {
                if let Some(w) = &why {
                    line(
                        &mut self.rec,
                        Rec::Facts,
                        &json!({"agent": agent, "atMs": at, "k": "host", "line": format!("facts: {w}")}),
                    );
                }
                let s = self.agents.entry(agent.clone()).or_default();
                s.facts_ended = true;
                // a refused guest line, as a probe the collector can read (the host's, by
                // `origin`); never `probe_failed`: the facts ending already fails what it must
                if let Some(w) = why.as_deref().filter(|w| refused_line(w)) &&
                    !s.facts_flagged
                {
                    s.facts_flagged = true;
                    line(
                        &mut self.rec,
                        Rec::Facts,
                        &json!({"k": "probe", "name": "facts", "ok": false, "detail": cut(w, 256), "origin": "host", "agent": agent, "atMs": at}),
                    );
                }
            }
            Msg::Fact { agent, fact, clock, since_start } => {
                let mut v = serde_json::to_value(&fact).unwrap_or(Value::Null);
                v["agent"] = json!(agent);
                v["atMs"] = json!(at);
                // the version header is not a fact: no clocks are written or checked for it
                let header = matches!(fact, Fact::Facts { .. });
                // events/1 G1: the guest's uptime and wall clock, as written, after the host's keys
                if let Some(up) = clock.up.filter(|_| !header) {
                    v["up"] = json!(up);
                }
                if let Some(t) = clock.guest_t.filter(|_| !header) {
                    v["guestT"] = json!(t);
                }
                line(&mut self.rec, Rec::Facts, &v);
                let s = self.agents.entry(agent.clone()).or_default();
                // its first line from the facts socket: ms after its `start` ended (host clock)
                if let Some(start) = s.start_ms.take() {
                    line(
                        &mut self.rec,
                        Rec::Timings,
                        &json!({"agent": agent, "source": "host", "phase": "facts.first", "ms": since_start.saturating_sub(start), "atMs": at}),
                    );
                }
                if self.kind == "docker" && matches!(fact, Fact::Episode { .. }) {
                    s.probe_failed.get_or_insert_with(|| {
                        "Docker guest reported native episode accounting".into()
                    });
                }
                // A fact without them (a guest that predates them, or the process shim) is kept and
                // flagged once per agent, as the host's probe (`origin`, which a guest's strict
                // line cannot carry); never a reason to fail the run.
                if !header && (clock.up.is_none() || clock.guest_t.is_none()) && !s.clock_flagged {
                    s.clock_flagged = true;
                    line(
                        &mut self.rec,
                        Rec::Facts,
                        &json!({"k": "probe", "name": "clock", "ok": false, "detail": "fact without up/guestT", "origin": "host", "agent": agent, "atMs": at}),
                    );
                }
                match fact {
                    Fact::Ready => {
                        s.ready = true;
                        // Root pushes every probe before `ready` on the same ordered stream, so
                        // the ledger is complete here. Only an isolating provider has a set.
                        if let Some(required) = required_for(&self.kind, GuestKind::Agent) {
                            s.required_probes = s.probes.check(required).err();
                        }
                        self.last_ready = Some(Instant::now());
                        let ms = self
                            .starts_at
                            .get(&agent)
                            .map_or(since_start, |t| t.elapsed().as_millis() as u64);
                        line(
                            &mut self.rec,
                            Rec::Timings,
                            &json!({"agent": agent, "source": "host", "phase": "ready", "ms": ms, "atMs": at}),
                        );
                    }
                    Fact::Probe { name, ok, detail } => {
                        s.probes.record(&name, Some(ok), &detail);
                        line(
                            &mut self.rec,
                            Rec::Probes,
                            &json!({"agent": agent, "atMs": at, "name": name, "ok": ok, "detail": detail}),
                        );
                        if !ok && s.probe_failed.is_none() {
                            s.probe_failed = Some(format!("{name}: {detail}"));
                        }
                    }
                    Fact::Timing { phase, ms } => {
                        line(
                            &mut self.rec,
                            Rec::Timings,
                            &json!({"agent": agent, "source": "guest", "phase": phase, "ms": ms, "atMs": at}),
                        );
                    }
                    Fact::Done { why } => s.done = Some(why),
                    Fact::Survivors { n } => s.survivors = Some(n),
                    // A guest speaking another facts protocol is stopped like a failed probe:
                    // nothing it says afterwards can be read with confidence.
                    Fact::Facts { v } if v != openswarm_proto::FACTS_VERSION => {
                        if s.probe_failed.is_none() {
                            s.probe_failed = Some(format!(
                                "facts protocol v{v}, this host speaks v{}",
                                openswarm_proto::FACTS_VERSION
                            ));
                        }
                    }
                    // Root's cleanup proof per episode; the helper compares `launches` with the
                    // recipe.
                    Fact::Episode { state, cgroup_empty, agent_procs, .. }
                        if !cgroup_empty ||
                            agent_procs > 0 ||
                            state == openswarm_proto::EpisodeState::ProofFailed =>
                    {
                        s.episodes_unclean += 1;
                    }
                    Fact::PrototypeEpisode {
                        n,
                        state,
                        agent_procs,
                        stdout_bytes,
                        stderr_bytes,
                        ..
                    } => {
                        if self.kind != "docker" {
                            s.probe_failed.get_or_insert_with(|| {
                                "Docker prototype evidence on a non-Docker guest".into()
                            });
                        }
                        if agent_procs > 0 || state == openswarm_proto::EpisodeState::ProofFailed {
                            s.episodes_unclean += 1;
                        }
                        if n as usize != s.prototype_episodes.len() + 1 ||
                            s.prototype_episodes
                                .insert(n, (stdout_bytes, stderr_bytes))
                                .is_some()
                        {
                            s.probe_failed.get_or_insert_with(|| {
                                "prototype episode evidence has a gap or duplicate".into()
                            });
                        }
                    }
                    // The CLI path boots cold guests only: snapshot facts on a cold handle refuse
                    // (`docs/RUST_SNAPSHOTS.md` §2.5 first-facts rule).
                    Fact::Sealed { .. } | Fact::Restored { .. } | Fact::Bound { .. } => {
                        if s.probe_failed.is_none() {
                            s.probe_failed = Some("snapshot fact on a cold guest".into());
                        }
                    }
                    Fact::Facts { .. } |
                    Fact::Launches { .. } |
                    Fact::Episode { .. } |
                    Fact::Runner { .. } |
                    Fact::World { .. } => {}
                    Fact::Log { .. } => {}
                }
            }
        }
    }

    /// Close if still open, collect the last facts, stop every sandbox with proof, stop the host
    /// processes.
    async fn endgame(&mut self, opts: &Opts, outcome: &mut Outcome) {
        if self.world.as_mut().is_some_and(|w| w.exited().is_none()) {
            let why = if self.opened { INTERRUPTED } else { PREFLIGHT_FAILED };
            self.close_at.get_or_insert_with(Instant::now);
            // a world still open (an error above) or never opened (preflight) is closed with its
            // reason
            if let Err(e) = self.close(why).await &&
                outcome.failure.is_none()
            {
                outcome.fail("endgame", format!("close: {e:#}"));
            }
        }
        // every start in flight lands (so every sandbox started is stopped)
        self.start_cancel.send_replace(true);
        // Every admitted provider call has its own deadline. Never abandon an in-flight start
        // at a shorter controller timeout: its late sandbox still belongs in the stop set.
        while !self.start_tasks.is_empty() {
            self.pump(Duration::from_millis(100)).await;
        }
        // the guests see the close, their runners end, root reports done and survivors
        let until = Instant::now() + opts.endgame_timeout;
        let started: Vec<String> = self.sandboxes.iter().map(|(a, _)| a.clone()).collect();
        while Instant::now() < until &&
            !started
                .iter()
                .all(|a| self.agents[a].survivors.is_some() || self.agents[a].facts_ended)
        {
            self.pump(Duration::from_millis(100)).await;
        }
        let missing: Vec<&String> =
            started.iter().filter(|a| self.agents[*a].survivors.is_none()).collect();
        if !missing.is_empty() && self.opened {
            eprintln!(
                "openswarm run: no survivors fact within {} s from {}",
                opts.endgame_timeout.as_secs(),
                list(&missing)
            );
        }
        mark_endgame_stopped(&mut self.agents, &started);
        // stop every sandbox (in parallel) and read back that nothing is left
        let grace = Duration::from_secs(10);
        let mut set = tokio::task::JoinSet::new();
        for (agent, mut sb) in std::mem::take(&mut self.sandboxes) {
            let logs = self.run.join("logs").join(&agent);
            let expected =
                (self.kind == "docker").then(|| self.agents[&agent].prototype_episodes.clone());
            set.spawn(async move {
                let export = match sb.collect_logs(&logs).await {
                    Ok(()) => expected
                        .as_ref()
                        .map_or(Ok(()), |episodes| verify_prototype_logs(&logs, episodes)),
                    Err(e) => Err(e),
                };
                // Export failure must not prevent teardown, and successful removal must not
                // erase the missing-data error from the run verdict.
                let r = sb.stop(grace).await;
                (agent, export, r)
            });
        }
        while let Some(r) = set.join_next().await {
            match r {
                Ok((agent, export, Ok(proof))) => {
                    if let Err(e) = export {
                        self.rec.error.get_or_insert(format!("{agent}: client log export: {e:#}"));
                    }
                    line(
                        &mut self.rec,
                        Rec::Timings,
                        &json!({"agent": agent, "source": "host", "phase": "stopped", "atMs": now_ms()}),
                    );
                    self.agents.entry(agent).or_default().stopped = true;
                    self.time_close();
                    self.stops.push(proof);
                }
                Ok((agent, export, Err(e))) => {
                    if let Err(e) = export {
                        self.rec.error.get_or_insert(format!("{agent}: client log export: {e:#}"));
                    }
                    self.stop_errors.push(format!("{agent}: {e:#}"));
                }
                Err(e) => self.stop_errors.push(format!("a stop task: {e}")),
            }
        }
        if !self.stop_errors.is_empty() {
            outcome.fail("endgame", format!("stop not proven: {}", self.stop_errors.join("; ")));
        }
        self.stops.sort_by(|a, b| a.sandbox.cmp(&b.sandbox));
        // the facts that were still in flight
        let until = Instant::now() + Duration::from_secs(5);
        while self.rx.is_some() && Instant::now() < until {
            self.pump(Duration::from_millis(50)).await;
        }
        let tasks_until = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            match tokio::time::timeout_at(tasks_until, self.facts_tasks.join_next_with_id()).await {
                Ok(Some(result)) => self.facts_task_ended(result),
                Ok(None) => break,
                Err(_) => {
                    outcome.fail("endgame", "guest facts tasks did not drain after teardown");
                    self.facts_tasks.abort_all();
                    while let Some(result) = self.facts_tasks.join_next_with_id().await {
                        self.facts_task_ended(result);
                    }
                    break;
                }
            }
        }
        // edge, gateway, then the world (which writes final.json if it has not yet)
        for p in [&mut self.edge, &mut self.gateway, &mut self.world].into_iter().flatten() {
            // The gateway drains calls for 60 s, then grants cancellation settlements 5 s.
            // Leave another 10 s for its durable seal before escalating to SIGKILL.
            let grace = if p.name == "gateway" { 75 } else { 15 };
            // an end before the stop is its own; one after it was asked for
            p.log_end(&mut self.services, false);
            let r = p.stop(Duration::from_secs(grace)).await;
            p.log_end(&mut self.services, true);
            self.host_stops.push(r);
        }
    }

    /// The manifest, less `outcome` and `files` (the seal adds those): versions and provenance, the
    /// recording format and durability mode, the spec, the sandbox, the world, every binary's
    /// digest, the stop proofs, the ledger. A digest that cannot be read is an error, never a
    /// placeholder.
    #[allow(clippy::too_many_arguments)]
    fn manifest(
        &self,
        spec: &SwarmSpec,
        world: &WorldRecord,
        me: &Path,
        swarm_bin: Option<&Path>,
        started_ms: i64,
        t0: Instant,
        ledger: Value,
    ) -> Result<Value, RecordError> {
        let sha = |p: &Path| {
            digest::file(p).map_err(|e| RecordError::UnsafeFile {
                path: p.to_path_buf(),
                op: "digest",
                why: format!("{e:#}"),
                source: None,
            })
        };
        let mut bins = Map::new();
        bins.insert("openswarm".into(), json!({"path": me, "sha256": sha(me)?}));
        if let Some(s) = swarm_bin {
            bins.insert("swarm".into(), json!({"path": s, "sha256": sha(s)?}));
        }
        if let Some(prog) = world.argv.first() {
            bins.insert(
                "worldProgram".into(),
                json!({"path": prog, "sha256": sha(Path::new(prog))?}),
            );
        }
        let uid =
            std::fs::metadata(&self.run).map(|m| m.uid()).map_err(|e| RecordError::UnsafeFile {
                path: self.run.clone(),
                op: "stat",
                why: e.to_string(),
                source: Some(e),
            })?;
        let provenance = openswarm_record::build_provenance!().with_world_via(&world.via);
        let mut m = json!({
            "run": run_name(&self.run),
            "rid": self.rid,
            "recordFormat": format::declaration(),
            "provenance": provenance,
            "durability": openswarm_world::DURABILITY.to_json(),
            "openswarm": {"version": env!("CARGO_PKG_VERSION"), "commit": env!("OPENSWARM_COMMIT")},
            "git": git(),
            "startedAtMs": started_ms,
            "endedAtMs": now_ms(),
            "wallMs": t0.elapsed().as_millis() as u64,
            "spec": {"name": spec.name, "world": spec.world.name, "agents": spec.agents.count, "client": spec.agents.client},
            "sandbox": {"kind": spec.sandbox.kind, "reason": spec.sandbox.reason, "image": self.image},
            "hostUsers": format!("same user (uid {uid}): gateway, world and edge are separate processes of one user"),
            "world": world,
            "observer": self.observer,
            "binaries": bins,
            "stops": self.stops,
            "stopErrors": self.stop_errors,
            "hostStops": self.host_stops,
            "ledger": ledger,
        });
        // only when the gateway stopped recording call bodies: why (LIVE_API.md §9.2)
        if let Some(why) = openswarm_record::bodies_stopped(&self.run) {
            m["bodiesStopped"] = why.into();
        }
        // what the run ran on (`provenance.json`, #8 A5), read now, at the seal and only for an
        // archived run (with `[archive]` off the manifest is as before): the machine, and the
        // sha256 of the project's lock when there is one (at most 1 MiB; else absent)
        let archived = self.plan_archive.as_ref().is_some_and(|a| a["enabled"] == true);
        if archived {
            m["host"] = openswarm_record::host::facts();
        }
        if archived &&
            let Some(lock) = self.lock.as_deref() &&
            std::fs::symlink_metadata(lock).is_ok_and(|md| md.is_file() && md.len() <= 1 << 20) &&
            let Ok(d) = digest::file(lock)
        {
            m["lock"] = json!({ "sha256": d });
        }
        // the image's launch-manifest digest, linking its OCI identity to a native run's, only
        // when this checkout's image build pinned exactly the image the run ran
        if archived &&
            let Some(img) = self.image.as_ref() &&
            let Some(l) = repo()
                .and_then(|r| guest_build_inputs(&r))
                .and_then(|p| build_launches(&img.digest, &p))
        {
            m["sandbox"]["image"]["launchesDigest"] = l.into();
        }
        if self.kind == "docker" {
            m["sandbox"]["profile"] = "prototype".into();
            m["sandbox"]["prototypeOnly"] = true.into();
            m["sandbox"]["securityAcceptance"] = false.into();
            m["sandbox"]["resourceScope"] = "container".into();
            m["sandbox"]["episodeCleanup"] = "uid-cohort".into();
        }
        Ok(m)
    }
}

/// The total bytes and the number of the run's record files: every regular file under `run` the
/// seal digests (never the manifest, the report or [`publish::COLLECTOR_OWNED`]), symlinks not
/// followed. An entry that cannot be read is left out: this is a measurement, the seal checks the
/// record.
fn record_size(run: &Path) -> (u64, u64) {
    fn walk(dir: &Path, top: bool, out: &mut (u64, u64)) {
        let Ok(entries) = std::fs::read_dir(dir) else { return };
        for e in entries.flatten() {
            let name = e.file_name();
            let name = name.to_string_lossy();
            let skipped = [files::MANIFEST, files::REPORT]
                .iter()
                .chain(publish::COLLECTOR_OWNED.iter())
                .any(|s| *s == name);
            if top && skipped {
                continue;
            }
            let Ok(m) = std::fs::symlink_metadata(e.path()) else { continue };
            if m.is_dir() {
                walk(&e.path(), false, out);
            } else if m.is_file() {
                out.0 += m.len();
                out.1 += 1;
            }
        }
    }
    let mut out = (0, 0);
    walk(run, true, &mut out);
    out
}

/// The facts reader's end reason names a refused guest line: a bad line, or one over the line
/// cap (the owned reader's and the legacy reader's wording alike).
fn refused_line(why: &str) -> bool {
    why.contains("bad fact line") || why.contains("a line over ")
}

/// `s`, at most `max` bytes, cut on a character boundary.
fn cut(s: &str, max: usize) -> &str {
    let mut end = s.len().min(max);
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn run_name(run: &Path) -> String {
    run.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

fn list(v: &[&String]) -> String {
    let mut s: Vec<&str> = v.iter().take(8).map(|x| x.as_str()).collect();
    if v.len() > 8 {
        s.push("…");
    }
    s.join(", ")
}

/// The repository's commit and whether the tree had changes, when this runs from a checkout.
fn git() -> Value {
    let Some(r) = repo() else {
        return json!({"commit": env!("OPENSWARM_COMMIT"), "source": "build"})
    };
    let out = |args: &[&str]| {
        std::process::Command::new("git")
            .arg("-C")
            .arg(&r)
            .args(args)
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
    };
    json!({
        "commit": out(&["rev-parse", "HEAD"]),
        "dirty": out(&["status", "--porcelain", "--untracked-files=no"]).map(|s| !s.is_empty()),
        "source": "checkout",
    })
}

#[cfg(test)]
mod tests {
    /// The development image's launch digest comes from the build's `inputs.json` only when that
    /// build made the image the run pinned (#8 A5).
    #[test]
    fn the_build_launch_digest_links_only_the_pinned_image() {
        let dir = std::env::temp_dir().join(format!("osw-build-inputs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let inputs = dir.join("inputs.json");
        let pinned = format!("sha256:{}", "a".repeat(64));
        assert_eq!(build_launches(&pinned, &inputs), None, "no build inputs, no link");
        let write = |manifest: &str, launches: &str| {
            std::fs::write(
                &inputs,
                json!({"image_manifest_digest": manifest, "launches_digest": launches}).to_string(),
            )
            .unwrap();
        };
        write(&pinned, &"b".repeat(64));
        assert_eq!(build_launches(&pinned, &inputs), Some(format!("sha256:{}", "b".repeat(64))));
        let other = format!("sha256:{}", "c".repeat(64));
        assert_eq!(build_launches(&other, &inputs), None, "another image's build says nothing");
        write(&pinned, "not a digest");
        assert_eq!(build_launches(&pinned, &inputs), None);
        std::fs::write(&inputs, vec![b' '; (BUILD_INPUTS_MAX + 1) as usize]).unwrap();
        assert_eq!(build_launches(&pinned, &inputs), None, "oversized");
        let link = dir.join("link.json");
        write(&pinned, &"b".repeat(64));
        std::os::unix::fs::symlink(&inputs, &link).unwrap();
        assert_eq!(build_launches(&pinned, &link), None, "never through a symlink");
        assert_eq!(
            guest_build_inputs(Path::new("/r/src/rust")),
            Some(PathBuf::from("/r/.runs/guest-image/inputs.json"))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    use super::*;

    fn spec(extra: &str) -> SwarmSpec {
        SwarmSpec::from_toml(&format!(
            "name = \"t\"\n[world]\nname = \"market\"\nseed = 3\n[agents]\ncount = 4\nclient = \"scripted\"\n{extra}\n\
             [sandbox]\nkind = \"process\"\nreason = \"test\"\n"
        ))
        .unwrap()
    }

    #[test]
    fn plans_apply_overrides() {
        let s = spec("policy = \"greedy\"\noverrides = [{from = 2, to = 3, policy = \"hostile\"}]");
        let p = plan(&s).unwrap();
        let pol: Vec<&str> = p.iter().map(|a| a.policy.as_str()).collect();
        assert_eq!(pol, ["greedy", "hostile", "hostile", "greedy"]);
        assert_eq!((p[0].id.as_str(), p[0].short.as_str()), ("local/agent-1", "agent-1"));
        assert_eq!(p[0].settings["client"], "scripted");
        assert_eq!(
            (p[0].settings["policy"].as_str(), p[1].settings["policy"].as_str()),
            ("greedy", "hostile")
        );
        let mut invalid = s;
        invalid.agents.overrides[0].to = 5;
        assert_eq!(
            invalid.check().unwrap_err(),
            "agents.overrides: from = 2, to = 5 is not a range within 1..=4"
        );
        invalid.agents.overrides[0].to = 3;
        invalid.agents.overrides[0].client = Some("codex".into());
        assert!(invalid.check().unwrap_err().contains("agents.client"));
        invalid.agents.overrides[0].client = Some("command".into());
        assert_eq!(invalid.check().unwrap_err(), "agents.command is required for client = command");
    }

    #[test]
    fn config_has_stub_moves_and_policies() {
        let s = spec("");
        let p = plan(&s).unwrap();
        let w = WorldRecord {
            name: "market".into(),
            target: "market".into(),
            via: "dev".into(),
            argv: vec!["x".into()],
            source_sha256: String::new(),
            source_files: 0,
        };
        let c = engine_config(&s, &p, &w);
        assert_eq!(c["stubMoves"], true);
        assert_eq!(c["task"], "market");
        assert_eq!(c["seed"], 3);
        assert_eq!(c["agents"], json!(["agent-1", "agent-2", "agent-3", "agent-4"]));
        assert_eq!(c["policies"]["agent-4"], "greedy");
        assert_eq!(c["durationS"], 300.0);
        assert!(c.get("state").is_none(), "no world state record without the spec or the archive");
        let mut s = s;
        s.world.state = Some(true);
        s.world.state_every = 16;
        let c = engine_config(&s, &p, &w);
        assert_eq!(c["state"], json!({"every": 16, "maxBytes": 262_144}));
    }

    /// A process run's probes are all skipped: the terminal gives the counts and never calls
    /// them passed, and `report.md` gives the same counts from the same records.
    #[test]
    fn skipped_probes_are_counted_never_passed_and_match_the_report() {
        /// Removes the scratch directory when the test ends, failed or not.
        struct Scratch(PathBuf);
        impl Drop for Scratch {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let scratch =
            Scratch(std::env::temp_dir().join(format!("osr-probes-{}", std::process::id())));
        let d = scratch.0.clone();
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        // the lines `Session` writes: the host's gateway probe, then each guest's probes as the
        // process provider sends them
        let mut lines = vec![
            json!({"agent": "host", "atMs": 1, "name": "host/gateway-untagged-refused", "ok": true, "detail": "skipped: no gateway in this run"}),
        ];
        for agent in ["agent-1", "agent-2", "agent-3"] {
            for name in openswarm_sandbox::process::PROBES {
                lines.push(json!({"agent": agent, "atMs": 2, "name": name, "ok": true, "detail": openswarm_sandbox::process::SKIPPED}));
            }
        }
        let text: String = lines.iter().map(|l| format!("{l}\n")).collect();
        std::fs::write(d.join(files::PROBES), text).unwrap();

        let counts = probe_counts(&d);
        let n = openswarm_sandbox::process::PROBES.len() * 3;
        assert_eq!(
            counts,
            format!(
                "probes: 0 passed, {} skipped ({n} process provider: no confinement, 1 no gateway \
                 in this run), 0 failed",
                n + 1
            )
        );
        let opening = opening_line(3, &counts);
        assert!(!opening.contains("every probe passed"), "{opening}");
        assert!(!opening.contains("probes passed"), "{opening}");
        assert!(opening.contains("0 passed"), "{opening}");

        let report = openswarm_record::report::build(&d).unwrap();
        assert!(report.contains(&format!("\n- {counts}\n")), "{report}");
        drop(scratch);
        assert!(!d.exists());
    }

    #[test]
    fn fail_probe_needs_the_harness_flag() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |k: &str| pairs.iter().find(|(n, _)| *n == k).map(|(_, v)| v.to_string())
        };
        assert_eq!(test_fail_probe(env(&[("OPENSWARM_TEST_FAIL_PROBE", "agent/no-iface")])), None);
        assert_eq!(
            test_fail_probe(env(&[
                ("OPENSWARM_TEST_FAIL_PROBE", "agent/no-iface"),
                ("OPENSWARM_TEST_HARNESS", "yes")
            ])),
            None
        );
        assert_eq!(
            test_fail_probe(env(&[
                ("OPENSWARM_TEST_FAIL_PROBE", "agent/no-iface"),
                ("OPENSWARM_TEST_HARNESS", "1")
            ])),
            Some("agent/no-iface".into())
        );
    }

    #[test]
    fn the_outcome_block_never_says_ok_after_a_failure() {
        let mut o = Outcome::default();
        let fin = json!({"closeReason": "all agents done"});
        let v = outcome_json(&o, &fin, true);
        assert_eq!((v["ok"].as_bool(), v["phase"].as_str()), (Some(true), Some("done")));
        o.fail("record", "final.json: missing: the game never closed");
        o.fail("replay", "later, ignored: the first failure is the outcome");
        let v = outcome_json(&o, &Value::Null, true);
        assert_eq!((v["ok"].as_bool(), v["phase"].as_str()), (Some(false), Some("record")));
        assert_eq!(v["why"], "final.json: missing: the game never closed");
        assert!(v["closeReason"].is_null());
    }

    fn world_record() -> WorldRecord {
        WorldRecord {
            name: "market".into(),
            target: "market".into(),
            via: "dev".into(),
            argv: vec!["x".into()],
            source_sha256: String::new(),
            source_files: 0,
        }
    }

    #[test]
    fn plan_json_names_slots_and_services_only() {
        let s = spec("model = \"m1\"\n[observe]\nlive = false");
        let p = plan(&s).unwrap();
        let img = PreparedImage {
            reference: "openswarm-guest:dev".into(),
            digest: "sha256:ab".into(),
            digest_of: "binary",
            index_digest: None,
            runtime: "process".into(),
        };
        let gw = json!({"mode": "mock", "models": ["m1"]});
        let rid = openswarm_record::rid::mint(1_792_161_000_000).unwrap();
        let v = plan_json(
            &rid,
            "market-20261016t143000z",
            &s,
            &p,
            &world_record(),
            &img,
            Some(&gw),
            vec!["r-1".into()],
            Some(0.5),
            Some("h".into()),
        );
        assert_eq!(v["schema"], "openswarm.plan/1");
        assert_eq!(
            (v["rid"].as_str(), v["sourceName"].as_str()),
            (Some(rid.as_str()), Some("market-20261016t143000z"))
        );
        assert_eq!(v["live"], false);
        assert_eq!(
            v["world"],
            json!({"name": "market", "seed": 3, "durationS": 300.0, "channels": {}})
        );
        // the world state record, when the run asks for one: the engine config's object
        let mut on = s.clone();
        on.world.state = Some(true);
        on.world.state_every = 16;
        let v2 = plan_json(&rid, "m", &on, &p, &world_record(), &img, None, vec![], None, None);
        assert_eq!(v2["world"]["state"], json!({"every": 16, "maxBytes": 262_144}));
        assert_eq!(
            v["agents"][1],
            json!({"agent": "agent-2", "slot": 2, "client": "scripted", "model": "m1", "policy": "greedy"})
        );
        assert_eq!(v["services"], json!(["gateway", "world", "edge"]));
        assert_eq!(v["sandbox"], json!({"kind": "process", "runtime": "process"}));
        assert_eq!(v["image"], json!({"reference": "openswarm-guest:dev", "digest": "sha256:ab"}));
        assert_eq!(v["gateway"]["models"], json!(["m1"]));
        assert_eq!(v["gateway"]["recordBodies"], false, "absent from the config: not recorded");
        let gw = json!({"mode": "mock", "record_bodies": true});
        let on = plan_json(&rid, "m", &s, &p, &world_record(), &img, Some(&gw), vec![], None, None);
        assert_eq!(on["gateway"]["recordBodies"], true);
        assert_eq!(
            (v["concurrent"][0].as_str(), v["hostLoad"]["load1"].as_f64()),
            (Some("r-1"), Some(0.5))
        );
        let text = v.to_string();
        for bad in ["sock", "port", "key_file", "tcp", "127.0.0.1"] {
            assert!(!text.contains(bad), "{bad} in {text}");
        }
        let v =
            plan_json(&rid, "m", &spec(""), &p, &world_record(), &img, None, vec![], None, None);
        assert_eq!((v["live"].as_bool(), v["gateway"].is_null()), (Some(true), true));
        assert_eq!(v["services"], json!(["world", "edge"]));
        assert!(v["hostLoad"]["load1"].is_null());
        assert!(v["atMs"].as_i64().unwrap() > 1_700_000_000_000);
    }

    #[test]
    fn call_bodies_are_recorded_by_default_on_the_dev_profile_only() {
        let rb = |extra: &str, dev: bool| {
            let s = spec(&format!("[gateway]\nmode = \"mock\"\n{extra}"));
            gateway_config(&s, dev).unwrap().unwrap()["record_bodies"].as_bool()
        };
        assert_eq!(rb("", true), Some(true));
        assert_eq!(rb("", false), Some(false));
        assert_eq!(rb("record_bodies = false", true), Some(false));
        assert_eq!(rb("record_bodies = true", false), Some(true));
        assert!(gateway_config(&spec(""), true).unwrap().is_none(), "no gateway, no config");
    }

    #[test]
    fn load_averages_parse_on_linux_and_macos() {
        assert_eq!(parse_load1("0.52 0.58 0.59 1/389 12345\n"), Some(0.52));
        assert_eq!(parse_load1("{ 1.92 2.10 2.31 }\n"), Some(1.92));
        assert_eq!(parse_load1(""), None);
    }

    #[test]
    fn concurrent_runs_are_the_unsealed_others() {
        let d = std::env::temp_dir().join(format!("osr-conc-{}", std::process::id()));
        for r in ["me", "live", "sealed", ".hidden"] {
            std::fs::create_dir_all(d.join(r)).unwrap();
        }
        std::fs::write(d.join("sealed").join(files::MANIFEST), "{}").unwrap();
        std::fs::write(d.join("a-file"), "").unwrap();
        assert_eq!(concurrent_runs(&d, "me"), ["live"]);
        write_atomic(&d.join("me").join("plan.json"), &json!({"x": 1}));
        let names: Vec<String> = std::fs::read_dir(d.join("me"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, ["plan.json"]);
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// A session over a scratch run directory, with no host process and no sandbox.
    fn session(tag: &str) -> (PathBuf, Session) {
        let d = std::env::temp_dir().join(format!("osr-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("run")).unwrap();
        std::fs::create_dir_all(d.join("private")).unwrap();
        // the record helpers refuse a symlinked parent (macOS's temp directory is one)
        let d = d.canonicalize().unwrap();
        let dirs = Dirs { run: d.join("run"), private: d.join("private") };
        let s = spec("");
        let st =
            Session::new(&dirs, &s, &plan(&s).unwrap(), "01K7P8Q4F3ZV8X2J9NBW6T5RCD".into(), None)
                .unwrap();
        (d, st)
    }

    #[test]
    fn prototype_log_export_requires_final_episode_and_exact_counts() {
        let (dir, _st) = session("prototype-logs");
        let logs = dir.join("logs");
        std::fs::create_dir_all(logs.join("1")).unwrap();
        std::fs::write(logs.join("1/stdout"), b"abc").unwrap();
        std::fs::write(logs.join("1/stderr"), b"").unwrap();
        let mut episodes = BTreeMap::from([(1, (3, 0))]);
        verify_prototype_logs(&logs, &episodes).unwrap();
        episodes.insert(2, (0, 0));
        assert!(verify_prototype_logs(&logs, &episodes)
            .unwrap_err()
            .to_string()
            .contains("missing completed"));
        episodes.remove(&2);
        episodes.insert(1, (4, 0));
        assert!(verify_prototype_logs(&logs, &episodes)
            .unwrap_err()
            .to_string()
            .contains("output count"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    struct AllocationFixture {
        entered: tokio::sync::Notify,
        release: tokio::sync::Notify,
        calls: std::sync::atomic::AtomicUsize,
        stops: Arc<std::sync::atomic::AtomicUsize>,
    }

    struct AllocationTestDir(PathBuf);
    impl Drop for AllocationTestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    impl AllocationFixture {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                entered: tokio::sync::Notify::new(),
                release: tokio::sync::Notify::new(),
                calls: std::sync::atomic::AtomicUsize::new(0),
                stops: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            })
        }
    }

    impl Provider for AllocationFixture {
        fn kind(&self) -> &'static str {
            "allocation-test"
        }
        fn prepare<'a>(
            &'a self,
            _: &'a ImageSpec,
        ) -> openswarm_sandbox::BoxFut<'a, Result<PreparedImage>> {
            Box::pin(async { bail!("fixture does not prepare images") })
        }
        fn start<'a>(
            &'a self,
            a: &'a AgentSandbox,
        ) -> openswarm_sandbox::BoxFut<'a, Result<Box<dyn Sandbox>>> {
            Box::pin(async move {
                self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if a.agent == "panic" {
                    panic!("allocator fixture panic");
                }
                if a.agent == "late" {
                    self.entered.notify_one();
                    self.release.notified().await;
                }
                let (tx, rx) = mpsc::channel(1);
                Ok(Box::new(AllocationSandbox {
                    tx: Some(tx),
                    rx: Some(rx),
                    stops: self.stops.clone(),
                }) as Box<dyn Sandbox>)
            })
        }
    }

    struct AllocationSandbox {
        tx: Option<mpsc::Sender<Result<Fact>>>,
        rx: Option<mpsc::Receiver<Result<Fact>>>,
        stops: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl Sandbox for AllocationSandbox {
        fn id(&self) -> &str {
            "allocation-test"
        }
        fn facts(
            &mut self,
        ) -> openswarm_sandbox::BoxFut<'_, Result<openswarm_sandbox::FactStream>> {
            Box::pin(async {
                Ok(openswarm_sandbox::FactStream::from_receiver(
                    self.rx.take().context("facts already taken")?,
                ))
            })
        }
        fn stop(&mut self, _: Duration) -> openswarm_sandbox::BoxFut<'_, Result<StopProof>> {
            Box::pin(async {
                self.tx.take();
                self.stops.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(StopProof {
                    provider: "allocation-test",
                    sandbox: self.id().into(),
                    checks: vec!["stopped".into()],
                })
            })
        }
    }

    fn allocation_request(agent: &str) -> AgentSandbox {
        AgentSandbox {
            run: "allocation-test".into(),
            agent: agent.into(),
            edge: EdgeAddr::Unix("/unused".into()),
            facts: "/unused".into(),
            cpus: 1,
            memory_mib: 512,
            settings: BTreeMap::new(),
            image: PreparedImage {
                reference: "test".into(),
                digest: "test".into(),
                digest_of: "test",
                index_digest: None,
                runtime: "test".into(),
            },
        }
    }

    fn allocation_options(root: &Path) -> Opts {
        Opts {
            rid: None,
            spec: root.join("unused"),
            runs: root.into(),
            ready_timeout: Duration::ZERO,
            endgame_timeout: Duration::ZERO,
            image: None,
            deployment: None,
            evidence: root.join("unused-evidence"),
            no_archive: false,
        }
    }

    #[tokio::test]
    async fn allocator_panic_cannot_hide_behind_an_open_facts_reader() {
        let (dir, mut st) = session("allocation-panic");
        let _cleanup = AllocationTestDir(dir.clone());
        let (tx, rx) = mpsc::channel(16);
        st.rx = Some(rx);
        st.facts_tx = Some(tx);
        let provider = AllocationFixture::new();
        let gate = Arc::new(Semaphore::new(2));
        st.start_agent(provider.clone(), allocation_request("open"), "open".into(), gate.clone());
        st.start_agent(provider.clone(), allocation_request("panic"), "panic".into(), gate);
        tokio::time::timeout(Duration::from_secs(2), async {
            while !st.start_tasks.is_empty() {
                st.pump(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("panic must resolve despite another reader holding the facts channel open");
        assert!(st.agents["open"].started);
        assert!(st.agents["panic"]
            .start_failed
            .as_ref()
            .unwrap()
            .contains("cleanup is unverified"));
        assert!(st.rx.is_some());
        assert_eq!(st.facts_tasks.len(), 1);
        let mut outcome = Outcome::default();
        tokio::time::timeout(
            Duration::from_secs(2),
            st.endgame(&allocation_options(&dir), &mut outcome),
        )
        .await
        .unwrap();
        assert!(outcome.failure.as_ref().unwrap().contains("cleanup is unverified"));
        assert_eq!(provider.stops.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(st.start_tasks.is_empty() && st.facts_tasks.is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn allocation_cancellation_skips_queued_and_stops_late_success() {
        let (dir, mut st) = session("allocation-cancel");
        let _cleanup = AllocationTestDir(dir.clone());
        let (tx, rx) = mpsc::channel(16);
        st.rx = Some(rx);
        st.facts_tx = Some(tx);
        let provider = AllocationFixture::new();
        let gate = Arc::new(Semaphore::new(1));
        st.start_agent(provider.clone(), allocation_request("late"), "late".into(), gate.clone());
        tokio::time::timeout(Duration::from_secs(2), provider.entered.notified()).await.unwrap();
        st.start_agent(provider.clone(), allocation_request("queued"), "queued".into(), gate);
        let mut cancelled = st.start_cancel.subscribe();
        let release = provider.clone();
        let releaser = tokio::spawn(async move {
            cancelled.wait_for(|stop| *stop).await.unwrap();
            release.release.notify_one();
        });
        let mut outcome = Outcome::default();
        tokio::time::timeout(
            Duration::from_secs(2),
            st.endgame(&allocation_options(&dir), &mut outcome),
        )
        .await
        .unwrap();
        releaser.await.unwrap();
        assert_eq!(
            provider.calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "queued request never reaches the provider"
        );
        assert_eq!(
            provider.stops.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "late allocation is stopped exactly once"
        );
        assert!(st.agents["late"].started && st.agents["late"].stopped);
        assert!(st.agents["queued"]
            .start_failed
            .as_ref()
            .unwrap()
            .contains("cancelled before allocation"));
        assert!(st.start_tasks.is_empty() && st.facts_tasks.is_empty());
        assert!(st.sandboxes.is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn jsonl(path: &Path) -> Vec<Value> {
        std::fs::read_to_string(path)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    #[test]
    fn an_apple_guest_ready_without_its_required_set_never_opens() {
        let (d, mut st) = session("required");
        st.kind = "apple".into();
        let fact = |agent: &str, fact| Msg::Fact {
            agent: agent.into(),
            fact,
            clock: GuestClock::default(),
            since_start: 7,
        };
        let probe = |name: &str, detail: &str| Fact::Probe {
            name: name.into(),
            ok: true,
            detail: detail.into(),
        };
        // agent-1 reports the whole set; agent-2 leaves one out; agent-3 calls one skipped
        for n in GuestKind::Agent.required() {
            st.take(fact("agent-1", probe(n, "held")));
            if n != "root/yama" {
                st.take(fact("agent-2", probe(n, "held")));
            }
            let detail = if n == "agent/no-userns" { "skipped: said so" } else { "held" };
            st.take(fact("agent-3", probe(n, detail)));
        }
        st.take(fact("agent-1", Fact::Ready));
        assert_eq!(st.preflight_failure(), None);
        st.take(fact("agent-2", Fact::Ready));
        assert_eq!(
            st.preflight_failure().as_deref(),
            Some("agent-2: required probes not passed: 1 missing (root/yama)")
        );
        assert_eq!(st.agents["agent-2"].required_probes.as_ref().unwrap().missing, ["root/yama"]);
        st.take(fact("agent-3", Fact::Ready));
        assert_eq!(
            st.agents["agent-3"].required_probes.as_ref().unwrap().skipped,
            ["agent/no-userns"]
        );
        // the terminal's count says what is missing: agent-4 reported nothing
        // `run` publishes the operator's spec text as spec.toml before the session starts
        // (`Session::new` writes none): do the same with a spec that validates as `apple`
        let spec_path = d.join("run").join(files::SPEC);
        assert!(!spec_path.exists());
        let text = "name = \"t\"\n[world]\nname = \"market\"\nseed = 3\n[agents]\ncount = 4\n\
                    client = \"scripted\"\n[sandbox]\nkind = \"apple\"\n";
        assert_eq!(SwarmSpec::from_toml(text).unwrap().sandbox.kind, "apple");
        publish::publish(&spec_path, text.as_bytes()).unwrap();
        let counts = probe_counts(&d.join("run"));
        assert!(counts.ends_with(", 1 skipped (1 said so), 0 failed, 27 missing"), "{counts}");
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_process_guest_owes_no_probe_set() {
        let (d, mut st) = session("no-required");
        st.take(Msg::Fact {
            agent: "agent-1".into(),
            fact: Fact::Ready,
            clock: GuestClock::default(),
            since_start: 7,
        });
        assert_eq!(st.preflight_failure(), None);
        assert!(st.agents["agent-1"].required_probes.is_none());
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn every_timings_line_has_the_host_clock() {
        let (d, mut st) = session("timings");
        let fact = |fact| Msg::Fact {
            agent: "agent-1".into(),
            fact,
            clock: GuestClock::default(),
            since_start: 7,
        };
        st.take(fact(Fact::Timing { phase: "boot".into(), ms: 40 }));
        st.take(fact(Fact::Ready));
        let t = jsonl(&d.join("run").join(files::TIMINGS));
        assert_eq!(t.len(), 2);
        for l in &t {
            assert!(l["atMs"].as_i64().unwrap() > 1_700_000_000_000, "{l}");
        }
        // the existing fields keep their order, the host clock comes last
        let keys: Vec<&String> = t[0].as_object().unwrap().keys().collect();
        assert_eq!(keys, ["agent", "source", "phase", "ms", "atMs"]);
        assert_eq!(
            (t[1]["source"].as_str(), t[1]["phase"].as_str()),
            (Some("host"), Some("ready"))
        );
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// A started sandbox that only reports its start steps.
    struct Stepped(Vec<StartStep>);

    impl Sandbox for Stepped {
        fn id(&self) -> &str {
            "stepped"
        }
        fn start_steps(&self) -> &[StartStep] {
            &self.0
        }
        fn facts(
            &mut self,
        ) -> openswarm_sandbox::BoxFut<'_, Result<openswarm_sandbox::FactStream>> {
            Box::pin(async { bail!("no facts") })
        }
        fn stop(&mut self, _grace: Duration) -> openswarm_sandbox::BoxFut<'_, Result<StopProof>> {
            Box::pin(async { bail!("not started") })
        }
    }

    #[test]
    fn start_sub_phases_precede_start_and_sum_to_it() {
        let t0 = Instant::now();
        let at = |us: u64| t0 + Duration::from_micros(us);
        let steps = vec![
            StartStep { phase: "start.run", end: at(4_200_400) },
            StartStep { phase: "start.verify", end: at(4_310_900) },
        ];
        let end = at(4_311_500);
        let ms = (end - t0).as_millis() as u64;
        let phases = start_phases(t0, &steps, end);
        let got: Vec<(&str, u64)> = phases.iter().map(|p| (p.phase, p.ms)).collect();
        assert_eq!(got, [("start.run", 4200), ("start.verify", 110), ("start.facts", 1)]);
        // a provider without steps (docker, process) gets no sub-phases, not a lone start.facts
        assert!(start_phases(t0, &[], end).is_empty());
        // a step stamped outside the start (a provider bug) is clamped, never negative
        let odd = start_phases(t0, &[StartStep { phase: "start.run", end: at(9_000_000) }], end);
        assert_eq!(odd.iter().map(|p| p.ms).collect::<Vec<_>>(), [ms, 0]);

        let (d, mut st) = session("start-phases");
        st.take(Msg::Started {
            agent: "agent-1".into(),
            sandbox: Box::new(Stepped(steps)),
            ms,
            phases,
        });
        let fact = |fact, since_start| Msg::Fact {
            agent: "agent-1".into(),
            fact,
            clock: GuestClock::default(),
            since_start,
        };
        st.take(fact(Fact::Timing { phase: "boot".into(), ms: 40 }, ms + 89));
        st.take(fact(Fact::Ready, ms + 400));
        let t = jsonl(&d.join("run").join(files::TIMINGS));
        let shape: Vec<(&str, &str)> = t
            .iter()
            .map(|l| (l["source"].as_str().unwrap(), l["phase"].as_str().unwrap()))
            .collect();
        assert_eq!(
            shape,
            [
                ("host", "start.run"),
                ("host", "start.verify"),
                ("host", "start.facts"),
                ("host", "start"),
                ("host", "facts.first"),
                ("guest", "boot"),
                ("host", "ready"),
            ]
        );
        for l in &t[..4] {
            let keys: Vec<&String> = l.as_object().unwrap().keys().collect();
            assert_eq!(keys, ["agent", "source", "phase", "ms", "atMs"], "{l}");
        }
        let sum: u64 = t[..3].iter().map(|l| l["ms"].as_u64().unwrap()).sum();
        assert_eq!(sum, t[3]["ms"].as_u64().unwrap());
        // each sub-phase ends where the next begins, the last where `start` ends
        let ats: Vec<i64> = t[..4].iter().map(|l| l["atMs"].as_i64().unwrap()).collect();
        assert_eq!(ats[3] - ats[0], 111);
        assert_eq!(ats[3] - ats[1], 1);
        assert_eq!(ats[2], ats[3]);
        // the first fact, once: ms after the start ended
        assert_eq!(t[4]["ms"], 89);
        assert_eq!(t.iter().filter(|l| l["phase"] == "facts.first").count(), 1);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn the_runs_own_phases_are_host_timings_without_an_agent() {
        let (d, mut st) = session("phases");
        let run = d.join("run");
        let agents: Vec<String> = st.agents.keys().cloned().collect();
        assert!(agents.len() > 1);
        for a in &agents {
            st.agents.get_mut(a).unwrap().started = true;
            st.take(Msg::Fact {
                agent: a.clone(),
                fact: Fact::Ready,
                clock: GuestClock::default(),
                since_start: 1,
            });
        }
        st.opened = true;
        st.time_open();
        // the close is decided; one agent done is not every agent done
        st.close_at = Some(Instant::now());
        let done = |a: &String| Msg::Fact {
            agent: a.clone(),
            fact: Fact::Done { why: "runner exited 0".into() },
            clock: GuestClock::default(),
            since_start: 2,
        };
        st.take(done(&agents[0]));
        let phases = |run: &Path| -> Vec<Value> {
            jsonl(&run.join(files::TIMINGS))
                .into_iter()
                .filter(|l| l.get("agent").is_none())
                .collect()
        };
        assert_eq!(phases(&run).len(), 1, "open only");
        // the rest: one done, the others stopped by the endgame
        st.take(done(&agents[1]));
        for a in &agents[2..] {
            st.agents.get_mut(a).unwrap().stopped = true;
        }
        st.time_close();
        st.time_close();
        st.time_phase("replay", 12);
        // the record's size: the regular files the seal digests, never the manifest or live/
        std::fs::create_dir_all(run.join("logs")).unwrap();
        std::fs::write(run.join("logs").join("world.log"), b"12345").unwrap();
        std::fs::create_dir_all(run.join("live")).unwrap();
        std::fs::write(run.join("live").join("stream.jsonl"), [b'x'; 100]).unwrap();
        std::fs::write(run.join("manifest.json"), b"{}\n").unwrap();
        std::os::unix::fs::symlink("/etc/hosts", run.join("planted")).unwrap();
        let mut want = (5u64, 1u64);
        for e in std::fs::read_dir(&run).unwrap() {
            let e = e.unwrap();
            let m = std::fs::symlink_metadata(e.path()).unwrap();
            if m.is_file() && e.file_name() != "manifest.json" {
                want.0 += m.len();
                want.1 += 1;
            }
        }
        st.time_record();
        let t = phases(&run);
        let shape: Vec<(Option<&str>, Option<&str>)> =
            t.iter().map(|l| (l["source"].as_str(), l["phase"].as_str())).collect();
        assert_eq!(
            shape,
            [
                (Some("host"), Some("open")),
                (Some("host"), Some("close")),
                (Some("host"), Some("replay")),
                (Some("host"), Some("record"))
            ]
        );
        for l in &t[..3] {
            let keys: Vec<&String> = l.as_object().unwrap().keys().collect();
            assert_eq!(keys, ["source", "phase", "ms", "atMs"], "{l}");
            assert!(l["atMs"].as_i64().unwrap() > 1_700_000_000_000);
        }
        assert_eq!(t[2]["ms"], 12);
        let keys: Vec<&String> = t[3].as_object().unwrap().keys().collect();
        assert_eq!(keys, ["source", "phase", "atMs", "bytes", "files"]);
        assert_eq!((t[3]["bytes"].as_u64(), t[3]["files"].as_u64()), (Some(want.0), Some(want.1)));
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_failed_last_timings_write_fails_the_run_before_the_seal() {
        let (d, mut st) = session("lastwrite");
        let mut outcome = Outcome::default();
        st.close_records(Instant::now(), &mut outcome);
        assert!(outcome.failure.is_none(), "{outcome:?}");
        // the timings writer now refuses every write (a read-only descriptor)
        st.rec.timings = std::fs::File::open(d.join("run").join(files::TIMINGS)).unwrap();
        st.close_records(Instant::now(), &mut outcome);
        assert_eq!(outcome.phase, "record");
        let why = outcome.failure.as_deref().unwrap();
        assert!(why.starts_with("timings.jsonl: write"), "{why}");
        assert!(st.rec.error.is_none(), "taken, so the run sees it");
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[tokio::test]
    async fn services_log_up_and_one_end_per_process() {
        let (d, mut st) = session("services");
        let logs = d.join("run").join("logs");
        std::fs::create_dir_all(&logs).unwrap();
        let sh = Path::new("/bin/sh");
        let mut ok = HostProc::spawn("world", sh, &["-c".into(), "exit 0".into()], &logs).unwrap();
        st.services.up(&ok);
        let mut bad = HostProc::spawn("edge", sh, &["-c".into(), "exit 3".into()], &logs).unwrap();
        let _ = ok.child.wait().await;
        let _ = bad.child.wait().await;
        for _ in 0..3 {
            ok.log_end(&mut st.services, false);
            bad.log_end(&mut st.services, false);
        }
        let mut never =
            HostProc::spawn("gateway", sh, &["-c".into(), "exit 1".into()], &logs).unwrap();
        let _ = never.child.wait().await;
        never.log_failed(&mut st.services);
        never.log_end(&mut st.services, true);
        let missing = Path::new("/nonexistent/openswarm");
        assert!(HostProc::spawn_logged("gateway", missing, &[], &d, &mut st.services).is_err());
        let v = jsonl(&d.join("run").join(SERVICES));
        let got: Vec<(&str, &str, Option<i64>)> = v
            .iter()
            .map(|l| (l["svc"].as_str().unwrap(), l["state"].as_str().unwrap(), l["code"].as_i64()))
            .collect();
        assert_eq!(
            got,
            [
                ("world", "up", None),
                ("world", "exited", Some(0)),
                ("edge", "failed", Some(3)),
                ("gateway", "failed", Some(1)),
                ("gateway", "failed", None),
            ]
        );
        assert!(v[0]["pid"].as_u64().is_some() && v[1].get("pid").is_none());
        assert!(v.iter().all(|l| l["atMs"].as_i64().is_some()));
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_fact_without_guest_clocks_is_kept_and_flagged_once() {
        let (d, mut st) = session("clock");
        for a in ["agent-1", "agent-1", "agent-2"] {
            st.take(Msg::Fact {
                agent: a.into(),
                fact: Fact::Log { line: "hi".into() },
                clock: GuestClock::default(),
                since_start: 1,
            });
        }
        // a version header (no clocks) then a clocked fact: no probe
        st.take(Msg::Fact {
            agent: "agent-3".into(),
            fact: Fact::Facts { v: 2 },
            clock: GuestClock::default(),
            since_start: 1,
        });
        // a clocked fact: both clocks survive as written, after the host's keys, and no probe
        st.take(Msg::Fact {
            agent: "agent-3".into(),
            fact: Fact::Ready,
            clock: GuestClock { up: Some(1234), guest_t: Some(1_760_400_000_123) },
            since_start: 1,
        });
        let f = jsonl(&d.join("run").join(files::FACTS));
        let kinds: Vec<(&str, &str)> =
            f.iter().map(|l| (l["k"].as_str().unwrap(), l["agent"].as_str().unwrap())).collect();
        assert_eq!(
            kinds,
            [
                ("log", "agent-1"),
                ("probe", "agent-1"),
                ("log", "agent-1"),
                ("log", "agent-2"),
                ("probe", "agent-2"),
                ("facts", "agent-3"),
                ("ready", "agent-3"),
            ]
        );
        assert_eq!(
            (f[1]["name"].as_str(), f[1]["ok"].as_bool(), f[1]["detail"].as_str()),
            (Some("clock"), Some(false), Some("fact without up/guestT"))
        );
        // the host's probe says so; a guest's strict line cannot carry `origin`
        assert_eq!(f[1]["origin"], "host");
        assert!(f[0].get("origin").is_none());
        let keys: Vec<&String> = f[6].as_object().unwrap().keys().collect();
        assert_eq!(keys, ["k", "agent", "atMs", "up", "guestT"]);
        assert_eq!(
            (f[6]["up"].as_u64(), f[6]["guestT"].as_u64()),
            (Some(1234), Some(1_760_400_000_123))
        );
        // the existing fact lines are unchanged: the fact, then agent and atMs
        let keys: Vec<&String> = f[0].as_object().unwrap().keys().collect();
        assert_eq!(keys, ["k", "line", "agent", "atMs"]);
        // never a probe failure: the world may still open
        assert!(st.preflight_failure().is_none());
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_refused_guest_line_is_a_host_facts_probe_once() {
        let (d, mut st) = session("refused");
        let bad = format!(
            "facts socket /x/facts.sock: bad fact line {:?} after 3 facts: unknown field \"hello\"",
            "é".repeat(200)
        );
        for why in [Some(bad.clone()), Some(bad.clone())] {
            st.take(Msg::FactsEnded { agent: "agent-1".into(), why });
        }
        // other ends: the host line only
        st.take(Msg::FactsEnded {
            agent: "agent-2".into(),
            why: Some("facts socket /x: closed after 2 facts without survivors".into()),
        });
        st.take(Msg::FactsEnded { agent: "agent-3".into(), why: None });
        assert!(refused_line("facts socket /x: a line over 65536 bytes after 2 facts"));
        assert!(refused_line("facts: a line over 65536 bytes"));
        assert!(!refused_line("facts socket /x: closed after 2 facts without survivors"));
        let f = jsonl(&d.join("run").join(files::FACTS));
        let kinds: Vec<(&str, &str)> =
            f.iter().map(|l| (l["k"].as_str().unwrap(), l["agent"].as_str().unwrap())).collect();
        assert_eq!(
            kinds,
            [("host", "agent-1"), ("probe", "agent-1"), ("host", "agent-1"), ("host", "agent-2")]
        );
        // the existing host line is unchanged
        assert_eq!(f[0]["line"].as_str().unwrap(), format!("facts: {bad}"));
        let keys: Vec<&String> = f[0].as_object().unwrap().keys().collect();
        assert_eq!(keys, ["agent", "atMs", "k", "line"]);
        let p = &f[1];
        assert_eq!(
            (p["name"].as_str(), p["ok"].as_bool(), p["origin"].as_str()),
            (Some("facts"), Some(false), Some("host"))
        );
        let detail = p["detail"].as_str().unwrap();
        assert!(detail.len() <= 256 && bad.starts_with(detail), "{detail}");
        assert!(p["atMs"].as_i64().is_some());
        // never a probe failure
        assert!(st.agents.values().all(|a| a.probe_failed.is_none()));
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn an_agent_whose_client_never_ran_fails_the_run() {
        let state = |ready, done: Option<&str>, facts_ended| AgentState {
            ready,
            done: done.map(String::from),
            facts_ended,
            ..AgentState::default()
        };
        let mut a: BTreeMap<String, AgentState> = BTreeMap::new();
        a.insert("agent-1".into(), state(true, Some("runner exited 0"), true));
        // never ready: preflight's to report, not this check's
        a.insert("agent-2".into(), state(false, Some("probe failed: x"), true));
        // ready, facts still open, no done yet: nothing to say
        a.insert("agent-3".into(), state(true, None, false));
        assert_eq!(agent_failure(&a), None);
        a.insert("agent-4".into(), state(true, Some("runner exited 2: client not found"), true));
        assert_eq!(
            agent_failure(&a).as_deref(),
            Some("agent-4: runner exited 2: client not found")
        );
        a.insert("agent-4".into(), state(true, None, true));
        assert_eq!(agent_failure(&a).as_deref(), Some("agent-4: its facts ended without done"));
        // stopped by the endgame mid-run (a model call at the close): a warning, not a failure
        a.remove("agent-4");
        a.insert("agent-5".into(), state(true, None, false));
        a.insert("agent-6".into(), state(true, None, false));
        let started: Vec<String> = a.keys().cloned().collect();
        mark_endgame_stopped(&mut a, &started);
        // agent-1 had said done, agent-2 had ended its facts: neither is the endgame's
        let marked: Vec<&String> =
            a.iter().filter(|(_, s)| s.stopped_by_endgame).map(|(k, _)| k).collect();
        assert_eq!(marked, ["agent-3", "agent-5", "agent-6"]);
        // what the stop makes them say afterwards
        a.get_mut("agent-5").unwrap().done = Some("runner killed by signal 15".into());
        a.get_mut("agent-5").unwrap().facts_ended = true;
        a.get_mut("agent-6").unwrap().facts_ended = true;
        a.remove("agent-3");
        assert_eq!(agent_failure(&a), None);
        assert_eq!(
            endgame_stopped(&a),
            ["agent-5 (runner killed by signal 15)", "agent-6 (no done)"]
        );
    }

    #[tokio::test]
    async fn a_service_killed_after_its_grace_ends_failed() {
        let (d, mut st) = session("killed");
        let logs = d.join("run").join("logs");
        std::fs::create_dir_all(&logs).unwrap();
        let sh = Path::new("/bin/sh");
        // Replace the shell so the TERM-ignoring fixture is the child owned and reaped by HostProc.
        // A separate `sleep` child would survive killing the shell until its own deadline.
        let mut p = HostProc::spawn(
            "edge",
            sh,
            &["-c".into(), "trap '' TERM; exec sleep 30".into()],
            &logs,
        )
        .unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        let r = p.stop(Duration::from_millis(300)).await;
        assert_eq!(r, "edge: killed after 0 s");
        p.log_end(&mut st.services, true);
        let v = jsonl(&d.join("run").join(SERVICES));
        assert_eq!((v[0]["svc"].as_str(), v[0]["state"].as_str()), (Some("edge"), Some("failed")));
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn dev_guests_get_every_limit_swarm_init_requires() {
        // examples/nanocodex-4.toml's shape: 2 cpus, 1024 MiB, 4 episodes
        let s = SwarmSpec::from_toml(
            "name = \"t\"\n[world]\nname = \"commons\"\n[agents]\ncount = 4\nclient = \"scripted\"\nepisodes = 4\n\
             [sandbox]\nkind = \"apple\"\ncpus = 2\nmemory_mib = 1024\n",
        )
        .unwrap();
        let l = guest_limits(&s).unwrap();
        let got: Vec<(&str, &str)> = l.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        assert_eq!(
            got,
            [
                ("cpu_quota", "200000 100000"),
                ("mem_mib", "395"),
                ("pids", "256"),
                ("tmp_mib", "98"),
                ("work_mib", "297"),
            ]
        );
        // swarm-init's budget: mem + work + tmp + runner + episodes x (prompt + 2 x output) +
        // headroom fits the guest's MemTotal, not just its configured RAM
        let n = |k: &str| l[k].parse::<u64>().unwrap();
        let need = n("mem_mib") +
            n("work_mib") +
            n("tmp_mib") +
            16 +
            (4u64 * (32 + 2 * 1024)).div_ceil(1024) +
            128;
        // a 1024 MiB Linux VM reports a MemTotal of about 980-1000 MiB
        assert!(need <= 960, "{need}");
        // limits.pids wins; a guest too small is refused with the reason
        let s2 = spec("[limits]\npids = 64");
        assert_eq!(guest_limits(&s2).unwrap()["pids"], "64");
        let tiny = SwarmSpec::from_toml(
            "name = \"t\"\n[world]\nname = \"commons\"\n[agents]\ncount = 1\nclient = \"scripted\"\n\
             [sandbox]\nkind = \"apple\"\nmemory_mib = 128\n",
        )
        .unwrap();
        assert!(guest_limits(&tiny)
            .unwrap_err()
            .to_string()
            .starts_with("sandbox.memory_mib = 128 leaves"));
    }

    #[test]
    fn key_files_are_private() {
        let dir = std::env::temp_dir().join(format!("osr-key-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let k = dir.join("k");
        std::fs::write(&k, "sk-x").unwrap();
        std::fs::set_permissions(&k, std::fs::Permissions::from_mode(0o644)).unwrap();
        let e = check_key_file(&k).unwrap_err().to_string();
        assert!(
            e.ends_with(&format!("is readable by group or others: chmod 600 {}", k.display())),
            "{e}"
        );
        std::fs::set_permissions(&k, std::fs::Permissions::from_mode(0o600)).unwrap();
        check_key_file(&k).unwrap();
        assert!(check_key_file(&dir.join("none")).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
