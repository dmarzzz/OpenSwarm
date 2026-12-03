//! Settings for one guest, from the kernel command line (`openswarm.<key>=<value>`,
//! percent-encoded) and the environment (`OPENSWARM_<KEY>=<value>`, raw). The environment wins.
//! Every value is checked here; nothing a guest process could have written is read (the command
//! line is the host's, the environment is our parent's). The limits are the recipe's
//! (`docs/RUST_GUEST.md` §3): required, finite, and summed against the guest's memory before any
//! episode runs.

use std::collections::BTreeMap;

use openswarm_proto::guest_memory::{MemoryBudget, DEFAULT_HEADROOM_MIB, DEFAULT_OUTPUT_CAP_KIB};
pub use openswarm_proto::guest_memory::{MIN_HEADROOM_MIB, PROMPT_KIB, RUNNER_MIB};

/// Where the edge is, as seen from inside the guest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Transport {
    /// Firecracker: dial CID 2 (the host) on [`openswarm_proto::VSOCK_EDGE_PORT`].
    Vsock,
    /// `apple` (`/var/host-services/ssh-auth.sock`) or `docker` (a bind-mounted path).
    Unix(String),
}

/// Where root serves facts to the host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FactsAt {
    /// Firecracker: listen on [`openswarm_proto::VSOCK_FACTS_PORT`].
    Vsock,
    /// A unix socket path; its directory must be root's and 0700.
    Unix(String),
}

/// `cpu.max` of an episode cgroup: `<quota> <period>` in microseconds, both finite.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CpuQuota {
    pub quota_us: u64,
    pub period_us: u64,
}

impl CpuQuota {
    /// What the cgroup file wants.
    pub fn as_cgroup(&self) -> String {
        format!("{} {}", self.quota_us, self.period_us)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Settings {
    /// The agent id as the host names it (`local/agent-1` or `agent-1`).
    pub agent: String,
    pub transport: Transport,
    /// The transport was given explicitly as `unix:<path>` (the `apple`/`docker` development
    /// runtimes set it). Only then may root-only hardening be refused by the runtime; an unset
    /// transport falls back to unix for the edge but stays strict.
    pub dev_runtime: bool,
    /// Explicit provider-owned Docker profile. Uses container-wide limits and UID-cohort
    /// cleanup; it never produces the native per-episode cgroup proof.
    pub docker_prototype: bool,
    pub facts: FactsAt,
    /// `scripted | nanocodex | command`
    pub client: String,
    /// For `scripted`: the policy (`greedy`, `random`, `hostile`, …; `hostile` runs the `hostile`
    /// launch).
    pub policy: String,
    pub model: Option<String>,
    pub thinking: String,
    pub episodes: u32,
    pub episode_timeout_s: u64,
    /// For `command`: the template as a JSON array of strings (filled by init, never by the
    /// runner).
    pub command: Option<Vec<String>>,
    /// For `command`: the launch-manifest row whose executable the template runs.
    pub command_row: Option<String>,
    /// `pids.max` of an episode cgroup (also `RLIMIT_NPROC` of uid agent).
    pub pids: u64,
    pub nofile: u64,
    pub fsize_mib: u64,
    /// `memory.max` of an episode cgroup, MiB.
    pub mem_mib: u64,
    pub cpu_quota: CpuQuota,
    /// Size of the `/work` tmpfs.
    pub work_mib: u64,
    /// Size of the `/tmp` tmpfs (uid agent's own).
    pub tmp_mib: u64,
    /// What init, the runner, the forwarder and the page cache may use on top of everything sized.
    pub headroom_mib: u64,
    /// Between `SIGTERM` and `cgroup.kill` at an episode's deadline.
    pub grace_s: u64,
    /// Per stream, per episode, what init keeps of the client's output.
    pub output_cap_kib: u64,
    /// The facts buffer: events and KiB, one declared budget with a reserved tail.
    pub facts_budget_events: u64,
    pub facts_budget_kib: u64,
    /// How long to wait at the end for the host to read the last facts.
    pub linger_s: u64,
    /// Test only (`docs/RUST_GUEST.md` §6.5): init kills the runner this long after it started.
    /// The production recipe schema refuses the key; a guest honours it only to prove its own
    /// runner-death path.
    pub test_kill_runner_s: Option<u64>,
    pub role: Role,
    /// World roles (`src/docs/RUST_WORLD_GUESTS.md` §3e/3f): exactly one of a registered built-in
    /// world name (`world`, no bundle drive) or the registered canonical digest of a custom
    /// bundle's `bundle.json` (`bundle_sha256`, with its `entry`); the pinned interpreter's
    /// and SDK's sha256, which root's `Fact::World` must match.
    pub world: Option<String>,
    pub bundle_sha256: Option<String>,
    /// The registered raw world drive's sha256 (`src/docs/WORLD_DRIVES.md`): checked over the
    /// whole device before anything decodes it. Required with `bundle_sha256`.
    pub drive_sha256: Option<String>,
    pub entry: Option<String>,
    pub bundle_mib: u64,
    pub python_sha256: Option<String>,
    pub sdk_sha256: Option<String>,
    /// `openswarm.template=1`: boot to `template-wait` with no identity (`agent` is empty until a
    /// `RestoreBind` names it).
    pub template: bool,
    /// The template guest's bind deadline, counted from entry into `template-wait`.
    pub bind_wait_s: u64,
    pub bind_retry_ms: u64,
}

const KEYS: &[&str] = &[
    "agent",
    "transport",
    "docker_prototype",
    "facts",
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
    "cpu_quota",
    "work_mib",
    "tmp_mib",
    "headroom_mib",
    "grace_s",
    "output_cap_kib",
    "facts_v",
    "facts_budget_events",
    "facts_budget_kib",
    "linger_s",
    "test_kill_runner_s",
    "role",
    "world",
    "bundle_sha256",
    "drive_sha256",
    "entry",
    "bundle_mib",
    "python_sha256",
    "sdk_sha256",
    "template",
    "bind_wait_s",
    "bind_retry_ms",
];

/// What a `RestoreBind` settings delta may set (`docs/RUST_SNAPSHOTS.md` §2.5): run behaviour
/// only. Identity, transport and every recipe-bound limit are frozen into the template.
pub const BIND_DELTA_KEYS: &[&str] = &[
    "client",
    "policy",
    "model",
    "thinking",
    "episodes",
    "episode_timeout_s",
    "command",
    "command_row",
    "grace_s",
    "output_cap_kib",
    "linger_s",
];

/// What this guest is (`src/docs/RUST_WORLD_GUESTS.md`): an agent guest runs the runner and the
/// control channel; a world guest runs one pinned world program on a relayed stdio and nothing
/// else.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Agent,
    World,
    WorldReplay,
}

impl Role {
    pub fn is_world(self) -> bool {
        self != Role::Agent
    }
}

/// `openswarm.<key>=<value>` pairs from a kernel command line, values percent-decoded. Unknown keys
/// are refused.
pub fn from_cmdline(cmdline: &str) -> Result<BTreeMap<String, String>, String> {
    let mut out = BTreeMap::new();
    for word in cmdline.split_ascii_whitespace() {
        let Some(kv) = word.strip_prefix("openswarm.") else { continue };
        let (k, v) = kv.split_once('=').ok_or_else(|| format!("openswarm.{kv}: no value"))?;
        if !KEYS.contains(&k) {
            return Err(format!("unknown setting openswarm.{k}"));
        }
        out.insert(k.to_string(), percent_decode(v)?);
    }
    Ok(out)
}

/// `OPENSWARM_<KEY>` variables. Unknown `OPENSWARM_*` names are refused, so a typo never silently
/// falls back.
pub fn from_env(
    vars: impl IntoIterator<Item = (String, String)>,
) -> Result<BTreeMap<String, String>, String> {
    let mut out = BTreeMap::new();
    for (name, v) in vars {
        let Some(k) = name.strip_prefix("OPENSWARM_") else { continue };
        let k = k.to_ascii_lowercase();
        if !KEYS.contains(&k.as_str()) {
            return Err(format!("unknown setting {name}"));
        }
        out.insert(k, v);
    }
    Ok(out)
}

pub fn percent_decode(s: &str) -> Result<String, String> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            let hex = s.get(i + 1..i + 3).ok_or("truncated %-escape")?;
            out.push(u8::from_str_radix(hex, 16).map_err(|_| format!("bad %-escape %{hex}"))?);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|_| "a setting is not UTF-8".into())
}

