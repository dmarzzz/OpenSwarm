//! Root-enumerated templates, warm-START resolution, the bounded pool, retirement and the
//! observe-only sweep (`docs/RUST_SNAPSHOTS.md` §1 "Build", "Bounds and retirement", §2, §3, §4,
//! §6).
//!
//! Templates exist only because the frozen root configuration lists them, one per
//! `recipe_limits_digest`; no client request creates, names or selects one. `START { warm }`
//! resolves the template from the recipe's limits digest and the coordinator never learns its id.
//! The pool keeps at most `max_warm` parked clones per template, at most
//! [`MAX_RESTORES_IN_FLIGHT`] restores in flight, and expires a parked clone before its guest-side
//! `bind_wait_s` could fire. Every helper decision here is pure state; the mechanism is
//! `openswarm_sandbox::snapshot` and the ordinary START/STOP.
//!
//! The build and restore flows ([`build_template`], [`restore_clone`]) run the
//! `openswarm_sandbox::snapshot` mechanism under the policy's real deadlines: `seal_wait_s` bounds
//! the wait for the guest's seal, `restore_budget_s` bounds restore steps 1–4, and the bind
//! listener waits at most a few `bind_retry_ms` intervals within what is left of `bind_wait_s`.
//! `bind_wait_s`/`bind_retry_ms` are the template recipe's own guest settings, checked equal to the
//! policy by [`check_recipe_bind_settings`], so the guest and the helper share one source.

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    fmt,
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
    time::Duration,
};

use openswarm_sandbox::snapshot::{
    self, Api, BuildInputs, RestoreBind, RestoreExpect, Sealed, SnapshotError, SourceStopped,
    TemplateManifest, TemplateStore,
};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

/// Restores in flight at most across every template (`snapshot.py:119-120`).
pub const MAX_RESTORES_IN_FLIGHT: u32 = 8;
/// `template.state` bytes charged per listed template besides guest memory.
pub const STATE_CHARGE: u64 = 16 << 20;
pub const RECEIPT_V1: &str = "openswarm.lifecycle.receipt.v1";
pub const RECEIPT_V2: &str = "openswarm.lifecycle.receipt.v2";
const LIMITS_DOMAIN: &[u8] = b"openswarm.template.limits.v1\0";
const V1_ROLES: &[&str] = &["agent", "live_world", "replay_world"];
const V1_STATES: &[&str] = &["registered", "starting", "running", "stopping", "stopped", "failed"];
const V2_ROLES: &[&str] = &["template"];
const V2_STATES: &[&str] = &["sealing", "publishing", "parked", "binding", "retiring"];

/// Typed refusals; nothing here is parsed from text by a caller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TemplateError {
    /// Root configuration invalid; the helper refuses to start.
    Config(String),
    /// `warm` requested for a recipe with no listed template.
    NoTemplate,
    /// The template is retiring or quarantined: no new restores.
    Unavailable { template_id: String, state: TemplateState },
    /// [`MAX_RESTORES_IN_FLIGHT`] reached.
    InFlight,
    /// A receipt's protocol, role or state outside the accepted set: restart blocks.
    ReceiptBlocked(String),
}

impl fmt::Display for TemplateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Config(why) => write!(f, "templates config: {why}"),
            Self::NoTemplate => f.write_str("warm refused: no template listed for this recipe"),
            Self::Unavailable { template_id, state } => {
                write!(f, "template {template_id} is {state:?}")
            }
            Self::InFlight => f.write_str("restore concurrency limit reached"),
            Self::ReceiptBlocked(why) => write!(f, "receipt blocked: {why}"),
        }
    }
}

impl std::error::Error for TemplateError {}

// ---- root configuration
// --------------------------------------------------------------------------

/// The root configuration's `templates` section (frozen before helper start).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TemplatesConfig {
    pub templates: Vec<TemplateEntry>,
    #[serde(default)]
    pub pool: PoolPolicy,
    #[serde(default)]
    pub recover: RecoverPolicy,
}

/// One listed template: the limits it is bound to and the expected build inputs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TemplateEntry {
    pub recipe_limits_digest: String,
    pub image_digest: String,
    pub kernel_digest: String,
    pub vmm_digest: String,
    pub jailer_digest: String,
}

/// Pool policy. Defaults are the ADR's initial values; `seal_wait_s` and `restore_budget_s` are
/// the budgets the bind-wait inequality subtracts and are measured natively before relaxing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct PoolPolicy {
    /// Parked clones per template; 0 means restore on demand (same steps).
    pub max_warm: u32,
    pub max_idle_s: u64,
    /// The guest's `bind_wait_s` recipe setting, counted from entry into `template-wait`.
    pub bind_wait_s: u64,
    pub bind_retry_ms: u64,
    /// Bound on entry-to-pause at build (the time a clone has already spent of `bind_wait_s`).
    pub seal_wait_s: u64,
    /// Bound on restore steps 1–4 (staging to the facts stream).
    pub restore_budget_s: u64,
    pub max_restores_in_flight: u32,
    /// Check the memory file's digest on restore: hashed on the first restore of its inode in
    /// this process, then by inode identity (any write moves its ctime).
    pub verify_memory_digest: bool,
}

impl Default for PoolPolicy {
    fn default() -> Self {
        Self {
            max_warm: 2,
            max_idle_s: 30,
            bind_wait_s: 60,
            bind_retry_ms: 250,
            seal_wait_s: 10,
            restore_budget_s: 15,
            max_restores_in_flight: MAX_RESTORES_IN_FLIGHT,
            verify_memory_digest: true,
        }
    }
}

/// The observe-only sweep's cadence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct RecoverPolicy {
    pub sweep_s: u64,
}

impl Default for RecoverPolicy {
    fn default() -> Self {
        Self { sweep_s: 300 }
    }
}

impl TemplatesConfig {
    /// Refuse duplicates, malformed digests and a pool policy that could let a parked clone's
    /// guest-side deadline fire before the helper expires it:
    /// `max_idle_s < bind_wait_s − (seal_wait_s + restore_budget_s)`.
    pub fn validate(&self) -> Result<(), TemplateError> {
        let bad = |why: String| Err(TemplateError::Config(why));
        // One template per run: C8 charges exactly one `template_store`.
        if self.templates.len() > 1 {
            return bad(format!("{} templates listed; at most one per run", self.templates.len()));
        }
        let mut seen = BTreeSet::new();
        for t in &self.templates {
            for (name, d) in [
                ("recipe_limits_digest", &t.recipe_limits_digest),
                ("image_digest", &t.image_digest),
                ("kernel_digest", &t.kernel_digest),
                ("vmm_digest", &t.vmm_digest),
                ("jailer_digest", &t.jailer_digest),
            ] {
                if !is_digest(d) {
                    return bad(format!("{name} {d:?}"));
                }
            }
            if !seen.insert(&t.recipe_limits_digest) {
                return bad(format!("two templates for {}", t.recipe_limits_digest));
            }
        }
        let p = &self.pool;
        if usize::try_from(p.max_warm).is_ok_and(|n| n > crate::config::MAX_GUESTS) {
            return bad(format!("pool.max_warm above {}", crate::config::MAX_GUESTS));
        }
        if p.max_restores_in_flight == 0 || p.max_restores_in_flight > MAX_RESTORES_IN_FLIGHT {
            return bad("pool.max_restores_in_flight outside 1..=8".into());
        }
        if p.bind_retry_ms == 0 || p.bind_retry_ms > p.bind_wait_s.saturating_mul(1000) {
            return bad("pool.bind_retry_ms outside 1..=bind_wait_s".into());
        }
        let spent = p.seal_wait_s.checked_add(p.restore_budget_s);
        match spent.and_then(|s| p.bind_wait_s.checked_sub(s)) {
            Some(left) if p.max_idle_s < left => {}
            _ => {
                return bad(format!(
                    "pool.max_idle_s {} must be < bind_wait_s {} - (seal_wait_s {} + \
                     restore_budget_s {})",
                    p.max_idle_s, p.bind_wait_s, p.seal_wait_s, p.restore_budget_s
                ));
            }
        }
        if self.recover.sweep_s == 0 {
            return bad("recover.sweep_s is 0".into());
        }
        Ok(())
    }

