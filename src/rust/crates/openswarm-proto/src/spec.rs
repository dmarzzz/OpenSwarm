//! The swarm spec: what `openswarm run <spec.toml>` reads. `examples/*.toml` are the reference
//! instances.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

/// Default per-request output-token ceiling, shared by the planner and gateway.
pub const DEFAULT_MAX_OUTPUT_TOKENS: u64 = 4096;

/// Guest policy and launch-row identifiers: 1–32 ASCII letters, digits, `_` or `-`.
pub fn valid_guest_name(value: &str) -> bool {
    !value.is_empty() &&
        value.len() <= 32 &&
        value.bytes().all(|c| c.is_ascii_alphanumeric() || b"_-".contains(&c))
}

/// Model identifiers accepted by both preflight and guest init.
pub fn valid_model_name(value: &str) -> bool {
    !value.is_empty() && value.len() <= 128 && value.bytes().all(|c| c.is_ascii_graphic())
}

/// Maximum encoded value of one sandbox/lifecycle setting.
pub const MAX_SETTING_BYTES: usize = 16 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SwarmSpec {
    /// A short name for the run; the run id is `<name>-<utc stamp>`.
    pub name: String,
    pub world: WorldSpec,
    pub agents: AgentsSpec,
    pub sandbox: SandboxSpec,
    #[serde(default)]
    pub gateway: GatewaySpec,
    #[serde(default)]
    pub limits: LimitsSpec,
    /// `[observe]`: whether the run is meant to be watched live. Left out of a serialized spec
    /// when it is the default, so a spec written back reads byte for byte as before.
    #[serde(default, skip_serializing_if = "ObserveSpec::is_default")]
    pub observe: ObserveSpec,
    /// `[archive]`: whether and where sealed runs are archived
    /// (`src/docs/specs/ARCHIVE_CONTRACT.md`). Off by default; left out of a serialized spec
    /// when it is the default.
    #[serde(default, skip_serializing_if = "ArchiveSpec::is_default")]
    pub archive: ArchiveSpec,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorldSpec {
    /// A built-in world (`market`, `commons`, `echo`) or a path to a world program directory.
    pub name: String,
    #[serde(default)]
    pub seed: Option<Value>,
    #[serde(default = "default_duration")]
    pub duration_s: f64,
    #[serde(default)]
    pub params: BTreeMap<String, Value>,
    /// Per-agent action budget overrides: `actions`, `perSecond`, `burst`.
    #[serde(default)]
    pub budget: BTreeMap<String, Value>,
    /// Channels: `topology`, `public`, `messageBudget`, `maxChars`, `inbox`.
    #[serde(default)]
    pub channels: BTreeMap<String, Value>,
    /// `"KxN"`, `"all"`, or explicit `{team: [agents]}`.
    #[serde(default)]
    pub teams: Option<Value>,
    #[serde(default = "default_standings")]
    pub standings_every_s: f64,
    /// Whether the world server records the world's state (`world/state.jsonl`, run-record.md):
    /// snapshots and diffs from a world that defines `state()`. Unset: on exactly when
    /// `[archive] enabled = true`, so a project without archiving runs as before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<bool>,
    /// Accepted actions between two state snapshots. Default 1024.
    #[serde(default = "default_state_every", skip_serializing_if = "is_default_state_every")]
    pub state_every: u64,
    /// The largest state snapshot kept, in bytes of compact JSON; a larger one is recorded as
    /// skipped. Default 262144 (256 KiB), the most the world protocol carries.
    #[serde(
        default = "default_state_max_bytes",
        skip_serializing_if = "is_default_state_max_bytes"
    )]
    pub state_max_bytes: u64,
}