/// An agent id: `[A-Za-z0-9._-]` segments, at most one `/`, 1..=64 bytes. It becomes the hostname
/// and a prompt line.
fn bind_wait_s(m: &BTreeMap<String, String>) -> Result<u64, String> {
    num(m, "bind_wait_s", 60u64, 3600).and_then(|v| {
        if v == 0 {
            Err("bind_wait_s must be at least 1".into())
        } else {
            Ok(v)
        }
    })
}

fn bind_retry_ms(m: &BTreeMap<String, String>) -> Result<u64, String> {
    let wait = bind_wait_s(m)?;
    num(m, "bind_retry_ms", 250u64, wait * 1000).and_then(|v| {
        if v == 0 {
            Err("bind_retry_ms must be at least 1".into())
        } else {
            Ok(v)
        }
    })
}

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

/// A plain identifier: `[A-Za-z0-9_-]`, 1..=32 bytes (policies, manifest row ids).
pub fn plain_name(s: &str) -> bool {
    openswarm_proto::spec::valid_guest_name(s)
}

fn num<T: std::str::FromStr + PartialOrd + Copy>(
    m: &BTreeMap<String, String>,
    k: &str,
    default: T,
    max: T,
) -> Result<T, String> {
    match m.get(k) {
        None => Ok(default),
        Some(v) => {
            let n: T = v.parse().map_err(|_| format!("{k} = {v:?} is not a number"))?;
            if n > max {
                return Err(format!("{k} = {v} is too large"));
            }
            Ok(n)
        }
    }
}

/// A required, finite, non-zero limit: a missing value or `max` refuses (`docs/RUST_GUEST.md` §3).
fn required(m: &BTreeMap<String, String>, k: &str, max: u64) -> Result<u64, String> {
    let v =
        m.get(k).ok_or_else(|| format!("{k} is required (a finite limit; the recipe sets it)"))?;
    if v == "max" {
        return Err(format!("{k} = max: an episode limit must be finite"));
    }
    match num(m, k, 0u64, max)? {
        0 => Err(format!("{k} = 0 would stop every episode (set a finite limit)")),
        n => Ok(n),
    }
}

fn cpu_quota(m: &BTreeMap<String, String>) -> Result<CpuQuota, String> {
    let v = m
        .get("cpu_quota")
        .ok_or("cpu_quota is required (\"<quota_us> <period_us>\", both finite)")?;
    let (q, p) =
        v.split_once(' ').ok_or_else(|| format!("cpu_quota {v:?}: \"<quota_us> <period_us>\""))?;
    let parse =
        |s: &str| s.parse::<u64>().map_err(|_| format!("cpu_quota {v:?}: {s:?} is not a number"));
    let (quota_us, period_us) = (parse(q)?, parse(p)?);
    if !(1_000..=1_000_000).contains(&period_us) || quota_us < 1_000 || quota_us > 64 * period_us {
        return Err(format!("cpu_quota {v:?}: period 1000..=1000000 us, quota 1000..=64 x period"));
    }
    Ok(CpuQuota { quota_us, period_us })
}