    /// `START { warm }`: a cold start resolves nothing; a warm start resolves the one template
    /// listed for the recipe's limits digest or is refused.
    pub fn resolve(
        &self,
        recipe_limits_digest: &str,
        warm: bool,
    ) -> Result<Option<&TemplateEntry>, TemplateError> {
        if !warm {
            return Ok(None);
        }
        self.templates
            .iter()
            .find(|t| t.recipe_limits_digest == recipe_limits_digest)
            .map(Some)
            .ok_or(TemplateError::NoTemplate)
    }

    /// The planner's `template_store` host-file charge: one per listed template (16 MiB state plus
    /// guest memory), in the helper's reservation.
    pub fn template_store_charge(
        &self,
        guest_memory_bytes: impl Fn(&str) -> Option<u64>,
    ) -> Result<Vec<HostFile>, TemplateError> {
        self.templates
            .iter()
            .map(|t| {
                let mem = guest_memory_bytes(&t.recipe_limits_digest).ok_or_else(|| {
                    TemplateError::Config(format!("no recipe for {}", t.recipe_limits_digest))
                })?;
                let bytes = mem
                    .checked_add(STATE_CHARGE)
                    .ok_or_else(|| TemplateError::Config("charge overflow".into()))?;
                Ok(HostFile { name: "template_store", bytes })
            })
            .collect()
    }
}

/// A planner `host_files` entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct HostFile {
    pub name: &'static str,
    pub bytes: u64,
}

/// Per clone, copy or reflink alike: `snapshot_memory` plus `snapshot_state`.
pub fn clone_charge(guest_memory_bytes: u64) -> [HostFile; 2] {
    [
        HostFile { name: "snapshot_memory", bytes: guest_memory_bytes },
        HostFile { name: "snapshot_state", bytes: STATE_CHARGE },
    ]
}

/// The recipe's limits digest: the recipe JSON with its identity (`participant`), edge slot
/// (`upstream`) and run fields zeroed, canonical (sorted keys, compact), domain-separated sha256.
/// A template is bound to limits, never to a participant.
pub fn recipe_limits_digest(recipe: &Value) -> Result<String, TemplateError> {
    let Value::Object(map) = recipe else {
        return Err(TemplateError::Config("recipe is not an object".into()));
    };
    let mut m = map.clone();
    for (k, zero) in [("participant", Value::String(String::new())), ("upstream", Value::Null)] {
        if m.contains_key(k) {
            m.insert(k.into(), zero);
        }
    }
    m.remove("run");
    let mut h = Sha256::new();
    h.update(LIMITS_DOMAIN);
    h.update(canonical(&Value::Object(m)).as_bytes());
    Ok(hex::encode(h.finalize()))
}

fn canonical(v: &Value) -> String {
    match v {
        Value::Object(m) => {
            let sorted: BTreeMap<_, _> = m.iter().collect();
            let parts: Vec<String> = sorted
                .into_iter()
                .map(|(k, v)| format!("{}:{}", Value::String(k.clone()), canonical(v)))
                .collect();
            format!("{{{}}}", parts.join(","))
        }
        Value::Array(a) => format!("[{}]", a.iter().map(canonical).collect::<Vec<_>>().join(",")),
        other => other.to_string(),
    }
}

fn is_digest(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

// ---- receipts
// ------------------------------------------------------------------------------------

/// Receipt protocol versions the restart reader and the Witness accept: exactly v1 and v2.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReceiptVersion {
    V1,
    V2,
}

/// `store.rs` restart acceptance for C11: the protocol is exactly v1 or v2; a v1 receipt carries
/// only v1 `Role`/`State` values; v2 adds `template` and `sealing|publishing|parked|binding|
/// retiring`. Anything else blocks (fail closed); historical v1 runs stay readable.
pub fn accept_receipt(
    protocol: &str,
    role: &str,
    state: &str,
) -> Result<ReceiptVersion, TemplateError> {
    let block = |why: String| Err(TemplateError::ReceiptBlocked(why));
    let version = match protocol {
        RECEIPT_V1 => ReceiptVersion::V1,
        RECEIPT_V2 => ReceiptVersion::V2,
        other => return block(format!("protocol {other:?}")),
    };
    let v2 = version == ReceiptVersion::V2;
    if !(V1_ROLES.contains(&role) || v2 && V2_ROLES.contains(&role)) {
        return block(format!("role {role:?} in {protocol}"));
    }
    if !(V1_STATES.contains(&state) || v2 && V2_STATES.contains(&state)) {
        return block(format!("state {state:?} in {protocol}"));
    }
    Ok(version)
}

// ---- pool ----------------------------------------------------------------------------------------

/// A published template's availability.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TemplateState {
    Live,
    /// Left the root list: no new restores; files removed once nothing references it.
    Retiring,
    /// Failed its fd checks or digest at a sweep: refused for restore, reported, never deleted.
    Quarantined,
}