impl WorldSpec {
    /// Whether this run records world state: `state` when set, else `[archive] enabled`.
    pub fn records_state(&self, archive: &ArchiveSpec) -> bool {
        self.state.unwrap_or(archive.enabled)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentsSpec {
    pub count: u32,
    /// `scripted | nanocodex | command`; other clients use command recipes.
    pub client: String,
    /// The model the client asks for (ignored by `scripted`).
    #[serde(default)]
    pub model: Option<String>,
    /// For `scripted`: the policy (`greedy`, `random`, `cooperate`, `hostile`); world-specific.
    #[serde(default)]
    pub policy: Option<String>,
    /// For `command`: the command template run as uid agent in the guest.
    #[serde(default)]
    pub command: Option<Vec<String>>,
    /// For guest `command` clients: the pinned launch-manifest row for `argv[0]`.
    #[serde(default)]
    pub command_row: Option<String>,
    #[serde(default = "default_episodes")]
    pub episodes: u32,
    #[serde(default = "default_episode_s")]
    pub episode_timeout_s: u64,
    /// Agents that get a different client or policy, by index range: `[{from=1, to=2,
    /// policy="hostile"}]`.
    #[serde(default)]
    pub overrides: Vec<AgentOverride>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentOverride {
    pub from: u32,
    pub to: u32,
    #[serde(default)]
    pub client: Option<String>,
    #[serde(default)]
    pub policy: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SandboxSpec {
    /// `firecracker | apple | docker | process`. Required: there is no default and no fallback
    /// (P14).
    pub kind: String,
    /// Required for `docker` and `process`: why a weaker sandbox is acceptable for this run.
    #[serde(default)]
    pub reason: Option<String>,
    /// The guest image, by digest or tag (tags are resolved to a digest and recorded).
    #[serde(default)]
    pub image: Option<String>,
    #[serde(default = "default_cpus")]
    pub cpus: u32,
    #[serde(default = "default_memory")]
    pub memory_mib: u32,
    /// How many sandboxes start at once.
    #[serde(default = "default_parallel")]
    pub start_parallel: u32,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GatewaySpec {
    /// `mock | openai | anthropic | upstream`
    #[serde(default)]
    pub mode: Option<String>,
    /// File holding the provider key (read by the gateway process only).
    #[serde(default)]
    pub key_file: Option<String>,
    #[serde(default)]
    pub upstream: Option<String>,
    // The gateway records raw usage only. Monetary caps and pricing fields are unsupported
    // and refused as unknown fields.
    #[serde(default)]
    pub rpm: Option<u32>,
    #[serde(default)]
    pub tpm: Option<u64>,
    #[serde(default)]
    pub max_output_tokens: Option<u64>,
    #[serde(default)]
    pub models: Vec<String>,
    /// Record every settled call's request and reply bodies in `bodies.jsonl` (`[gateway]
    /// record_bodies`). Unset: on for a development run, off otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub record_bodies: Option<bool>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LimitsSpec {
    /// Edge: requests per second and burst per agent.
    #[serde(default)]
    pub edge_rps: Option<f64>,
    #[serde(default)]
    pub edge_burst: Option<u32>,
    #[serde(default)]
    pub max_body_bytes: Option<usize>,
    #[serde(default)]
    pub tool_output_bytes: Option<usize>,
    #[serde(default)]
    pub pids: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ObserveSpec {
    /// Whether a live collector may serve this run's stream (`plan.json`'s `live`). Default true.
    #[serde(default = "default_live")]
    pub live: bool,
}

impl Default for ObserveSpec {
    fn default() -> Self {
        ObserveSpec { live: default_live() }
    }
}

impl ObserveSpec {
    fn is_default(&self) -> bool {
        *self == ObserveSpec::default()
    }
}

/// `[archive]`: the opt-in archive contract (ARCHIVE_CONTRACT.md §3). With `enabled` false, the
/// default, OpenSwarm serves live data only: no bundle, no request leaves the machine.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArchiveSpec {
    /// Whether sealed runs are bundled and pushed to the archive service. Default false.
    #[serde(default)]
    pub enabled: bool,
    /// The service's base URL, including its version segment (`https://<archive>/v1`). Required
    /// when enabled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// The environment variable holding the controller's bearer token. The token is read from
    /// the environment only, never from a file in the project.
    #[serde(default = "default_token_env")]
    pub token_env: String,
    /// Whether `openswarm down` waits until this host's archived runs are stored. Default true.
    #[serde(default = "default_true")]
    pub gate: bool,
    /// Whether the bundle carries the recorded call bodies (LIVE_API §9.2). Default true.
    #[serde(default = "default_true")]
    pub bodies: bool,
}

impl Default for ArchiveSpec {
    fn default() -> Self {
        ArchiveSpec {
            enabled: false,
            url: None,
            token_env: default_token_env(),
            gate: true,
            bodies: true,
        }
    }
}

impl ArchiveSpec {
    fn is_default(&self) -> bool {
        *self == ArchiveSpec::default()
    }
}

fn default_token_env() -> String {
    "OPENSWARM_ARCHIVE_TOKEN".into()
}
fn default_true() -> bool {
    true
}

fn default_live() -> bool {
    true
}
fn default_duration() -> f64 {
    300.0
}
fn default_standings() -> f64 {
    10.0
}
/// The default `world.state_every`.
pub const DEFAULT_STATE_EVERY: u64 = 1024;
/// The default `world.state_max_bytes`, also its largest value.
pub const DEFAULT_STATE_MAX_BYTES: u64 = 256 * 1024;
fn default_state_every() -> u64 {
    DEFAULT_STATE_EVERY
}
fn is_default_state_every(v: &u64) -> bool {
    *v == DEFAULT_STATE_EVERY
}
fn default_state_max_bytes() -> u64 {
    DEFAULT_STATE_MAX_BYTES
}
fn is_default_state_max_bytes(v: &u64) -> bool {
    *v == DEFAULT_STATE_MAX_BYTES
}
fn default_episodes() -> u32 {
    12
}
fn default_episode_s() -> u64 {
    // very generous while the platform is built out: an episode ends at the game's close, not at
    // this bound
    24 * 3600
}
fn default_cpus() -> u32 {
    1
}
fn default_memory() -> u32 {
    1024
}
fn default_parallel() -> u32 {
    8
}

impl SwarmSpec {
    pub fn from_toml(s: &str) -> Result<Self, String> {
        if s.len() > 1_048_576 {
            return Err("spec exceeds 1 MiB".into());
        }
        let spec: SwarmSpec = toml::from_str(s).map_err(|e| e.to_string())?;
        spec.check()?;
        Ok(spec)
    }

    /// The rules no spec may break, one sentence each.
    pub fn check(&self) -> Result<(), String> {
        match self.sandbox.kind.as_str() {
            "firecracker" | "apple" => {}
            "docker" | "process" => {
                if self.sandbox.reason.as_deref().unwrap_or("").trim().is_empty() {
                    return Err(format!(
                        "sandbox.kind = \"{}\" is weaker than a microVM and needs sandbox.reason (no silent fallback)",
                        self.sandbox.kind
                    ));
                }
            }
            k => {
                return Err(format!(
                    "unknown sandbox.kind {k:?}: firecracker, apple, docker or process"
                ))
            }
        }
        if self.agents.count == 0 || self.agents.count > 1000 {
            return Err("agents.count must be 1..=1000".into());
        }
        crate::spec_validation::check(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: &str =
        "name = \"t\"\n[world]\nname = \"market\"\n[agents]\ncount = 1\nclient = \"scripted\"\n\
                        [sandbox]\nkind = \"process\"\nreason = \"test\"\n";

    #[test]
    fn observe_live_defaults_to_true_and_reads_false() {
        let s = SwarmSpec::from_toml(BASE).unwrap();
        assert!(s.observe.live);
        let s = SwarmSpec::from_toml(&format!("{BASE}[observe]\nlive = true\n")).unwrap();
        assert!(s.observe.live);
        let s = SwarmSpec::from_toml(&format!("{BASE}[observe]\nlive = false\n")).unwrap();
        assert!(!s.observe.live);
        // written back, only a non-default table appears
        assert!(!toml::to_string(&SwarmSpec::from_toml(BASE).unwrap())
            .unwrap()
            .contains("observe"));
        assert!(toml::to_string(&s).unwrap().contains("[observe]\nlive = false"));
        let e = SwarmSpec::from_toml(&format!("{BASE}[observe]\nlve = true\n")).unwrap_err();
        assert!(e.contains("unknown field"), "{e}");
        // [archive]: off and left out by default; enabled needs a url; the token never enters
        let s = SwarmSpec::from_toml(BASE).unwrap();
        assert_eq!(s.archive, ArchiveSpec::default());
        assert!(!toml::to_string(&s).unwrap().contains("archive"));
        let s = SwarmSpec::from_toml(&format!(
            "{BASE}[archive]\nenabled = true\nurl = \"https://a.example/v1\"\ngate = false\n"
        ))
        .unwrap();
        assert!(s.archive.enabled && !s.archive.gate && s.archive.bodies);
        assert_eq!(s.archive.url.as_deref(), Some("https://a.example/v1"));
        assert_eq!(s.archive.token_env, "OPENSWARM_ARCHIVE_TOKEN");
        assert!(toml::to_string(&s).unwrap().contains("[archive]\nenabled = true"));
        let e = SwarmSpec::from_toml(&format!("{BASE}[archive]\nenabled = true\n")).unwrap_err();
        assert!(e.contains("archive.url"), "{e}");
        let e = SwarmSpec::from_toml(&format!("{BASE}[archive]\ntoken = \"sk-x\"\n")).unwrap_err();
        assert!(e.contains("token"), "{e}");
        let e = SwarmSpec::from_toml(&format!(
            "{BASE}[archive]\nenabled = true\nurl = \"https://a.example/v1\"\ntoken_env = \"bad-name\"\n"
        ))
        .unwrap_err();
        assert!(e.contains("archive.token_env"), "{e}");
    }

    #[test]
    fn gateway_record_bodies_is_unset_unless_given() {
        assert_eq!(SwarmSpec::from_toml(BASE).unwrap().gateway.record_bodies, None);
        let s = SwarmSpec::from_toml(&format!("{BASE}[gateway]\nrecord_bodies = false\n")).unwrap();
        assert_eq!(s.gateway.record_bodies, Some(false));
        // unset, it is not written back: an older spec reads and writes as it was
        assert!(!toml::to_string(&SwarmSpec::from_toml(BASE).unwrap())
            .unwrap()
            .contains("record_bodies"));
        assert!(toml::to_string(&s).unwrap().contains("record_bodies = false"));
    }

    #[test]
    fn world_state_follows_the_archive_unless_given() {
        // unset: off without [archive], on with it; written back only when given
        let s = SwarmSpec::from_toml(BASE).unwrap();
        assert_eq!(s.world.state, None);
        assert!(!s.world.records_state(&s.archive));
        assert_eq!((s.world.state_every, s.world.state_max_bytes), (1024, 262_144));
        assert!(!toml::to_string(&s).unwrap().contains("state"));
        let on = format!("{BASE}[archive]\nenabled = true\nurl = \"https://a.example/v1\"\n");
        let s = SwarmSpec::from_toml(&on).unwrap();
        assert!(s.world.records_state(&s.archive));
        let given = BASE.replace(
            "name = \"market\"\n",
            "name = \"market\"\nstate = false\nstate_every = 8\nstate_max_bytes = 4096\n",
        );
        let s = SwarmSpec::from_toml(&given).unwrap();
        assert!(!s.world.records_state(&s.archive));
        let text = toml::to_string(&s).unwrap();
        assert!(text.contains("state = false") && text.contains("state_every = 8"), "{text}");
        for (key, bad) in
            [("state_every", "0"), ("state_max_bytes", "1023"), ("state_max_bytes", "262145")]
        {
            let e = SwarmSpec::from_toml(
                &BASE
                    .replace("name = \"market\"\n", &format!("name = \"market\"\n{key} = {bad}\n")),
            )
            .unwrap_err();
            assert!(e.contains(&format!("world.{key}")), "{e}");
        }
    }
}