impl Settings {
    /// Merge the command line and the environment (the environment wins) and check every value.
    pub fn resolve(
        cmdline: BTreeMap<String, String>,
        env: BTreeMap<String, String>,
    ) -> Result<Settings, String> {
        let mut m = cmdline;
        m.extend(env);
        let docker_prototype = match m.get("docker_prototype").map(String::as_str) {
            None => false,
            Some("1") => true,
            Some(v) => return Err(format!("docker_prototype {v:?}: only 1")),
        };
        let template = match m.get("template").map(String::as_str) {
            None => false,
            Some("1") => true,
            Some(v) => return Err(format!("template {v:?}: only 1")),
        };
        if template && m.contains_key("agent") {
            return Err("a template carries no agent: identity is bound after restore".into());
        }
        let agent = if template {
            String::new()
        } else {
            m.get("agent").cloned().ok_or("no agent id (openswarm.agent / OPENSWARM_AGENT)")?
        };
        if !template && !valid_agent(&agent) {
            return Err(format!(
                "agent id {agent:?} is not [A-Za-z0-9._-] (one optional '/') of 1..=64 bytes"
            ));
        }
        let dev_runtime = m.get("transport").is_some_and(|t| t.starts_with("unix:"));
        let transport = match m.get("transport").map(String::as_str) {
            None => Transport::Unix(openswarm_proto::GUEST_EDGE_SOCK_APPLE.into()),
            Some("vsock") => Transport::Vsock,
            Some(t) => match t.strip_prefix("unix:") {
                Some(p) if p.starts_with('/') && p.len() < 100 => Transport::Unix(p.into()),
                _ => return Err(format!("transport {t:?}: vsock or unix:<absolute path>")),
            },
        };
        let facts = match m.get("facts").map(String::as_str) {
            None if transport == Transport::Vsock => FactsAt::Vsock,
            None => FactsAt::Unix(openswarm_proto::GUEST_FACTS_SOCK.into()),
            Some("vsock") => FactsAt::Vsock,
            Some(t) => match t.strip_prefix("unix:") {
                Some(p)
                    if p.starts_with('/') &&
                        p.len() < 100 &&
                        p.rsplit_once('/').is_some_and(|(d, _)| d.len() > 1) =>
                {
                    FactsAt::Unix(p.into())
                }
                _ => {
                    return Err(format!(
                        "facts {t:?}: vsock or unix:<absolute path in a directory of its own>"
                    ))
                }
            },
        };
        let client = m.get("client").cloned().unwrap_or_else(|| "scripted".into());
        if !["scripted", "nanocodex", "command"].contains(&client.as_str()) {
            return Err(format!("client {client:?}: scripted, nanocodex or command"));
        }
        let policy = m.get("policy").cloned().unwrap_or_else(|| "greedy".into());
        if !plain_name(&policy) {
            return Err(format!("policy {policy:?} is not a plain name"));
        }
        let command = match m.get("command") {
            None => None,
            Some(c) => {
                let v: Vec<String> = serde_json::from_str(c)
                    .map_err(|e| format!("command is not a JSON array of strings: {e}"))?;
                if v.is_empty() {
                    return Err("command template is empty".into());
                }
                Some(v)
            }
        };
        let command_row = m.get("command_row").cloned();
        if let Some(r) = &command_row &&
            !plain_name(r)
        {
            return Err(format!("command_row {r:?} is not a plain name"));
        }
        if client == "command" {
            if command.is_none() {
                return Err("client = command needs a command template".into());
            }
            if command_row.is_none() {
                return Err("client = command needs command_row (the launch-manifest row its template runs)".into());
            }
        }
        let model = m.get("model").cloned();
        if let Some(md) = &model &&
            !openswarm_proto::spec::valid_model_name(md)
        {
            return Err(format!("model {md:?} is not a plain name"));
        }
        let thinking = m.get("thinking").cloned().unwrap_or_else(|| "low".into());
        if !["none", "low", "medium", "high", "xhigh", "max"].contains(&thinking.as_str()) {
            return Err(format!("thinking {thinking:?}: none, low, medium, high, xhigh or max"));
        }
        let facts_v = num(&m, "facts_v", openswarm_proto::FACTS_VERSION, u32::MAX)?;
        if facts_v != openswarm_proto::FACTS_VERSION {
            return Err(format!(
                "facts_v = {facts_v}: this guest speaks v{}",
                openswarm_proto::FACTS_VERSION
            ));
        }
        let headroom_mib = num(&m, "headroom_mib", DEFAULT_HEADROOM_MIB, 1 << 20)?;
        if headroom_mib < MIN_HEADROOM_MIB {
            return Err(format!(
                "headroom_mib = {headroom_mib} is below the minimum {MIN_HEADROOM_MIB}"
            ));
        }
        let facts_budget_events = num(&m, "facts_budget_events", 4096u64, 1 << 20)?;
        let facts_budget_kib = num(&m, "facts_budget_kib", 1024u64, 1 << 20)?;
        if facts_budget_events < 64 || facts_budget_kib < 64 {
            return Err("facts_budget_events and facts_budget_kib must be at least 64".into());
        }
        let role = match m.get("role").map(String::as_str) {
            None | Some("agent") => Role::Agent,
            Some("world") => Role::World,
            Some("world-replay") => Role::WorldReplay,
            Some(r) => return Err(format!("role {r:?}: agent, world or world-replay")),
        };
        let hex64 = |k: &str| -> Result<Option<String>, String> {
            match m.get(k) {
                None => Ok(None),
                Some(v)
                    if v.len() == 64 &&
                        v.bytes().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()) =>
                {
                    Ok(Some(v.clone()))
                }
                Some(_) => Err(format!("{k} is not 64 lowercase hex digits")),
            }
        };
        let bundle_sha256 = hex64("bundle_sha256")?;
        let drive_sha256 = hex64("drive_sha256")?;
        let python_sha256 = hex64("python_sha256")?;
        let sdk_sha256 = hex64("sdk_sha256")?;
        let plain_arg = |k: &str| -> Result<Option<String>, String> {
            match m.get(k) {
                None => Ok(None),
                Some(w)
                    if !w.is_empty() &&
                        w.len() <= 64 &&
                        w.bytes().all(|c| c.is_ascii_alphanumeric() || b":._-".contains(&c)) =>
                {
                    Ok(Some(w.clone()))
                }
                Some(w) => Err(format!("{k} {w:?} is not a plain argument")),
            }
        };
        let world = plain_arg("world")?;
        let entry = plain_arg("entry")?;
        if role.is_world() {
            match (&world, &bundle_sha256) {
                (Some(_), None) | (None, Some(_)) => {}
                _ => {
                    return Err(
                        "a world role needs exactly one of world (built-in) or bundle_sha256 (custom)"
                            .into(),
                    );
                }
            }
            if bundle_sha256.is_some() && entry.is_none() {
                return Err("a custom bundle needs entry".into());
            }
            if bundle_sha256.is_some() != drive_sha256.is_some() {
                return Err("a custom bundle needs drive_sha256, and only a custom bundle".into());
            }
            if python_sha256.is_none() || sdk_sha256.is_none() {
                return Err("a world role needs python_sha256 and sdk_sha256".into());
            }
        }
        Ok(Settings {
            agent,
            transport,
            dev_runtime,
            docker_prototype,
            facts,
            client,
            policy,
            model,
            thinking,
            episodes: num(&m, "episodes", 12u32, 1000)?,
            episode_timeout_s: num(&m, "episode_timeout_s", LIFETIME_S, LIFETIME_S)?,
            command,
            command_row,
            pids: required(&m, "pids", 65_536)?,
            nofile: num(&m, "nofile", 1024u64, 65_536)?,
            fsize_mib: num(&m, "fsize_mib", 1024u64, 1 << 20)?,
            mem_mib: required(&m, "mem_mib", 1 << 20)?,
            cpu_quota: cpu_quota(&m)?,
            work_mib: required(&m, "work_mib", 1 << 20)?,
            tmp_mib: required(&m, "tmp_mib", 1 << 20)?,
            headroom_mib,
            grace_s: num(&m, "grace_s", 5u64, 300)?,
            output_cap_kib: num(&m, "output_cap_kib", DEFAULT_OUTPUT_CAP_KIB, 1 << 20)?.max(1),
            facts_budget_events,
            facts_budget_kib,
            linger_s: num(&m, "linger_s", 30u64, 3600)?,
            test_kill_runner_s: m
                .get("test_kill_runner_s")
                .map(|_| num(&m, "test_kill_runner_s", 0u64, 3600))
                .transpose()?,
            role,
            world,
            bundle_sha256,
            drive_sha256,
            entry,
            bundle_mib: num(&m, "bundle_mib", 64u64, 1 << 20)?,
            python_sha256,
            sdk_sha256,
            template,
            bind_wait_s: bind_wait_s(&m)?,
            bind_retry_ms: bind_retry_ms(&m)?,
        })
        .and_then(|s| {
            if s.docker_prototype &&
                (!s.dev_runtime || !matches!(s.facts, FactsAt::Unix(_)) ||
                    s.template || s.role != Role::Agent)
            {
                return Err("docker_prototype requires an explicit unix agent guest, unix facts, and no template".into());
            }
            if s.template && (s.transport != Transport::Vsock || s.role != Role::Agent) {
                return Err("a template is a vsock agent guest".into());
            }
            Ok(s)
        })
    }

    /// The bound identity after `RestoreBind`: the template's own settings (the same command line)
    /// without `template`, plus the delta (only [`BIND_DELTA_KEYS`]) and the agent, resolved
    /// exactly like a cold boot's.
    pub fn bind(
        cmdline: BTreeMap<String, String>,
        env: BTreeMap<String, String>,
        agent: &str,
        delta: &BTreeMap<String, String>,
    ) -> Result<Settings, String> {
        let mut m = cmdline;
        m.extend(env);
        if m.remove("template").as_deref() != Some("1") {
            return Err("bind outside a template".into());
        }
        for (k, v) in delta {
            if !BIND_DELTA_KEYS.contains(&k.as_str()) {
                return Err(format!("bind delta may not set {k}"));
            }
            m.insert(k.clone(), v.clone());
        }
        m.insert("agent".into(), agent.into());
        Settings::resolve(m, BTreeMap::new())
    }

    /// The agent's short name (what a world on one box calls it).
    pub fn short_agent(&self) -> &str {
        self.agent.rsplit('/').next().unwrap_or(&self.agent)
    }

    /// Everything sized, in MiB, that must fit the guest's memory together with the episode cap
    /// (`docs/RUST_GUEST.md` §3): `mem_mib + work + tmp + runner + episodes × (prompt + 2 × output
    /// cap) + headroom`.
    pub fn budget_mib(&self) -> u64 {
        MemoryBudget {
            mem_mib: self.mem_mib,
            work_mib: self.work_mib,
            tmp_mib: self.tmp_mib,
            episodes: self.episodes,
            output_cap_kib: self.output_cap_kib,
            headroom_mib: self.headroom_mib,
            // Built-ins live in the root image; only custom worlds unpack into charged tmpfs.
            bundle_mib: if self.role.is_world() && self.bundle_sha256.is_some() {
                self.bundle_mib
            } else {
                0
            },
        }
        .required_mib()
    }

    /// Refuse unless the budget fits `mem_total_mib` (the guest's `MemTotal`).
    pub fn check_budget(&self, mem_total_mib: u64) -> Result<(), String> {
        let need = self.budget_mib();
        if need > mem_total_mib {
            return Err(format!(
                "memory budget {need} MiB exceeds the guest's {mem_total_mib} MiB (mem_mib {} + work {} + tmp {} + \
                 runner {RUNNER_MIB} + {} episodes x ({PROMPT_KIB} KiB + 2 x {} KiB) + headroom {})",
                self.mem_mib, self.work_mib, self.tmp_mib, self.episodes, self.output_cap_kib, self.headroom_mib
            ));
        }
        Ok(())
    }

    /// The runner's environment (uid runner): nothing inherited, its own home, the control socket,
    /// and only the settings its loop needs. No model, no template, no limits: init owns those.
    pub fn runner_env(&self) -> Vec<(String, String)> {
        vec![
            ("PATH".into(), RUNNER_PATH.into()),
            ("HOME".into(), RUNNER_HOME.into()),
            ("USER".into(), "runner".into()),
            ("LOGNAME".into(), "runner".into()),
            ("LANG".into(), "C.UTF-8".into()),
            ("TMPDIR".into(), format!("{RUNNER_HOME}/tmp")),
            ("NO_COLOR".into(), "1".into()),
            ("OPENSWARM_EDGE".into(), format!("http://{}", openswarm_proto::GUEST_EDGE_ADDR)),
            ("OPENSWARM_CONTROL".into(), CONTROL_SOCK.into()),
            ("OPENSWARM_AGENT".into(), self.agent.clone()),
            ("OPENSWARM_CLIENT".into(), self.client.clone()),
            ("OPENSWARM_POLICY".into(), self.policy.clone()),
            ("OPENSWARM_EPISODES".into(), self.episodes.to_string()),
            ("OPENSWARM_EPISODE_TIMEOUT_S".into(), self.episode_timeout_s.to_string()),
        ]
    }

    /// The client's environment (uid agent): init's allowlist, the dummy key, no `OPENSWARM_*`
    /// setting but the agent id and the edge.
    pub fn client_env(&self) -> Vec<(String, String)> {
        vec![
            ("PATH".into(), RUNNER_PATH.into()),
            ("HOME".into(), WORK.into()),
            ("USER".into(), "agent".into()),
            ("LOGNAME".into(), "agent".into()),
            ("SHELL".into(), "/bin/sh".into()),
            ("LANG".into(), "C.UTF-8".into()),
            ("TERM".into(), "dumb".into()),
            ("TMPDIR".into(), "/tmp".into()),
            ("NO_COLOR".into(), "1".into()),
            ("CODEX_HOME".into(), format!("{WORK}/.openswarm/codex-home")),
            ("NANOCODEX_COMPUTER".into(), "none".into()),
            ("OPENAI_BASE_URL".into(), format!("http://{}/v1", openswarm_proto::GUEST_EDGE_ADDR)),
            ("OPENAI_API_KEY".into(), DUMMY_KEY.into()),
            ("OPENSWARM_EDGE".into(), format!("http://{}", openswarm_proto::GUEST_EDGE_ADDR)),
            ("OPENSWARM_AGENT".into(), self.agent.clone()),
        ]
    }
}