/// One restore admitted against the in-flight bound; give it back with
/// [`WarmPool::parked`] or [`WarmPool::restore_failed`].
#[derive(Debug, PartialEq, Eq)]
#[must_use = "a ticket holds an in-flight slot"]
pub struct RestoreTicket {
    template_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Parked {
    handle: String,
    /// Host monotonic ms when the clone reached restore step 4.
    since_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Slot {
    state: TemplateState,
    parked: VecDeque<Parked>,
    in_flight: u32,
    /// Bound clones whose ownership record is not yet `Stopped`.
    bound: u32,
}

/// The bounded pool. Every parked clone is also a full guest of its recipe in the planner's
/// `agents`; a refill is itself an admission the caller makes before [`WarmPool::begin_restore`].
#[derive(Debug, Clone)]
pub struct WarmPool {
    policy: PoolPolicy,
    slots: BTreeMap<String, Slot>,
    in_flight: u32,
}

impl WarmPool {
    pub fn new(policy: PoolPolicy) -> Self {
        Self { policy, slots: BTreeMap::new(), in_flight: 0 }
    }

    /// A published, verified template becomes restorable.
    pub fn register(&mut self, template_id: &str) {
        self.slots.entry(template_id.to_string()).or_insert(Slot {
            state: TemplateState::Live,
            parked: VecDeque::new(),
            in_flight: 0,
            bound: 0,
        });
    }

    pub fn state(&self, template_id: &str) -> Option<TemplateState> {
        self.slots.get(template_id).map(|s| s.state)
    }

    pub fn parked_count(&self, template_id: &str) -> usize {
        self.slots.get(template_id).map_or(0, |s| s.parked.len())
    }

    /// How many refills to start now: up to `max_warm` parked-or-in-flight per live template,
    /// within the global in-flight bound.
    pub fn refill_wanted(&self, template_id: &str) -> u32 {
        let Some(s) = self.slots.get(template_id) else { return 0 };
        if s.state != TemplateState::Live {
            return 0;
        }
        let have = s.parked.len() as u32 + s.in_flight;
        let room = self.policy.max_restores_in_flight.saturating_sub(self.in_flight);
        self.policy.max_warm.saturating_sub(have).min(room)
    }

    /// Admit one restore (a refill, or on demand when the pool is empty or `max_warm` is 0).
    pub fn begin_restore(&mut self, template_id: &str) -> Result<RestoreTicket, TemplateError> {
        let limit = self.policy.max_restores_in_flight;
        let s = self.slots.get_mut(template_id).ok_or(TemplateError::NoTemplate)?;
        if s.state != TemplateState::Live {
            return Err(TemplateError::Unavailable {
                template_id: template_id.into(),
                state: s.state,
            });
        }
        if self.in_flight >= limit {
            return Err(TemplateError::InFlight);
        }
        s.in_flight += 1;
        self.in_flight += 1;
        Ok(RestoreTicket { template_id: template_id.into() })
    }

    fn finish(&mut self, t: &RestoreTicket) -> &mut Slot {
        self.in_flight -= 1;
        let s = self.slots.get_mut(&t.template_id).expect("ticket for a registered template");
        s.in_flight -= 1;
        s
    }

    /// The restore reached step 4 (facts stream read, parked in `template-wait`). A clone of a
    /// template that started retiring meanwhile is returned for STOP instead of parking.
    pub fn parked(&mut self, t: RestoreTicket, handle: &str, now_ms: u64) -> Option<String> {
        let s = self.finish(&t);
        if s.state != TemplateState::Live {
            return Some(handle.to_string());
        }
        s.parked.push_back(Parked { handle: handle.into(), since_ms: now_ms });
        None
    }

    /// The restore failed (the caller runs the ordinary STOP on its handle).
    pub fn restore_failed(&mut self, t: RestoreTicket) {
        self.finish(&t);
    }

    /// Take the oldest parked clone still inside `max_idle_s` for a bind; it counts as bound
    /// until [`WarmPool::released`].
    pub fn take(&mut self, template_id: &str, now_ms: u64) -> Option<String> {
        let idle = self.policy.max_idle_s.saturating_mul(1000);
        let s = self.slots.get_mut(template_id)?;
        if s.state != TemplateState::Live {
            return None;
        }
        let i = s.parked.iter().position(|p| now_ms.saturating_sub(p.since_ms) < idle)?;
        let p = s.parked.remove(i)?;
        s.bound += 1;
        Some(p.handle)
    }

    /// A bound clone's record reached `Stopped`.
    pub fn released(&mut self, template_id: &str) {
        if let Some(s) = self.slots.get_mut(template_id) {
            s.bound = s.bound.saturating_sub(1);
        }
    }

    /// Parked clones past `max_idle_s`, or whose facts stream shows `done`, leave the pool for
    /// STOP; they are never bound.
    pub fn expire(&mut self, now_ms: u64, done: &BTreeSet<String>) -> Vec<String> {
        let idle = self.policy.max_idle_s.saturating_mul(1000);
        let mut out = Vec::new();
        for s in self.slots.values_mut() {
            s.parked.retain(|p| {
                let keep = now_ms.saturating_sub(p.since_ms) < idle && !done.contains(&p.handle);
                if !keep {
                    out.push(p.handle.clone());
                }
                keep
            });
        }
        out
    }

    /// Helper restart or shutdown: every parked clone is stopped; nothing is rebound.
    pub fn drain_all(&mut self) -> Vec<String> {
        self.slots.values_mut().flat_map(|s| s.parked.drain(..).map(|p| p.handle)).collect()
    }

    /// Retire by build record: `Retiring`, no new restores, parked clones returned for STOP.
    pub fn retire(&mut self, template_id: &str) -> Vec<String> {
        let Some(s) = self.slots.get_mut(template_id) else { return Vec::new() };
        s.state = TemplateState::Retiring;
        s.parked.drain(..).map(|p| p.handle).collect()
    }

    /// Retirement may remove the files once no live restore references the template.
    pub fn retire_ready(&self, template_id: &str) -> bool {
        self.slots.get(template_id).is_some_and(|s| {
            s.state == TemplateState::Retiring &&
                s.parked.is_empty() &&
                s.in_flight == 0 &&
                s.bound == 0
        })
    }

    /// Files removed, read back `Absent`, receipt written: the record is `Stopped`.
    pub fn retired(&mut self, template_id: &str) {
        if self.retire_ready(template_id) {
            self.slots.remove(template_id);
        }
    }

    /// A sweep found the template failing its checks: refused for restore, kept on disk.
    pub fn quarantine(&mut self, template_id: &str) -> Vec<String> {
        let Some(s) = self.slots.get_mut(template_id) else { return Vec::new() };
        if s.state == TemplateState::Live {
            s.state = TemplateState::Quarantined;
        }
        s.parked.drain(..).map(|p| p.handle).collect()
    }
}

/// Published templates whose limits digest left the root list: retire each by its build record.
pub fn to_retire<'a>(
    cfg: &TemplatesConfig,
    published: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> Vec<String> {
    let listed: BTreeSet<_> =
        cfg.templates.iter().map(|t| t.recipe_limits_digest.as_str()).collect();
    published
        .into_iter()
        .filter(|(_, digest)| !listed.contains(digest))
        .map(|(id, _)| id.to_string())
        .collect()
}

/// Restores needed to bring up `agents` guests with `in_flight` concurrent restores (50 agents at 8
/// = seven waves).
pub fn restore_waves(agents: u32, in_flight: u32) -> u32 {
    agents.div_ceil(in_flight.max(1))
}

// ---- observe-only sweep
// --------------------------------------------------------------------------

/// The in-process pass every `recover.sweep_s`: rehash templates, report residue. It never
/// deletes, kills or moves anything; quarantine is applied by the caller to the pool.
#[derive(Debug, Clone)]
pub struct Sweeper {
    every_ms: u64,
    last_ms: Option<u64>,
}

/// One sweep's findings.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SweepReport {
    pub checked: Vec<String>,
    pub quarantined: Vec<(String, String)>,
    /// Directories under `templates/` with a build record but no manifest.
    pub residue: Vec<String>,
    /// Entries no record names: listed, never touched.
    pub foreign: Vec<String>,
}

impl Sweeper {
    pub fn new(policy: RecoverPolicy) -> Self {
        Self { every_ms: policy.sweep_s.saturating_mul(1000), last_ms: None }
    }

    /// At helper start (first call) and then every `sweep_s`.
    pub fn due(&self, now_ms: u64) -> bool {
        self.last_ms.is_none_or(|l| now_ms.saturating_sub(l) >= self.every_ms)
    }

    /// `published` are template ids with a manifest; `entries` everything under `templates/`;
    /// `recorded` the ids some build record names. `check` rehashes one template through its
    /// descriptors (`TemplateStore::verify` with the memory digest).
    pub fn sweep(
        &mut self,
        now_ms: u64,
        published: &BTreeSet<String>,
        entries: &BTreeSet<String>,
        recorded: &BTreeSet<String>,
        mut check: impl FnMut(&str) -> Result<(), String>,
    ) -> SweepReport {
        self.last_ms = Some(now_ms);
        let mut r = SweepReport::default();
        for id in published {
            r.checked.push(id.clone());
            if let Err(why) = check(id) {
                r.quarantined.push((id.clone(), why));
            }
        }
        for e in entries {
            if published.contains(e) {
                continue;
            }
            if recorded.contains(e) {
                r.residue.push(e.clone());
            } else {
                r.foreign.push(e.clone());
            }
        }
        r
    }
}

// ---- recipe bind settings
// ------------------------------------------------------------------------

/// The guest settings keys a template recipe carries (`swarm-init` reads the same keys).
pub const SETTING_BIND_WAIT_S: &str = "bind_wait_s";
pub const SETTING_BIND_RETRY_MS: &str = "bind_retry_ms";

/// A templated recipe's `bind_wait_s`/`bind_retry_ms` (guest defaults 60/250 when absent) must
/// equal the pool policy's, so the guest's deadline and the helper's expiry share one source.
pub fn check_recipe_bind_settings(
    policy: &PoolPolicy,
    settings: &BTreeMap<String, String>,
) -> Result<(), TemplateError> {
    let get = |k: &str, default: u64| -> Result<u64, TemplateError> {
        settings.get(k).map_or(Ok(default), |v| {
            v.parse().map_err(|_| TemplateError::Config(format!("recipe setting {k} {v:?}")))
        })
    };
    let wait = get(SETTING_BIND_WAIT_S, 60)?;
    let retry = get(SETTING_BIND_RETRY_MS, 250)?;
    if wait != policy.bind_wait_s || retry != policy.bind_retry_ms {
        return Err(TemplateError::Config(format!(
            "recipe bind_wait_s {wait}/bind_retry_ms {retry} differ from pool {}/{}",
            policy.bind_wait_s, policy.bind_retry_ms
        )));
    }
    Ok(())
}

// ---- build and restore flows
// ---------------------------------------------------------------------

type Fut<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// A failed flow, with the step; the caller records `Failed` and runs the ordinary STOP.
#[derive(Debug)]
pub enum FlowError {
    Snapshot(SnapshotError),
    /// A policy deadline passed (`seal_wait_s`, `restore_budget_s`, bind).
    Deadline(&'static str),
    /// The VM's own readback refused (source not stopped, cleanup incomplete).
    Readback(String),
}

impl fmt::Display for FlowError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Snapshot(e) => write!(f, "{e}"),
            Self::Deadline(what) => write!(f, "deadline: {what}"),
            Self::Readback(why) => write!(f, "readback: {why}"),
        }
    }
}

impl std::error::Error for FlowError {}

impl From<SnapshotError> for FlowError {
    fn from(e: SnapshotError) -> Self {
        Self::Snapshot(e)
    }
}

/// A root-initiated template VM (role `template`) as the build sees it. `kill` stops the VMM and
/// drains its cgroup but keeps the jail (the outputs are in it); `cleanup` is the ordinary STOP.
pub trait TemplateVm: Send + Sync {
    fn api(&self) -> Api;
    fn vm_id(&self) -> String;
    fn jail_root(&self) -> PathBuf;
    /// Where the outputs are after `kill` (the jail, or a root staging directory on the same
    /// filesystem they were hard-linked into before the jail was removed).
    fn outputs_dir(&self) -> PathBuf {
        self.jail_root()
    }
    fn free_bytes(&self) -> std::io::Result<u64>;
    /// The guest kernel the VM booted (root-sealed copy), probed for VMGenID support.
    fn kernel_image(&self) -> PathBuf;
    /// The guest's `sealed` fact, read from its facts stream.
    fn sealed(&self) -> Fut<'_, Result<Sealed, String>>;
    fn kill(&self) -> Fut<'_, Result<crate::protocol::HostReadback, String>>;
    /// After `kill`, before publication: fill what only the stopped outputs can tell (the VMM
    /// uid that owns them, `snapshot_data_version`).
    fn finish_inputs<'a>(&'a self, _inputs: &'a mut BuildInputs) -> Fut<'a, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }
    fn cleanup(&self) -> Fut<'_, Result<crate::protocol::HostReadback, String>>;
}

/// Step 8's attestation from the helper's own readback: the VMM gone, its cgroup removed, no
/// process of its uid, tasks drained. The jail is removed after publication by `cleanup`.
pub fn source_stopped(r: &crate::protocol::HostReadback) -> Result<SourceStopped, FlowError> {
    let ok = r.vmm_gone && r.cgroup_removed && r.uid_processes_gone && r.tasks_drained;
    SourceStopped::attest(ok).map_err(FlowError::from)
}

async fn within<T>(
    limit: Duration,
    what: &'static str,
    f: impl Future<Output = Result<T, FlowError>>,
) -> Result<T, FlowError> {
    tokio::time::timeout(limit, f).await.map_err(|_| FlowError::Deadline(what))?
}

/// Build one listed template (§1 steps 3–12) on a started, read-back template VM. Waits at most
/// `seal_wait_s` for the seal; any failure leaves the VM to the caller's STOP. The source's full
/// cleanup must read back complete before the manifest is returned.
pub async fn build_template(
    vm: &dyn TemplateVm,
    store: &TemplateStore,
    policy: &PoolPolicy,
    template_id: &str,
    mut inputs: BuildInputs,
) -> Result<TemplateManifest, FlowError> {
    // The guest seals within its own bind window; a template that never seals is a failed build.
    let boot = Duration::from_secs(policy.bind_wait_s);
    let sealed = within(boot, "bind_wait_s (seal)", async {
        vm.sealed().await.map_err(|e| FlowError::Readback(format!("sealed: {e}")))
    })
    .await?;
    snapshot::check_sealed(&sealed)?;
    // `seal_wait_s` bounds seal → pause: every clone has already spent this much of its
    // `bind_wait_s` when it resumes (guest CLOCK_MONOTONIC continues from the seal).
    let api = vm.api();
    let seal = Duration::from_secs(policy.seal_wait_s);
    let (version, jail) = within(seal, "seal_wait_s", async {
        let version = api.version().await?;
        snapshot::probe_vmgenid(&version, &vm.kernel_image())?;
        let guest_memory = inputs.guest_memory_bytes;
        snapshot::check_free_space(
            vm.free_bytes().map_err(|e| FlowError::Readback(format!("statvfs: {e}")))?,
            guest_memory,
        )?;
        api.pause(&vm.vm_id()).await?;
        Ok((version, vm.jail_root()))
    })
    .await?;
    snapshot::refuse_preexisting(&jail)?;
    api.create_full().await?;
    let killed = vm.kill().await.map_err(FlowError::Readback)?;
    let stopped = source_stopped(&killed)?;
    let jail = vm.outputs_dir();
    inputs.sealed = sealed;
    inputs.vmm_version = version;
    vm.finish_inputs(&mut inputs).await.map_err(FlowError::Readback)?;
    let store = store.clone();
    let id = template_id.to_string();
    let manifest = tokio::task::spawn_blocking(move || store.publish(stopped, &jail, &id, &inputs))
        .await
        .map_err(|e| FlowError::Readback(format!("publish task: {e}")))??;
    let done = vm.cleanup().await.map_err(FlowError::Readback)?;
    if !done.complete() {
        return Err(FlowError::Readback("source cleanup incomplete".into()));
    }
    Ok(manifest)
}

/// [`build_template`] under its durable ownership record (written by the caller before the VM
/// was dispatched): on success or failure the source's full cleanup must read back complete
/// before the record is cleared; otherwise the record stays for `recover`.
#[allow(clippy::too_many_arguments)]
pub async fn build_recorded(
    roots: &crate::ownership::Roots,
    record: &crate::ownership::OwnershipRecord,
    vm: &dyn TemplateVm,
    store: &TemplateStore,
    policy: &PoolPolicy,
    template_id: &str,
    inputs: BuildInputs,
) -> Result<TemplateManifest, FlowError> {
    let built = build_template(vm, store, policy, template_id, inputs).await;
    let cleaned = vm.cleanup().await.map_err(FlowError::Readback);
    let complete = cleaned.as_ref().is_ok_and(crate::protocol::HostReadback::complete);
    if complete {
        crate::ownership::remove(roots, &record.id)
            .map_err(|e| FlowError::Readback(format!("ownership record: {e}")))?;
    }
    let manifest = built?;
    if !complete {
        return Err(FlowError::Readback(
            "template source cleanup incomplete; its ownership record stays for recover".into(),
        ));
    }
    Ok(manifest)
}

/// What a restore produced, for the ownership record and the facts gate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Restored {
    pub manifest_digest: String,
    pub memory_rehashed: bool,
    /// The wall clock sent in `RestoreBind`; the `bound` fact is checked against it.
    pub bind_realtime_s: i64,
}

/// A clone's VMM, launched by the caller into the staged jail with an API socket.
pub struct Launched {
    pub api: Api,
    pub vm_id: String,
}