/// `PATH` for both non-root uids: root-owned directories only (checked by a probe).
pub const RUNNER_PATH: &str = "/usr/local/bin:/usr/bin:/bin";
/// What the guest presents as an API key. The gateway holds the real one (P4).
pub const DUMMY_KEY: &str = "openswarm-guest-has-no-key";
/// uid agent's home and working directory.
/// A guest's default lifetime (an agent's per-episode timeout, a world guest's wall and CPU-seconds
/// cap): very generous while the platform is built out, so no healthy run ever meets it (a 900 s
/// default killed a 50-agent mapnet world mid-game: its clock starts at boot, before the agents'
/// cold start). The settings maximum too.
pub const LIFETIME_S: u64 = 24 * 3600;
pub const WORK: &str = "/work";
/// uid runner's home (a tmpfs of [`RUNNER_MIB`]).
pub const RUNNER_HOME: &str = "/run/runner";
/// The control socket the runner talks to init on (`docs/RUST_GUEST.md` §2).
pub const CONTROL_DIR: &str = "/run/control";
pub const CONTROL_SOCK: &str = "/run/control/control.sock";
/// Where init writes `{prompt_file}` for a `command` launch.
pub const PROMPT_DIR: &str = "/run/prompt";
/// Where init keeps each episode's output (root 0600; never parsed, never leaves the guest).
pub const EPISODES_DIR: &str = "/run/openswarm/episodes";
pub const AGENT_UID: u32 = 1000;
pub const AGENT_GID: u32 = 1000;
pub const RUNNER_UID: u32 = 1001;
pub const RUNNER_GID: u32 = 1001;

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        from_env(pairs.iter().map(|(k, v)| (k.to_string(), v.to_string()))).unwrap()
    }

    /// The limits every valid settings map needs (the recipe's).
    const LIMITS: &[(&str, &str)] = &[
        ("OPENSWARM_MEM_MIB", "512"),
        ("OPENSWARM_CPU_QUOTA", "50000 100000"),
        ("OPENSWARM_PIDS", "256"),
        ("OPENSWARM_WORK_MIB", "128"),
        ("OPENSWARM_TMP_MIB", "64"),
    ];

    fn with_limits(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        let mut all: Vec<(&str, &str)> = LIMITS.to_vec();
        all.extend_from_slice(pairs);
        env(&all)
    }

    #[test]
    fn cmdline_reads_only_openswarm_keys_and_decodes() {
        let m = from_cmdline(
            "console=ttyS0 reboot=k openswarm.agent=local/agent-1 openswarm.transport=vsock \
                              openswarm.command=%5B%22a%20b%22%5D",
        )
        .unwrap();
        assert_eq!(m["agent"], "local/agent-1");
        assert_eq!(m["transport"], "vsock");
        assert_eq!(m["command"], r#"["a b"]"#);
        assert_eq!(m.len(), 3);
    }

    #[test]
    fn unknown_keys_are_refused() {
        assert_eq!(
            from_cmdline("openswarm.agnet=x").unwrap_err(),
            "unknown setting openswarm.agnet"
        );
        let e = from_env([("OPENSWARM_TRANSPORTS".to_string(), "vsock".to_string())]).unwrap_err();
        assert_eq!(e, "unknown setting OPENSWARM_TRANSPORTS");
        assert_eq!(
            from_env([("OPENSWARM_COMMAND_SHA256".to_string(), "x".to_string())]).unwrap_err(),
            "unknown setting OPENSWARM_COMMAND_SHA256"
        );
    }

    #[test]
    fn percent_decoding_rejects_bad_escapes() {
        assert_eq!(percent_decode("a%2Fb").unwrap(), "a/b");
        assert_eq!(percent_decode("a%2").unwrap_err(), "truncated %-escape");
        assert_eq!(percent_decode("%zz").unwrap_err(), "bad %-escape %zz");
    }

    #[test]
    fn env_wins_and_defaults_follow_the_transport() {
        let cmd = from_cmdline("openswarm.agent=a openswarm.transport=vsock").unwrap();
        let s = Settings::resolve(cmd.clone(), with_limits(&[])).unwrap();
        assert_eq!((s.transport, s.facts), (Transport::Vsock, FactsAt::Vsock));
        let s =
            Settings::resolve(cmd, with_limits(&[("OPENSWARM_TRANSPORT", "unix:/edge/edge.sock")]))
                .unwrap();
        assert_eq!(s.transport, Transport::Unix("/edge/edge.sock".into()));
        assert!(s.dev_runtime, "explicitly unix:");
        assert_eq!(s.facts, FactsAt::Unix("/run/openswarm/facts.sock".into()));
        assert_eq!(
            (s.client.as_str(), s.episodes, s.episode_timeout_s, s.pids),
            ("scripted", 12, 24 * 3600, 256)
        );
        assert_eq!((s.grace_s, s.output_cap_kib, s.headroom_mib), (5, 1024, 128));
        assert_eq!(s.cpu_quota.as_cgroup(), "50000 100000");
    }

    #[test]
    fn docker_prototype_is_explicit_agent_only_and_not_inherited_by_clients() {
        let resolve =
            |pairs: &[(&str, &str)]| Settings::resolve(BTreeMap::new(), with_limits(pairs));
        assert!(
            !resolve(&[("OPENSWARM_AGENT", "a"), ("OPENSWARM_TRANSPORT", "unix:/edge.sock")])
                .unwrap()
                .docker_prototype
        );
        let required = [
            ("OPENSWARM_AGENT", "a"),
            ("OPENSWARM_TRANSPORT", "unix:/edge.sock"),
            ("OPENSWARM_DOCKER_PROTOTYPE", "1"),
        ];
        let s = resolve(&required).unwrap();
        assert!(s.docker_prototype);
        for env in [s.runner_env(), s.client_env()] {
            assert!(!env.iter().any(|(key, _)| key == "OPENSWARM_DOCKER_PROTOTYPE"));
        }
        let mut pairs = required.to_vec();
        pairs.push(("OPENSWARM_DOCKER_PROTOTYPE", "0"));
        assert_eq!(resolve(&pairs).unwrap_err(), "docker_prototype \"0\": only 1");
        for extra in [("OPENSWARM_TRANSPORT", "vsock"), ("OPENSWARM_FACTS", "vsock")] {
            let mut pairs = required.to_vec();
            pairs.push(extra);
            assert!(resolve(&pairs).unwrap_err().contains("docker_prototype requires"));
        }
        let mut pairs = required.to_vec();
        pairs.push(("OPENSWARM_TEMPLATE", "1"));
        assert!(resolve(&pairs).is_err());
        for role in ["world", "world-replay"] {
            let mut pairs = required.to_vec();
            let digest = "a".repeat(64);
            pairs.extend([
                ("OPENSWARM_ROLE", role),
                ("OPENSWARM_WORLD", "counter"),
                ("OPENSWARM_PYTHON_SHA256", &digest),
                ("OPENSWARM_SDK_SHA256", &digest),
            ]);
            assert!(resolve(&pairs).unwrap_err().contains("docker_prototype requires"));
        }
    }

    #[test]
    fn limits_are_required_finite_and_nonzero() {
        let e =
            |pairs: &[(&str, &str)]| Settings::resolve(BTreeMap::new(), env(pairs)).unwrap_err();
        assert!(e(&[("OPENSWARM_AGENT", "a")]).starts_with("pids is required"));
        let mut without_mem: Vec<(&str, &str)> =
            LIMITS.iter().copied().filter(|(k, _)| *k != "OPENSWARM_MEM_MIB").collect();
        without_mem.push(("OPENSWARM_AGENT", "a"));
        assert!(e(&without_mem).starts_with("mem_mib is required"));
        without_mem.push(("OPENSWARM_MEM_MIB", "max"));
        assert_eq!(e(&without_mem), "mem_mib = max: an episode limit must be finite");
        without_mem.pop();
        without_mem.push(("OPENSWARM_MEM_MIB", "0"));
        assert!(e(&without_mem).starts_with("mem_mib = 0 would stop"));
        let mut bad_cpu: Vec<(&str, &str)> =
            LIMITS.iter().copied().filter(|(k, _)| *k != "OPENSWARM_CPU_QUOTA").collect();
        bad_cpu.push(("OPENSWARM_AGENT", "a"));
        assert!(e(&bad_cpu).starts_with("cpu_quota is required"));
        bad_cpu.push(("OPENSWARM_CPU_QUOTA", "max 100000"));
        assert!(e(&bad_cpu).contains("is not a number"));
        bad_cpu.pop();
        bad_cpu.push(("OPENSWARM_CPU_QUOTA", "50000 10"));
        assert!(e(&bad_cpu).contains("period 1000..=1000000"));
    }

    #[test]
    fn bad_values_fail_closed() {
        let e = |pairs: &[(&str, &str)]| {
            Settings::resolve(BTreeMap::new(), with_limits(pairs)).unwrap_err()
        };
        assert_eq!(e(&[]), "no agent id (openswarm.agent / OPENSWARM_AGENT)");
        assert!(e(&[("OPENSWARM_AGENT", "../etc")]).starts_with("agent id \"../etc\""));
        assert!(e(&[("OPENSWARM_AGENT", "a b")]).starts_with("agent id"));
        assert!(e(&[("OPENSWARM_AGENT", "a"), ("OPENSWARM_TRANSPORT", "tcp:1.2.3.4:80")])
            .starts_with("transport"));
        assert!(e(&[("OPENSWARM_AGENT", "a"), ("OPENSWARM_FACTS", "unix:/facts.sock")])
            .starts_with("facts"));
        assert_eq!(
            e(&[("OPENSWARM_AGENT", "a"), ("OPENSWARM_CLIENT", "command")]),
            "client = command needs a command template"
        );
        assert_eq!(
            e(&[
                ("OPENSWARM_AGENT", "a"),
                ("OPENSWARM_CLIENT", "command"),
                ("OPENSWARM_COMMAND", r#"["/bin/sh"]"#)
            ]),
            "client = command needs command_row (the launch-manifest row its template runs)"
        );
        assert_eq!(
            e(&[("OPENSWARM_AGENT", "a"), ("OPENSWARM_POLICY", "a b")]),
            "policy \"a b\" is not a plain name"
        );
        assert_eq!(
            e(&[("OPENSWARM_AGENT", "a"), ("OPENSWARM_EPISODES", "5000")]),
            "episodes = 5000 is too large"
        );
        assert_eq!(
            e(&[("OPENSWARM_AGENT", "a"), ("OPENSWARM_FACTS_V", "1")]),
            "facts_v = 1: this guest speaks v2"
        );
        assert!(e(&[("OPENSWARM_AGENT", "a"), ("OPENSWARM_HEADROOM_MIB", "32")])
            .contains("below the minimum"));
        assert!(e(&[("OPENSWARM_AGENT", "a"), ("OPENSWARM_COMMAND_ROW", "../x")])
            .starts_with("command_row"));
        assert_eq!(
            e(&[("OPENSWARM_AGENT", "a"), ("OPENSWARM_ROLE", "world")]),
            "a world role needs exactly one of world (built-in) or bundle_sha256 (custom)"
        );
        assert!(e(&[("OPENSWARM_AGENT", "a"), ("OPENSWARM_ROLE", "boss")]).starts_with("role"));
        let (py, sdk) = ("a".repeat(64), "b".repeat(64));
        let pins: [(&str, &str); 2] =
            [("OPENSWARM_PYTHON_SHA256", &py), ("OPENSWARM_SDK_SHA256", &sdk)];
        let digest = "c".repeat(64);
        assert!(e(&[
            ("OPENSWARM_AGENT", "w"),
            ("OPENSWARM_ROLE", "world"),
            ("OPENSWARM_WORLD", "market"),
            ("OPENSWARM_BUNDLE_SHA256", &digest),
            pins[0],
            pins[1]
        ])
        .starts_with("a world role needs exactly one"));
        assert_eq!(
            e(&[
                ("OPENSWARM_AGENT", "w"),
                ("OPENSWARM_ROLE", "world"),
                ("OPENSWARM_WORLD", "market")
            ]),
            "a world role needs python_sha256 and sdk_sha256"
        );
        assert_eq!(
            e(&[
                ("OPENSWARM_AGENT", "w"),
                ("OPENSWARM_ROLE", "world"),
                ("OPENSWARM_BUNDLE_SHA256", &digest),
                pins[0],
                pins[1]
            ]),
            "a custom bundle needs entry"
        );
        assert_eq!(
            e(&[
                ("OPENSWARM_AGENT", "w"),
                ("OPENSWARM_ROLE", "world"),
                ("OPENSWARM_BUNDLE_SHA256", &digest),
                ("OPENSWARM_ENTRY", "world.main:World"),
                pins[0],
                pins[1]
            ]),
            "a custom bundle needs drive_sha256, and only a custom bundle"
        );
        assert!(e(&[("OPENSWARM_AGENT", "w"), ("OPENSWARM_PYTHON_SHA256", "xyz")])
            .contains("64 lowercase hex"));
        let w = Settings::resolve(
            BTreeMap::new(),
            with_limits(&[
                ("OPENSWARM_AGENT", "w"),
                ("OPENSWARM_ROLE", "world-replay"),
                ("OPENSWARM_BUNDLE_SHA256", &digest),
                ("OPENSWARM_DRIVE_SHA256", &digest),
                ("OPENSWARM_ENTRY", "world.main:World"),
                pins[0],
                pins[1],
            ]),
        )
        .unwrap();
        assert_eq!((w.role, w.bundle_mib), (Role::WorldReplay, 64));
        assert_eq!(
            w.budget_mib(),
            512 + 128 + 64 + 16 + 25 + 128 + 64,
            "a custom bundle's tmpfs counts"
        );
        let b = Settings::resolve(
            BTreeMap::new(),
            with_limits(&[
                ("OPENSWARM_AGENT", "w"),
                ("OPENSWARM_ROLE", "world"),
                ("OPENSWARM_WORLD", "market"),
                pins[0],
                pins[1],
            ]),
        )
        .unwrap();
        assert_eq!(
            b.budget_mib(),
            512 + 128 + 64 + 16 + 25 + 128,
            "a built-in has no bundle tmpfs"
        );
        // the registered world profile (registration.example.toml [world_limits]) in the helper's
        // 512 MiB world VM (MemTotal 481 MiB on the 6.1 guest kernel): a custom world fits only
        // with registration's 4 MiB bundle tmpfs, not the 64 MiB default (mapint-mock, 2026-10-14)
        let profile = |bundle_mib: Option<&str>| {
            let mut m: BTreeMap<String, String> = [
                ("agent", "world"),
                ("role", "world"),
                ("bundle_sha256", digest.as_str()),
                ("drive_sha256", digest.as_str()),
                ("entry", "task:MapNet"),
                ("python_sha256", &"a".repeat(64)),
                ("sdk_sha256", &"b".repeat(64)),
                ("mem_mib", "256"),
                ("pids", "32"),
                ("cpu_quota", "50000 100000"),
                ("work_mib", "32"),
                ("tmp_mib", "16"),
                ("headroom_mib", "128"),
            ]
            .into_iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
            if let Some(b) = bundle_mib {
                m.insert("bundle_mib".into(), b.into());
            }
            Settings::resolve(m, BTreeMap::new()).unwrap()
        };
        assert!(profile(Some("4")).check_budget(481).is_ok());
        assert!(profile(None).check_budget(481).unwrap_err().contains("537 MiB"));
    }

    #[test]
    fn agent_ids() {
        for ok in ["agent-1", "local/agent-1", "a.b_c"] {
            assert!(valid_agent(ok), "{ok}");
        }
        for bad in ["", "a/b/c", "/a", "a/", "..", "a/..", "a\nb", &"x".repeat(65)] {
            assert!(!valid_agent(bad), "{bad:?}");
        }
    }

    #[test]
    fn budget_is_the_adr_sum_and_fails_closed() {
        // The ADR's worked agent recipe: 512 + 128 + 64 + 16 + 12 x (32 KiB + 2 x 1024 KiB) + 128.
        let s =
            Settings::resolve(BTreeMap::new(), with_limits(&[("OPENSWARM_AGENT", "a")])).unwrap();
        assert_eq!(s.budget_mib(), 512 + 128 + 64 + 16 + 25 + 128);
        assert!(s.check_budget(1024).is_ok());
        let e = s.check_budget(512).unwrap_err();
        assert!(e.starts_with("memory budget 873 MiB exceeds the guest's 512 MiB"), "{e}");
    }

    #[test]
    fn environments_are_minimal_and_keyless() {
        let s = Settings::resolve(
            BTreeMap::new(),
            with_limits(&[("OPENSWARM_AGENT", "local/agent-3"), ("OPENSWARM_MODEL", "m")]),
        )
        .unwrap();
        assert_eq!(s.short_agent(), "agent-3");
        let r: BTreeMap<_, _> = s.runner_env().into_iter().collect();
        assert_eq!(r["HOME"], "/run/runner");
        assert_eq!(r["OPENSWARM_CONTROL"], "/run/control/control.sock");
        assert!(
            !r.contains_key("OPENSWARM_MODEL") && !r.contains_key("OPENAI_API_KEY"),
            "the runner launches nothing"
        );
        let c: BTreeMap<_, _> = s.client_env().into_iter().collect();
        assert_eq!(c["PATH"], "/usr/local/bin:/usr/bin:/bin");
        assert_eq!(c["HOME"], "/work");
        assert_eq!(c["OPENAI_BASE_URL"], "http://127.0.0.1:4000/v1");
        assert_eq!(c["OPENAI_API_KEY"], "openswarm-guest-has-no-key");
        assert!(!c.contains_key("OPENSWARM_CONTROL") && !c.contains_key("OPENSWARM_EPISODES"));
    }

    #[test]
    fn template_mode_has_no_agent_and_binds_only_run_settings() {
        let cmd = from_cmdline(
            "openswarm.template=1 openswarm.transport=vsock openswarm.bind_wait_s=45 \
             openswarm.bind_retry_ms=100",
        )
        .unwrap();
        let t = Settings::resolve(cmd.clone(), with_limits(&[])).unwrap();
        assert!(t.template && t.agent.is_empty());
        assert_eq!((t.bind_wait_s, t.bind_retry_ms), (45, 100));
        let mut with_agent = cmd.clone();
        with_agent.insert("agent".into(), "local/agent-1".into());
        assert!(
            Settings::resolve(with_agent, with_limits(&[])).is_err(),
            "no identity in a template"
        );
        let unix = from_cmdline("openswarm.template=1").unwrap();
        assert!(Settings::resolve(unix, with_limits(&[])).is_err(), "a template is vsock");
        let bad = from_cmdline("openswarm.template=yes openswarm.transport=vsock").unwrap();
        assert!(Settings::resolve(bad, with_limits(&[])).is_err());
        let delta = BTreeMap::from([("episodes".to_string(), "3".to_string())]);
        let b = Settings::bind(cmd.clone(), with_limits(&[]), "local/agent-7", &delta).unwrap();
        assert!(!b.template);
        assert_eq!((b.agent.as_str(), b.episodes, b.mem_mib), ("local/agent-7", 3, 512));
        for key in ["mem_mib", "pids", "transport", "agent", "template", "bind_wait_s"] {
            let delta = BTreeMap::from([(key.to_string(), "1".to_string())]);
            assert!(Settings::bind(cmd.clone(), with_limits(&[]), "a", &delta).is_err(), "{key}");
        }
        assert!(Settings::bind(cmd, with_limits(&[]), "not valid!", &BTreeMap::new()).is_err());
        let cold = from_cmdline("openswarm.agent=a openswarm.transport=vsock").unwrap();
        assert!(Settings::bind(cold.clone(), with_limits(&[]), "a", &BTreeMap::new()).is_err());
        let c = Settings::resolve(cold, with_limits(&[])).unwrap();
        assert!(!c.template);
        assert_eq!((c.bind_wait_s, c.bind_retry_ms), (60, 250));
        let zero = from_cmdline(
            "openswarm.template=1 openswarm.transport=vsock openswarm.bind_retry_ms=0",
        )
        .unwrap();
        assert!(Settings::resolve(zero, with_limits(&[])).is_err());
    }
}