/// Restore steps 1–5 (§2): verify and stage (copy from descriptors), launch, `/snapshot/load` +
/// `Running` readback, all within `restore_budget_s`; then the one `RestoreBind` on the jail's
/// `v.sock_4003`, waiting at most four `bind_retry_ms` intervals plus 1 s. Every failure is a
/// failed restore: the caller runs the ordinary STOP and the template is untouched.
#[allow(clippy::too_many_arguments)]
pub async fn restore_clone<L>(
    store: &TemplateStore,
    template_id: &str,
    expect: &RestoreExpect,
    policy: &PoolPolicy,
    jail_root: &Path,
    kernel: &Path,
    launch: L,
    agent: &str,
    settings: BTreeMap<String, String>,
) -> Result<Restored, FlowError>
where
    L: Future<Output = Result<Launched, String>>,
{
    let budget = Duration::from_secs(policy.restore_budget_s);
    let (manifest_digest, memory_rehashed) = within(budget, "restore_budget_s", async {
        let store = store.clone();
        let id = template_id.to_string();
        let owned = expect.clone();
        let jail = jail_root.to_path_buf();
        let verify = policy.verify_memory_digest;
        let (digest, rehashed) = tokio::task::spawn_blocking(move || {
            let mut v = store.verify(&id, &owned, verify)?;
            v.stage(&jail)?;
            Ok::<_, SnapshotError>((v.manifest_digest.clone(), v.memory_rehashed))
        })
        .await
        .map_err(|e| FlowError::Readback(format!("stage task: {e}")))??;
        let l = launch.await.map_err(FlowError::Readback)?;
        // VMGenID must work on this VMM and guest kernel before the clone runs at all.
        let version = l.api.version().await?;
        if version != expect.vmm_version {
            return Err(FlowError::Readback(format!("clone VMM {version} differs")));
        }
        snapshot::probe_vmgenid(&version, kernel)?;
        l.api.load_and_resume(&l.vm_id).await?;
        Ok((digest, rehashed))
    })
    .await?;
    let socket = snapshot::bind_socket(jail_root);
    let listener = tokio::net::UnixListener::bind(&socket).map_err(|e| {
        FlowError::Snapshot(SnapshotError::Io { step: snapshot::Step::Bind, source: e })
    })?;
    let bind = RestoreBind::new(agent, settings)?;
    let bind_realtime_s = bind.realtime_s();
    let wait = Duration::from_millis(policy.bind_retry_ms.saturating_mul(4).saturating_add(1000));
    snapshot::serve_bind(&listener, bind, wait).await?;
    drop(listener);
    let _gone = std::fs::remove_file(&socket);
    Ok(Restored { manifest_digest, memory_rehashed, bind_realtime_s })
}

/// Retire one template by its build record once nothing references it: remove the files by
/// recorded path and read back `Absent`. Returns false while references remain.
pub fn retire_template(
    pool: &mut WarmPool,
    store: &TemplateStore,
    template_id: &str,
) -> Result<bool, FlowError> {
    if !pool.retire_ready(template_id) {
        return Ok(false);
    }
    store.remove(template_id)?;
    pool.retired(template_id);
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn d(c: char) -> String {
        c.to_string().repeat(64)
    }

    fn entry(c: char) -> TemplateEntry {
        TemplateEntry {
            recipe_limits_digest: d(c),
            image_digest: d('1'),
            kernel_digest: d('2'),
            vmm_digest: d('3'),
            jailer_digest: d('4'),
        }
    }

    fn cfg() -> TemplatesConfig {
        TemplatesConfig {
            templates: vec![entry('a'), entry('b')],
            pool: PoolPolicy::default(),
            recover: RecoverPolicy::default(),
        }
    }

    /// The valid shape: one template per run (C8 charges one `template_store`).
    fn cfg1() -> TemplatesConfig {
        TemplatesConfig { templates: vec![entry('a')], ..cfg() }
    }

    #[test]
    fn config_defaults_validate_and_parse_strictly() {
        cfg1().validate().unwrap();
        assert!(cfg().validate().is_err(), "at most one template per run");
        let v = json!({"templates": [entry('a')]});
        let c: TemplatesConfig = serde_json::from_value(v).unwrap();
        assert_eq!(c.pool.max_warm, 2);
        assert_eq!(c.pool.bind_wait_s, 60);
        assert_eq!(c.pool.bind_retry_ms, 250);
        assert_eq!(c.recover.sweep_s, 300);
        assert!(c.pool.verify_memory_digest);
        let v = json!({"templates": [], "pool": {"max_warm": 1, "surprise": 1}});
        assert!(serde_json::from_value::<TemplatesConfig>(v).is_err());
        let mut e = serde_json::to_value(entry('a')).unwrap();
        e["template_id"] = json!("x");
        assert!(serde_json::from_value::<TemplateEntry>(e).is_err(), "no client-named ids");
    }

    #[test]
    fn pool_idle_must_end_before_the_guest_bind_wait() {
        let mut c = cfg1();
        // 60 - (10 + 15) = 35: 34 passes, 35 refuses.
        c.pool.max_idle_s = 34;
        c.validate().unwrap();
        c.pool.max_idle_s = 35;
        assert!(matches!(c.validate(), Err(TemplateError::Config(_))));
        c.pool.max_idle_s = 0;
        c.pool.seal_wait_s = 60;
        assert!(c.validate().is_err(), "no room at all");
        let mut c = cfg1();
        c.pool.max_restores_in_flight = 9;
        assert!(c.validate().is_err());
        let mut c = cfg1();
        c.templates.push(entry('a'));
        assert!(c.validate().is_err(), "one template per limits digest");
        let mut c = cfg1();
        c.templates[0].vmm_digest = "ABC".into();
        assert!(c.validate().is_err());
        let mut c = cfg1();
        c.recover.sweep_s = 0;
        assert!(c.validate().is_err());
    }

    #[test]
    fn warm_resolves_by_limits_digest_only() {
        let c = cfg();
        assert_eq!(c.resolve(&d('a'), false), Ok(None));
        assert_eq!(c.resolve(&d('b'), true).unwrap().unwrap().recipe_limits_digest, d('b'));
        assert_eq!(c.resolve(&d('c'), true), Err(TemplateError::NoTemplate));
        assert_eq!(c.resolve(&d('c'), false), Ok(None), "cold never needs a template");
    }

    #[test]
    fn limits_digest_ignores_identity_slot_and_run_only() {
        let r = json!({"participant": "local/agent-1", "role": "agent", "cpus": 1,
            "memory_mib": 512, "settings": {"episodes": "3"},
            "upstream": {"path": "/run/a.sock", "uid": 1}, "run": "r1"});
        let mut other = r.clone();
        other["participant"] = json!("local/agent-2");
        other["upstream"] = json!({"path": "/run/b.sock", "uid": 2});
        other["run"] = json!("r2");
        let a = recipe_limits_digest(&r).unwrap();
        assert_eq!(a, recipe_limits_digest(&other).unwrap());
        let mut more = r;
        more["memory_mib"] = json!(1024);
        assert_ne!(a, recipe_limits_digest(&more).unwrap());
        // Key order never matters.
        let reordered: Value = serde_json::from_str(
            r#"{"settings":{"episodes":"3"},"memory_mib":512,"cpus":1,"role":"agent",
               "participant":"x","upstream":null}"#,
        )
        .unwrap();
        assert_eq!(a, recipe_limits_digest(&reordered).unwrap());
        assert!(recipe_limits_digest(&json!([1])).is_err());
    }

    #[test]
    fn host_file_charges() {
        let c = cfg();
        let charge = c.template_store_charge(|_| Some(512 << 20)).unwrap();
        assert_eq!(charge.len(), 2);
        assert!(charge
            .iter()
            .all(|h| h.name == "template_store" && h.bytes == (512 << 20) + (16 << 20)));
        assert!(c.template_store_charge(|_| None).is_err());
        let [m, s] = clone_charge(512 << 20);
        assert_eq!(
            (m.name, m.bytes, s.name, s.bytes),
            ("snapshot_memory", 512 << 20, "snapshot_state", 16 << 20)
        );
    }

    #[test]
    fn receipts_accept_exactly_v1_and_v2() {
        assert_eq!(accept_receipt(RECEIPT_V1, "agent", "running"), Ok(ReceiptVersion::V1));
        assert_eq!(accept_receipt(RECEIPT_V2, "agent", "running"), Ok(ReceiptVersion::V2));
        assert_eq!(accept_receipt(RECEIPT_V2, "template", "sealing"), Ok(ReceiptVersion::V2));
        assert_eq!(accept_receipt(RECEIPT_V2, "agent", "parked"), Ok(ReceiptVersion::V2));
        for (p, r, s) in [
            (RECEIPT_V1, "template", "running"),
            (RECEIPT_V1, "agent", "parked"),
            (RECEIPT_V1, "agent", "retiring"),
            ("openswarm.lifecycle.receipt.v3", "agent", "running"),
            ("", "agent", "running"),
            (RECEIPT_V2, "service", "running"),
            (RECEIPT_V2, "agent", "paused"),
        ] {
            assert!(
                matches!(accept_receipt(p, r, s), Err(TemplateError::ReceiptBlocked(_))),
                "{p} {r} {s}"
            );
        }
    }

    #[test]
    fn pool_refill_park_take_and_bounds() {
        let mut p = WarmPool::new(PoolPolicy::default());
        p.register("t1");
        assert_eq!(p.refill_wanted("t1"), 2);
        let a = p.begin_restore("t1").unwrap();
        assert_eq!(p.refill_wanted("t1"), 1, "in flight counts toward max_warm");
        let b = p.begin_restore("t1").unwrap();
        assert_eq!(p.refill_wanted("t1"), 0);
        assert_eq!(p.parked(a, "h1", 0), None);
        p.restore_failed(b);
        assert_eq!(p.refill_wanted("t1"), 1);
        assert_eq!(p.take("t1", 1_000), Some("h1".into()));
        assert_eq!(p.take("t1", 1_000), None, "empty pool: the caller restores on demand");
        assert!(p.take("nope", 0).is_none());
        // The global in-flight bound.
        let mut p = WarmPool::new(PoolPolicy { max_warm: 0, ..PoolPolicy::default() });
        p.register("t1");
        assert_eq!(p.refill_wanted("t1"), 0, "max_warm 0: on demand only");
        let tickets: Vec<_> = (0..8).map(|_| p.begin_restore("t1").unwrap()).collect();
        assert_eq!(p.begin_restore("t1"), Err(TemplateError::InFlight));
        for t in tickets {
            p.restore_failed(t);
        }
        assert!(p.begin_restore("t1").is_ok());
        assert_eq!(p.begin_restore("unknown"), Err(TemplateError::NoTemplate));
    }

    #[test]
    fn idle_or_done_parked_clones_are_stopped_never_bound() {
        let mut p = WarmPool::new(PoolPolicy::default());
        p.register("t1");
        let a = p.begin_restore("t1").unwrap();
        let b = p.begin_restore("t1").unwrap();
        assert_eq!(p.parked(a, "old", 0), None);
        assert_eq!(p.parked(b, "done", 20_000), None);
        assert_eq!(p.take("t1", 30_000), Some("done".into()), "old is past 30 s, skipped");
        p.released("t1");
        let a = p.begin_restore("t1").unwrap();
        assert_eq!(p.parked(a, "dead", 30_000), None);
        let stop = p.expire(31_000, &BTreeSet::from(["dead".to_string()]));
        assert_eq!(stop, ["old", "dead"]);
        assert_eq!(p.parked_count("t1"), 0);
        let a = p.begin_restore("t1").unwrap();
        assert_eq!(p.parked(a, "x", 0), None);
        assert_eq!(p.drain_all(), ["x"], "restart stops every parked guest");
    }

    #[test]
    fn retirement_waits_for_every_reference() {
        let c = cfg();
        let published = [("t-a", d('a').leak() as &str), ("t-z", d('z').leak() as &str)];
        assert_eq!(to_retire(&c, published), ["t-z"]);
        let mut p = WarmPool::new(PoolPolicy::default());
        p.register("t-z");
        let a = p.begin_restore("t-z").unwrap();
        let b = p.begin_restore("t-z").unwrap();
        assert_eq!(p.parked(a, "parked", 0), None);
        let mut p2 = p.clone();
        assert_eq!(p2.take("t-z", 0), Some("parked".into()));
        assert_eq!(p2.retire("t-z"), Vec::<String>::new());
        assert!(!p2.retire_ready("t-z"), "a bound clone and an in-flight restore reference it");
        assert_eq!(p.retire("t-z"), ["parked"]);
        assert_eq!(p.state("t-z"), Some(TemplateState::Retiring));
        assert!(matches!(p.begin_restore("t-z"), Err(TemplateError::Unavailable { .. })));
        assert!(!p.retire_ready("t-z"));
        assert_eq!(p.parked(b, "late", 5), Some("late".into()), "a late clone is stopped");
        assert!(p.retire_ready("t-z"));
        p.retired("t-z");
        assert_eq!(p.state("t-z"), None);
    }

    #[test]
    fn sweep_is_observe_only_and_classifies() {
        let mut s = Sweeper::new(RecoverPolicy::default());
        assert!(s.due(0));
        let published = BTreeSet::from(["good".to_string(), "bad".to_string()]);
        let entries = BTreeSet::from([
            "good".to_string(),
            "bad".to_string(),
            "half".to_string(),
            "alien".to_string(),
        ]);
        let recorded = BTreeSet::from(["good".to_string(), "bad".to_string(), "half".to_string()]);
        let r = s.sweep(0, &published, &entries, &recorded, |id| {
            if id == "bad" {
                Err("memory digest".into())
            } else {
                Ok(())
            }
        });
        assert_eq!(r.checked, ["bad", "good"]);
        assert_eq!(r.quarantined, [("bad".to_string(), "memory digest".to_string())]);
        assert_eq!(r.residue, ["half"]);
        assert_eq!(r.foreign, ["alien"]);
        assert!(!s.due(299_999));
        assert!(s.due(300_000));
        let mut p = WarmPool::new(PoolPolicy::default());
        p.register("bad");
        let t = p.begin_restore("bad").unwrap();
        assert_eq!(p.parked(t, "h", 0), None);
        assert_eq!(p.quarantine("bad"), ["h"]);
        assert!(p.begin_restore("bad").is_err());
    }

    /// A fake Firecracker API answering each connection from `replies` in order.
    fn fake_api(path: PathBuf, replies: Vec<(u16, &'static str)>) -> tokio::task::JoinHandle<()> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let l = tokio::net::UnixListener::bind(&path).unwrap();
        tokio::spawn(async move {
            for (status, body) in replies {
                let (mut s, _) = l.accept().await.unwrap();
                let mut got = Vec::new();
                let mut buf = [0u8; 4096];
                loop {
                    let n = s.read(&mut buf).await.unwrap();
                    got.extend_from_slice(&buf[..n]);
                    let t = String::from_utf8_lossy(&got).to_string();
                    if let Some(i) = t.find("\r\n\r\n") {
                        let len: usize = t
                            .lines()
                            .find_map(|l| l.strip_prefix("Content-Length: "))
                            .map_or(0, |v| v.trim().parse().unwrap());
                        if got.len() >= i + 4 + len {
                            break;
                        }
                    }
                    if n == 0 {
                        break;
                    }
                }
                let r =
                    format!("HTTP/1.1 {status} X\r\nContent-Length: {}\r\n\r\n{body}", body.len());
                s.write_all(r.as_bytes()).await.unwrap();
            }
        })
    }

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "os-tpl-{tag}-{}-{}",
            std::process::id(),
            rand::random::<u32>()
        ));
        std::fs::create_dir(&d).unwrap();
        d
    }

    fn readback(all: bool) -> crate::protocol::HostReadback {
        crate::protocol::HostReadback {
            vmm_gone: true,
            cgroup_removed: true,
            jail_removed: all,
            namespace_removed: all,
            uid_claim_released: all,
            uid_processes_gone: true,
            tasks_drained: true,
            transient_files_removed: all,
        }
    }

    struct FakeVm {
        jail: PathBuf,
        kernel: PathBuf,
        sock: PathBuf,
        sealed: Option<Sealed>,
        mem: usize,
        cleaned: std::sync::atomic::AtomicUsize,
        incomplete: bool,
    }

    impl TemplateVm for FakeVm {
        fn api(&self) -> Api {
            Api::new(&self.sock)
        }
        fn vm_id(&self) -> String {
            "vm-t".into()
        }
        fn jail_root(&self) -> PathBuf {
            self.jail.clone()
        }
        fn free_bytes(&self) -> std::io::Result<u64> {
            Ok(u64::MAX / 4)
        }
        fn kernel_image(&self) -> PathBuf {
            self.kernel.clone()
        }
        fn sealed(&self) -> Fut<'_, Result<Sealed, String>> {
            Box::pin(async move {
                match self.sealed {
                    Some(s) => Ok(s),
                    None => std::future::pending().await,
                }
            })
        }
        fn kill(&self) -> Fut<'_, Result<crate::protocol::HostReadback, String>> {
            // What /snapshot/create would have written, owned by the (test) VMM uid.
            std::fs::write(self.jail.join(snapshot::STATE_FILE), b"state").unwrap();
            std::fs::write(self.jail.join(snapshot::MEMORY_FILE), vec![3u8; self.mem]).unwrap();
            Box::pin(async { Ok(readback(false)) })
        }
        fn cleanup(&self) -> Fut<'_, Result<crate::protocol::HostReadback, String>> {
            self.cleaned.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let complete = !self.incomplete;
            Box::pin(async move { Ok(readback(complete)) })
        }
    }

    fn kernel(base: &Path, vmgenid: bool) -> PathBuf {
        let p = base.join(if vmgenid { "vmlinux" } else { "vmlinux-nogen" });
        let body: &[u8] = if vmgenid { b"....VMGENCTR...." } else { b"................" };
        if !p.exists() {
            std::fs::write(&p, body).unwrap();
        }
        p
    }

    fn sealed_ok() -> Sealed {
        Sealed {
            cohort_empty: true,
            no_workload_started: true,
            vmgenid_bound: true,
            vmfork_notifications: 0,
            facts_reset: true,
        }
    }

    fn uid_gid(p: &Path) -> (u32, u32) {
        use std::os::unix::fs::MetadataExt;
        let m = std::fs::metadata(p).unwrap();
        (m.uid(), m.gid())
    }

    fn build_inputs(base: &Path, mem: u64) -> BuildInputs {
        BuildInputs {
            image_digest: d('1'),
            kernel_digest: d('2'),
            vmm_digest: d('3'),
            jailer_digest: d('4'),
            vmm_version: String::new(),
            snapshot_data_version: "v7".into(),
            recipe_limits_digest: d('a'),
            launches_digest: d('5'),
            guest_cid: 3,
            guest_memory_bytes: mem,
            vmm_uid: uid_gid(base).0,
            host: snapshot::HostBinding { kernel_release: "k".into(), cpu_model: "c".into() },
            sealed: sealed_ok(),
            build_record: "rec".into(),
            built_at: "t".into(),
        }
    }

    async fn built(base: &Path) -> (TemplateStore, String) {
        let jail = base.join("jail");
        std::fs::create_dir(&jail).unwrap();
        let sock = base.join("api.sock");
        let api = fake_api(
            sock.clone(),
            vec![
                (200, r#"{"firecracker_version":"1.17.0"}"#),
                (204, ""),
                (200, r#"{"id":"vm-t","state":"Paused"}"#),
                (204, ""),
            ],
        );
        let (uid, gid) = uid_gid(base);
        let store = TemplateStore::owned_by(base.join("templates"), uid, gid, gid);
        let kernel = kernel(base, true);
        let vm = FakeVm {
            jail,
            kernel,
            sock,
            sealed: Some(sealed_ok()),
            mem: 4096,
            cleaned: Default::default(),
            incomplete: false,
        };
        let id = snapshot::new_template_id().unwrap();
        let m = build_template(&vm, &store, &PoolPolicy::default(), &id, build_inputs(base, 4096))
            .await
            .unwrap();
        assert_eq!(m.vmm_version, "1.17.0");
        api.await.unwrap();
        (store, id)
    }

    #[tokio::test]
    async fn build_then_restore_and_bind_once() {
        let base = tmp("flow");
        let (store, id) = built(&base).await;
        let clone = base.join("clone");
        std::fs::create_dir(&clone).unwrap();
        let sock = base.join("clone-api.sock");
        let api = fake_api(
            sock.clone(),
            vec![
                (200, r#"{"firecracker_version":"1.17.0"}"#),
                (204, ""),
                (200, r#"{"id":"vm-c","state":"Running"}"#),
            ],
        );
        let expect = RestoreExpect {
            vmm_digest: d('3'),
            vmm_version: "1.17.0".into(),
            recipe_limits_digest: d('a'),
            host: snapshot::HostBinding { kernel_release: "k".into(), cpu_model: "c".into() },
        };
        let bind_path = snapshot::bind_socket(&clone);
        // The parked guest: redial every few ms until the listener answers, read to EOF.
        let guest = tokio::spawn(async move {
            use tokio::io::AsyncReadExt;
            loop {
                if let Ok(mut s) = tokio::net::UnixStream::connect(&bind_path).await {
                    let mut all = Vec::new();
                    s.read_to_end(&mut all).await.unwrap();
                    return all;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        });
        let launch = async { Ok(Launched { api: Api::new(&sock), vm_id: "vm-c".into() }) };
        let r = restore_clone(
            &store,
            &id,
            &expect,
            &PoolPolicy::default(),
            &clone,
            &kernel(&base, true),
            launch,
            "local/agent-1",
            BTreeMap::new(),
        )
        .await
        .unwrap();
        assert!(r.memory_rehashed);
        let frame = guest.await.unwrap();
        let n = u32::from_be_bytes(frame[..4].try_into().unwrap()) as usize;
        assert_eq!(frame.len(), 4 + n, "exactly one message");
        assert!(!snapshot::bind_socket(&clone).exists(), "bind listener gone after one message");
        api.await.unwrap();
        // The template is untouched and still verifies.
        assert!(store.verify(&id, &expect, true).is_ok());
        // A second restore into the same jail is refused (staging is exclusive).
        let launch = async { Err::<Launched, _>("unused".to_string()) };
        let again = restore_clone(
            &store,
            &id,
            &expect,
            &PoolPolicy::default(),
            &clone,
            &kernel(&base, true),
            launch,
            "a",
            BTreeMap::new(),
        )
        .await;
        assert!(again.is_err());
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[tokio::test]
    async fn seal_wait_and_restore_budget_are_real_deadlines() {
        let base = tmp("dl");
        let jail = base.join("jail0");
        std::fs::create_dir(&jail).unwrap();
        let (uid, gid) = uid_gid(&base);
        let store = TemplateStore::owned_by(base.join("templates"), uid, gid, gid);
        let vm = FakeVm {
            jail,
            kernel: kernel(&base, true),
            sock: base.join("none.sock"),
            sealed: None,
            mem: 8,
            cleaned: Default::default(),
            incomplete: false,
        };
        let policy = PoolPolicy { bind_wait_s: 0, ..PoolPolicy::default() };
        let r = build_template(
            &vm,
            &store,
            &policy,
            &snapshot::new_template_id().unwrap(),
            build_inputs(&base, 8),
        )
        .await;
        assert!(matches!(r, Err(FlowError::Deadline("bind_wait_s (seal)"))), "{r:?}");
        let (store, id) = built(&base).await;
        let clone = base.join("slow");
        std::fs::create_dir(&clone).unwrap();
        let expect = RestoreExpect {
            vmm_digest: d('3'),
            vmm_version: "1.17.0".into(),
            recipe_limits_digest: d('a'),
            host: snapshot::HostBinding { kernel_release: "k".into(), cpu_model: "c".into() },
        };
        let policy = PoolPolicy { restore_budget_s: 0, ..PoolPolicy::default() };
        let launch = std::future::pending::<Result<Launched, String>>();
        let r = restore_clone(
            &store,
            &id,
            &expect,
            &policy,
            &clone,
            &kernel(&base, true),
            launch,
            "a",
            BTreeMap::new(),
        )
        .await;
        assert!(matches!(r, Err(FlowError::Deadline("restore_budget_s"))), "{r:?}");
        // The detached staging copy may still be finishing; the caller's STOP owns the jail.
        tokio::time::sleep(Duration::from_millis(300)).await;
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[tokio::test]
    async fn restore_refuses_a_guest_kernel_without_vmgenid_before_load() {
        let base = tmp("nogen");
        let (store, id) = built(&base).await;
        let clone = base.join("c");
        std::fs::create_dir(&clone).unwrap();
        let sock = base.join("c-api.sock");
        // Only the version reply: a load must never be issued.
        let api = fake_api(sock.clone(), vec![(200, r#"{"firecracker_version":"1.17.0"}"#)]);
        let expect = RestoreExpect {
            vmm_digest: d('3'),
            vmm_version: "1.17.0".into(),
            recipe_limits_digest: d('a'),
            host: snapshot::HostBinding { kernel_release: "k".into(), cpu_model: "c".into() },
        };
        let launch = async { Ok(Launched { api: Api::new(&sock), vm_id: "vm-c".into() }) };
        let r = restore_clone(
            &store,
            &id,
            &expect,
            &PoolPolicy::default(),
            &clone,
            &kernel(&base, false),
            launch,
            "a",
            BTreeMap::new(),
        )
        .await;
        assert!(
            matches!(
                r,
                Err(FlowError::Snapshot(SnapshotError::Refused { step: snapshot::Step::Seal, .. }))
            ),
            "{r:?}"
        );
        api.await.unwrap();
        std::fs::remove_dir_all(&base).unwrap();
    }

    fn own_roots(base: &Path) -> crate::ownership::Roots {
        for d in ["rec", "j/firecracker", "cg", "ns", "cl/uids", "pr"] {
            std::fs::create_dir_all(base.join(d)).unwrap();
        }
        crate::ownership::Roots {
            records: base.join("rec"),
            jail_base: base.join("j"),
            cgroup_parent: base.join("cg"),
            netns_dir: base.join("ns"),
            claim_base: base.join("cl"),
            proc_root: base.join("pr"),
            ip: None,
        }
    }

    fn template_record(id: &str) -> crate::ownership::OwnershipRecord {
        crate::ownership::OwnershipRecord {
            version: crate::ownership::RECORD_VERSION.into(),
            id: id.into(),
            kind: crate::ownership::OwnedKind::Template,
            template_id: None,
            dirs: Vec::new(),
        }
    }

    /// Interrupt/failure during a template build: the source is STOPped and, once its readback
    /// is complete, its record is cleared; an incomplete readback keeps the record for recover.
    #[tokio::test]
    async fn build_failures_stop_the_source_and_clear_only_attested_records() {
        let base = tmp("bfail");
        let roots = own_roots(&base);
        let (uid, gid) = uid_gid(&base);
        let store = TemplateStore::owned_by(base.join("templates"), uid, gid, gid);
        // 1. Interrupted before the seal (the guest never seals within its bind window).
        let rec = template_record("os-tpl-a");
        crate::ownership::write(&roots, &rec).unwrap();
        let vm = FakeVm {
            jail: base.join("ja"),
            kernel: kernel(&base, true),
            sock: base.join("none.sock"),
            sealed: None,
            mem: 8,
            cleaned: Default::default(),
            incomplete: false,
        };
        std::fs::create_dir(&vm.jail).unwrap();
        let policy = PoolPolicy { bind_wait_s: 0, ..PoolPolicy::default() };
        let id = snapshot::new_template_id().unwrap();
        let r =
            build_recorded(&roots, &rec, &vm, &store, &policy, &id, build_inputs(&base, 8)).await;
        assert!(matches!(r, Err(FlowError::Deadline(_))), "{r:?}");
        assert_eq!(vm.cleaned.load(std::sync::atomic::Ordering::SeqCst), 1, "source stopped");
        assert!(crate::ownership::list(&roots).unwrap().0.is_empty(), "record cleared");
        // 2. The VMM refuses /snapshot/create mid-build.
        let rec = template_record("os-tpl-b");
        crate::ownership::write(&roots, &rec).unwrap();
        let sock = base.join("b.sock");
        let api = fake_api(
            sock.clone(),
            vec![
                (200, r#"{"firecracker_version":"1.17.0"}"#),
                (204, ""),
                (200, r#"{"id":"vm-t","state":"Paused"}"#),
                (400, r#"{"fault_message":"no"}"#),
            ],
        );
        let vm = FakeVm {
            jail: base.join("jb"),
            kernel: kernel(&base, true),
            sock,
            sealed: Some(sealed_ok()),
            mem: 8,
            cleaned: Default::default(),
            incomplete: false,
        };
        std::fs::create_dir(&vm.jail).unwrap();
        let r = build_recorded(
            &roots,
            &rec,
            &vm,
            &store,
            &PoolPolicy::default(),
            &snapshot::new_template_id().unwrap(),
            build_inputs(&base, 8),
        )
        .await;
        assert!(matches!(r, Err(FlowError::Snapshot(SnapshotError::Api { status: 400, .. }))));
        assert_eq!(vm.cleaned.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(crate::ownership::list(&roots).unwrap().0.is_empty());
        assert!(store.list().unwrap().is_empty(), "no template published");
        api.await.unwrap();
        // 3. Cleanup that does not read back complete keeps the record.
        let rec = template_record("os-tpl-c");
        crate::ownership::write(&roots, &rec).unwrap();
        let vm = FakeVm {
            jail: base.join("jc"),
            kernel: kernel(&base, true),
            sock: base.join("none.sock"),
            sealed: None,
            mem: 8,
            cleaned: Default::default(),
            incomplete: true,
        };
        std::fs::create_dir(&vm.jail).unwrap();
        let r = build_recorded(
            &roots,
            &rec,
            &vm,
            &store,
            &policy,
            &snapshot::new_template_id().unwrap(),
            build_inputs(&base, 8),
        )
        .await;
        assert!(r.is_err());
        assert_eq!(crate::ownership::list(&roots).unwrap().0.len(), 1, "kept for recover");
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn source_attestation_uses_the_host_readback() {
        assert!(source_stopped(&readback(false)).is_ok());
        let mut r = readback(true);
        r.uid_processes_gone = false;
        assert!(source_stopped(&r).is_err());
        let mut r = readback(true);
        r.vmm_gone = false;
        assert!(source_stopped(&r).is_err());
    }

    #[test]
    fn recipe_bind_settings_must_match_the_pool() {
        let p = PoolPolicy::default();
        assert!(check_recipe_bind_settings(&p, &BTreeMap::new()).is_ok());
        let s = BTreeMap::from([(SETTING_BIND_WAIT_S.to_string(), "90".to_string())]);
        assert!(check_recipe_bind_settings(&p, &s).is_err());
        let s = BTreeMap::from([(SETTING_BIND_RETRY_MS.to_string(), "x".to_string())]);
        assert!(check_recipe_bind_settings(&p, &s).is_err());
    }

    #[test]
    fn fifty_agents_at_eight_in_flight_is_seven_waves() {
        assert_eq!(restore_waves(50, MAX_RESTORES_IN_FLIGHT), 7);
        assert_eq!(restore_waves(2, 8), 1);
        assert_eq!(restore_waves(0, 8), 0);
    }
}
