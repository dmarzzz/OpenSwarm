//! The nonroot native controller: `openswarm run --deployment <descriptor> <spec>`.
//!
//! It admits itself against the root-owned descriptor (platform, own UID, own binary digest, spec
//! digest, only frozen recipes), attaches to the prestarted services through peer-checked Unix
//! sockets, then issues bounded control through the lifecycle helper and the Witness. It never
//! spawns a host service or a VMM, never reads a key or tag secret, and produces no score by
//! assertion: the Witness's verdict is the only one recorded. Every refusal is typed and lands in
//! the evidence directory.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result};
use openswarm_proto::{probes::GuestKind, spec::SwarmSpec};
use openswarm_record::probes::{ProbeLedger, ProbeSummary, RequiredProbesError};
use openswarm_service_auth::{connect_checked, AuthError, ServiceRole};
use openswarm_witness::State as WState;
use serde::Serialize;
use serde_json::{json, Value};
use thiserror::Error;
use tokio::{sync::watch, task::JoinSet};

use super::{
    client::{
        CheckedWorldControl, ClientError, Clients, FactsEnd, GatewayAdminHttp, Selector, StartId,
        Status, StopReport, Summary, SummaryCompletion, UdsCall, VmHandle, VmState, WitnessVerify,
        WorldState,
    },
    descriptor::{
        Descriptor, DescriptorError, Digest, FileFacts, FileTrust, RecipeRole, SealedDescriptor,
        ENDPOINTS,
    },
    lifecycle::{HelperClient, RootFact},
    peers::{PeerError, Peers},
    NO_FALLBACK,
};
use crate::run::{self, AgentPlan, ALL_DONE, INTERRUPTED};

/// Why the controller did not start a run. Each variant is evidence; none carries secret bytes.
#[derive(Debug, Error, Serialize)]
#[serde(tag = "refusal", rename_all = "kebab-case")]
pub enum Refusal {
    #[error("the native controller runs on Linux only (this is {os})")]
    Platform { os: &'static str },
    #[error("{NO_FALLBACK}")]
    NoDeployment,
    #[error("deployment descriptor: {error}")]
    Descriptor { error: String },
    #[error("this process runs as uid {actual}, the registered coordinator is uid {expected}")]
    CoordinatorUid { expected: u32, actual: u32 },
    #[error("this binary's digest {actual} is not the registered {expected}")]
    Binary { expected: String, actual: String },
    #[error("the spec's digest {actual} is not the registered {expected}")]
    Spec { expected: String, actual: String },
    #[error("spec: {0}")]
    SpecInvalid(String),
    #[error("sandbox.kind = {kind:?} asks for host-process development services; a registered deployment admits firecracker recipes only")]
    HostProc { kind: String },
    #[error("agent {participant} has no registered {role:?} recipe")]
    UnregisteredRecipe { participant: String, role: RecipeRole },
    #[error("endpoint {endpoint}: {error}")]
    Attach { endpoint: String, error: String },
    #[error("peer policy: {0}")]
    Peer(String),
    #[error("this process is not in the registered coordinator session slice user-{uid}.slice (cgroup {cgroup})")]
    Session { uid: u32, cgroup: String },
}

/// On Linux, the controller must run inside its logind user slice (`user-<uid>.slice`), where
/// registration's drop-in caps and limits apply; anywhere else is refused.
pub fn check_session_slice(uid: u32) -> Result<(), Refusal> {
    if !cfg!(target_os = "linux") {
        return Ok(());
    }
    let cgroup = std::fs::read_to_string("/proc/self/cgroup").unwrap_or_default();
    if cgroup.lines().any(|l| l.contains(&format!("/user-{uid}.slice/"))) {
        Ok(())
    } else {
        Err(Refusal::Session { uid, cgroup: cgroup.trim().to_owned() })
    }
}

impl From<DescriptorError> for Refusal {
    fn from(e: DescriptorError) -> Self {
        Self::Descriptor { error: e.to_string() }
    }
}

impl From<AuthError> for Refusal {
    fn from(e: AuthError) -> Self {
        Self::Peer(e.to_string())
    }
}

impl From<PeerError> for Refusal {
    fn from(e: PeerError) -> Self {
        Self::Peer(e.to_string())
    }
}

/// One frozen recipe the controller will drive.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct Selected {
    pub participant: String,
    pub role: RecipeRole,
    pub recipe: Digest,
}

/// What admission established.
#[derive(Debug)]
pub struct Admission {
    pub descriptor: Descriptor,
    pub file: FileFacts,
    /// The validated role map every expectation comes from.
    pub peers: Peers,
    pub spec: SwarmSpec,
    pub plans: Vec<AgentPlan>,
    pub selected: Vec<Selected>,
}

/// The pure admission predicate, given what the environment observed. The descriptor was already
/// parsed and validated; this constructs the role map again through service-auth (a root or
/// shared UID refuses here even if a caller skipped validation), then binds the caller, the binary
/// and the spec to it. `peers` selects the assurance profile; the native entry passes
/// [`Peers::native`].
pub fn admit(
    descriptor: Descriptor,
    file: FileFacts,
    peers: fn(&Descriptor) -> Result<Peers, AuthError>,
    spec_bytes: &[u8],
    own_uid: u32,
    exe_digest: &Digest,
) -> Result<Admission, Refusal> {
    let peers = peers(&descriptor)?;
    let coordinator = peers.uid(ServiceRole::Coordinator);
    if own_uid != coordinator {
        return Err(Refusal::CoordinatorUid { expected: coordinator, actual: own_uid });
    }
    let registered = &descriptor.artifacts["openswarm"].sha256;
    if exe_digest != registered {
        return Err(Refusal::Binary {
            expected: registered.as_str().into(),
            actual: exe_digest.as_str().into(),
        });
    }
    let spec_digest = Digest::of(spec_bytes);
    if spec_digest != descriptor.spec_digest {
        return Err(Refusal::Spec {
            expected: descriptor.spec_digest.as_str().into(),
            actual: spec_digest.as_str().into(),
        });
    }
    let text = std::str::from_utf8(spec_bytes).map_err(|e| Refusal::SpecInvalid(e.to_string()))?;
    let spec = SwarmSpec::from_toml(text).map_err(Refusal::SpecInvalid)?;
    if spec.sandbox.kind != "firecracker" {
        return Err(Refusal::HostProc { kind: spec.sandbox.kind });
    }
    let resolved = super::register::resolve_native(&spec, descriptor.world_manifest.as_ref())
        .map_err(|e| Refusal::SpecInvalid(format!("{e:#}")))?;
    let spec = resolved.spec;
    let plans = resolved.agents;
    if spec.sandbox.start_parallel != descriptor.start_parallel {
        return Err(Refusal::SpecInvalid(
            "sandbox.start_parallel differs from the registered descriptor".into(),
        ));
    }
    let mut selected = Vec::with_capacity(plans.len() + 2);
    for p in &plans {
        let Some((digest, _)) = descriptor.recipe_for(RecipeRole::Agent, &p.id) else {
            return Err(Refusal::UnregisteredRecipe {
                participant: p.id.clone(),
                role: RecipeRole::Agent,
            });
        };
        selected.push(Selected {
            participant: p.id.clone(),
            role: RecipeRole::Agent,
            recipe: digest.clone(),
        });
    }
    for role in [RecipeRole::WorldLive, RecipeRole::WorldReplay] {
        let Some((digest, r)) = descriptor.recipes.iter().find(|(_, r)| r.role == role) else {
            return Err(Refusal::UnregisteredRecipe { participant: "world".into(), role });
        };
        selected.push(Selected {
            participant: r.participant.clone(),
            role,
            recipe: digest.clone(),
        });
    }
    Ok(Admission { descriptor, file, peers, spec, plans, selected })
}

/// One endpoint's attach result: the probe connects, checks the kernel peer UID and sends nothing.
#[derive(Clone, Debug, Serialize)]
pub struct Attached {
    pub endpoint: String,
    pub path: PathBuf,
    pub server_uid: u32,
    pub profile: String,
}

/// Probe each coordinator endpoint with the expectation `peers` holds for it. The observer
/// socket belongs to the distinct observer UID and is never opened by the coordinator. A wrong
/// peer UID, a missing socket or an expired deadline refuses the run before any application byte
/// is written.
pub async fn attach(
    d: &Descriptor,
    peers: &Peers,
    limit: Duration,
) -> Result<Vec<Attached>, Refusal> {
    let mut out = Vec::with_capacity(ENDPOINTS.len());
    for (name, _) in ENDPOINTS {
        if name == "observer" {
            continue;
        }
        let e = &d.sockets[name];
        let expected = peers.for_endpoint(name)?;
        let deadline = tokio::time::Instant::now() + limit;
        let stream = connect_checked(&e.path, expected, deadline)
            .await
            .map_err(|error| Refusal::Attach { endpoint: name.into(), error: error.to_string() })?;
        drop(stream);
        out.push(Attached {
            endpoint: name.into(),
            path: e.path.clone(),
            server_uid: expected.uid(),
            profile: format!("{:?}", peers.profile()),
        });
    }
    Ok(out)
}

/// The bounds the drive respects, all from the descriptor plus the spec's duration.
#[derive(Clone, Copy, Debug)]
pub struct Bounds {
    pub control: Duration,
    pub start: Duration,
    pub ready: Duration,
    pub drain: Duration,
    /// Gateway permits60s for calls and5s for cancellation settlement; leave10s for sealing.
    pub ledger: Duration,
    pub stop: Duration,
    /// The world's own duration plus slack: the watch never outlives it.
    pub watch: Duration,
    /// From the close to the Witness's `sealed`, and from both STOPs to a published verdict.
    pub seal: Duration,
    /// From the replay START to `replayed`: boot, readiness and at most the live duration again.
    pub replay: Duration,
    /// In-flight STARTs at most, never above the helper's registered `concurrent_starts`. The
    /// descriptor carries the requested window after registration checks the helper ceiling.
    /// Historical descriptors decode with the prior serial window for inspection/cleanup.
    pub start_window: usize,
}

impl Bounds {
    pub fn from(d: &Descriptor, spec: &SwarmSpec) -> Self {
        let l = &d.limits;
        Self {
            control: Duration::from_secs(l.control_timeout_s),
            start: Duration::from_secs(l.start_timeout_s),
            ready: Duration::from_secs(l.ready_timeout_s),
            drain: Duration::from_secs(l.drain_timeout_s),
            ledger: Duration::from_secs(75),
            stop: Duration::from_secs(l.stop_timeout_s),
            watch: Duration::from_secs_f64(spec.world.duration_s) +
                Duration::from_secs(l.control_timeout_s),
            seal: Duration::from_secs(l.drain_timeout_s + l.control_timeout_s),
            replay: Duration::from_secs(l.start_timeout_s + l.ready_timeout_s) +
                Duration::from_secs_f64(spec.world.duration_s) +
                Duration::from_secs(l.control_timeout_s),
            start_window: d.start_parallel as usize,
        }
    }
}

/// One guest's retained state: its START id from before dispatch, the handle once root issued it,
/// the facts cursor and what root's facts established. Nothing here comes from guest stdout.
#[derive(Clone, Debug, Serialize)]
pub struct Guest {
    pub participant: String,
    pub role: RecipeRole,
    pub recipe: Digest,
    pub start_id: StartId,
    pub handle: Option<VmHandle>,
    pub cursor: u64,
    pub ready: bool,
    pub failed_probes: Vec<String>,
    /// Every probe root reported, by name, for the required-set check at `ready`.
    #[serde(skip)]
    pub probes: ProbeLedger,
    /// Why this guest's probes did not satisfy its required set when it became ready.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub required_probes: Option<Box<RequiredProbesError>>,
    pub done: Option<String>,
    pub survivors: Option<u64>,
    /// Root `episode` facts whose cgroup was not empty or whose agent processes survived.
    pub unclean_episodes: u64,
    /// Root `episode` facts that ended as a client failure (never from guest stdout).
    pub failed_episodes: u64,
    /// The latest such episode's reason, cleared only by a later `Exited(0)` episode.
    pub episode_failure: Option<String>,
    pub facts_end: FactsEnd,
    /// Unix ms the controller sent this guest's START, and got its reply (measurement only; the
    /// helper's `evidence/timings/` has the stages in between).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start_sent_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start_replied_ms: Option<u64>,
    pub stop: Option<StopReport>,
    pub stop_error: Option<ClientError>,
    pub emergency: bool,
}

impl Guest {
    /// A guest retained before its START is dispatched: only the request id is known.
    fn retained(s: &Selected, start_id: StartId) -> Self {
        Self {
            participant: s.participant.clone(),
            role: s.role,
            recipe: s.recipe.clone(),
            start_id,
            handle: None,
            cursor: 0,
            ready: false,
            failed_probes: Vec::new(),
            probes: ProbeLedger::default(),
            required_probes: None,
            done: None,
            survivors: None,
            unclean_episodes: 0,
            failed_episodes: 0,
            episode_failure: None,
            facts_end: FactsEnd::Open,
            start_sent_ms: None,
            start_replied_ms: None,
            stop: None,
            stop_error: None,
            emergency: false,
        }
    }

    fn selector(&self) -> Selector {
        match &self.handle {
            Some(h) => Selector::Handle(h.clone()),
            None => Selector::StartId(self.start_id.clone()),
        }
    }

    fn apply(&mut self, f: &RootFact) {
        match f {
            // The required set is checked at `ready` itself: root's facts are ordered and
            // `swarm-init` pushes every probe before `ready`, so a probe that arrives after it
            // (even in the same page) never counts toward the set.
            RootFact::Ready {} => {
                if !self.ready {
                    self.required_probes = self.probes.check(self.kind().required()).err();
                }
                self.ready = true;
            }
            RootFact::Probe { name, ok, detail } => {
                self.probes.record(name, Some(*ok), detail);
                if !ok {
                    self.failed_probes.push(name.clone());
                }
            }
            RootFact::Done { why } => self.done = Some(why.clone()),
            RootFact::Survivors { n } => self.survivors = Some(*n),
            RootFact::Episode {
                n, state, exit_code, signal, cgroup_empty, agent_procs, ..
            } => {
                if !cgroup_empty || *agent_procs > 0 {
                    self.unclean_episodes += 1;
                }
                // Exited non-zero, Signaled, Deadline, Oom, ProofFailed and an unexpected terminal
                // Running are client failures; Cancelled (the world's close) is neutral and never
                // clears one; only Exited(0) clears.
                use openswarm_proto::EpisodeState as E;
                match (state, exit_code) {
                    (E::Exited, Some(0)) => self.episode_failure = None,
                    (E::Cancelled, _) => {}
                    _ => {
                        self.failed_episodes += 1;
                        self.episode_failure = Some(format!(
                            "episode {n} {state:?}, exit {}, signal {}",
                            exit_code.map_or("none".into(), |c| c.to_string()),
                            signal.map_or("none".into(), |c| c.to_string()),
                        ));
                    }
                }
            }
            _ => {}
        }
    }

    /// The probe set this guest's recipe role owes ([`guest_kind`]).
    fn kind(&self) -> GuestKind {
        guest_kind(self.role)
    }

    /// Why this guest's probes, as of its `ready`, did not satisfy its required set (checked in
    /// [`Guest::apply`]); `None` before `ready` or when the set passed.
    fn required_refusal(&self) -> Option<&RequiredProbesError> {
        self.required_probes.as_deref()
    }

    /// Root facts prove this guest clean: done, zero survivors, every episode's cgroup empty with
    /// no agent process left, the stream complete.
    fn clean(&self) -> bool {
        self.done.is_some() &&
            self.survivors == Some(0) &&
            self.unclean_episodes == 0 &&
            self.facts_end == FactsEnd::Complete
    }
}

/// The probe set a recipe role owes: a world guest's (live or replay) or an agent guest's. The
/// native controller runs Firecracker recipes only, an isolating provider.
fn guest_kind(role: RecipeRole) -> GuestKind {
    match role {
        RecipeRole::Agent => GuestKind::Agent,
        RecipeRole::WorldLive | RecipeRole::WorldReplay => GuestKind::World,
    }
}

/// The run's probe counts from root's facts: for each guest in `owed`, its ledger's
/// [`ProbeLedger::summary`] against its role's required set, merged. A guest in `owed` that was
/// never retained (a run that failed before its START, a replay world never started) counts its
/// whole set missing. The controller's probe lines and `controller.json` show this one value.
pub fn probe_summary<'a>(
    owed: impl IntoIterator<Item = &'a Selected>,
    guests: &[Guest],
) -> ProbeSummary {
    let mut s = ProbeSummary { required: true, ..ProbeSummary::default() };
    for sel in owed {
        let required = guest_kind(sel.role).required();
        match guests.iter().find(|g| g.role == sel.role && g.participant == sel.participant) {
            Some(g) => s.merge(&g.probes.summary(required)),
            None => s.missing += required.count() as u64,
        }
    }
    s
}

/// How the drive ended. `completed` is the completion predicate of the contract; everything else
/// is retained evidence.
#[derive(Debug, Serialize)]
pub struct Drive {
    pub phase: &'static str,
    pub failure: Option<String>,
    pub guests: Vec<Guest>,
    pub world: Option<WorldState>,
    /// The Witness's last reported state name.
    pub witness: Option<String>,
    pub verdict: Option<openswarm_witness::Verdict>,
    /// C3's typed reconciliation from the gateway's admin status, read after every stop.
    pub ledger: Option<Summary>,
    /// The live side's probe counts when preflight passed, printed before the world opened
    /// (`None`: preflight did not pass). The replay world has not started then.
    pub probes_at_open: Option<ProbeSummary>,
    /// Every selected guest's probe counts at the end ([`probe_summary`]), however the drive
    /// ended.
    pub probes: Option<ProbeSummary>,
    pub completed: bool,
}

impl Drive {
    /// Enter a phase; after a failure the phase stays where the first failure happened.
    fn enter(&mut self, phase: &'static str) {
        if self.failure.is_none() {
            self.phase = phase;
        }
    }

    fn fail(&mut self, phase: &'static str, why: impl Into<String>) {
        if self.failure.is_none() {
            self.phase = phase;
            self.failure = Some(why.into());
        }
    }
}

/// Drive one admitted run through the clients. Cancellation (`cancel` turning true) closes the
/// world and tears the guests down; a failure at any phase stops every retained handle through the
/// emergency lane. The function itself is bounded by the sum of `bounds`. However it ends, the
/// drive carries every selected guest's probe counts ([`Drive::probes`]).
pub async fn drive(
    selected: &[Selected],
    clients: &Clients,
    bounds: &Bounds,
    cancel: watch::Receiver<bool>,
) -> Drive {
    let mut out = drive_guests(selected, clients, bounds, cancel).await;
    out.probes = Some(probe_summary(selected, &out.guests));
    out
}

async fn drive_guests(
    selected: &[Selected],
    clients: &Clients,
    bounds: &Bounds,
    mut cancel: watch::Receiver<bool>,
) -> Drive {
    let mut out = Drive {
        phase: "describe",
        failure: None,
        guests: Vec::new(),
        world: None,
        witness: None,
        verdict: None,
        ledger: None,
        probes_at_open: None,
        probes: None,
        completed: false,
    };
    let lc = &clients.lifecycle;

    // describe: every selected recipe is frozen and names what the spec asked for
    for s in selected {
        match tokio::time::timeout(bounds.control, lc.describe(&s.recipe)).await {
            Ok(Ok(d))
                if d.role == s.role && d.participant == s.participant && d.recipe == s.recipe => {}
            Ok(Ok(d)) => {
                out.fail(
                    "describe",
                    format!(
                        "recipe {} describes {:?} {}",
                        s.recipe.as_str(),
                        d.role,
                        d.participant
                    ),
                );
                return out;
            }
            Ok(Err(e)) => {
                out.fail("describe", format!("recipe {}: {e}", s.recipe.as_str()));
                return out;
            }
            Err(_) => {
                out.fail("describe", "DESCRIBE deadline elapsed");
                return out;
            }
        }
    }
    // the Witness must be up before any input can exist
    match tokio::time::timeout(bounds.control, clients.witness.status()).await {
        Ok(Ok(st)) if matches!(st.state, openswarm_witness::State::Recording) => {
            out.witness = Some(st.state.name().to_owned());
        }
        Ok(Ok(st)) => {
            out.fail("witness", format!("witness is {}, not recording", st.state.name()));
            return out;
        }
        Ok(Err(e)) => {
            out.fail("witness", e.to_string());
            return out;
        }
        Err(_) => {
            out.fail("witness", "witness status deadline elapsed");
            return out;
        }
    }

    // start: every id is retained before any dispatch, handles as root issues them. The live
    // world is dispatched alone. Its START outcome only proves the VMM is running; its Python
    // world program can still be booting. Await an answering, waiting world API before any agent
    // START so the agents' bounded API probes cannot race that boot. Agents follow in a window of
    // at most `bounds.start_window` in-flight STARTs, because the helper admits at most its
    // registered `concurrent_starts` (a semaphore that queues the rest, each against our START
    // deadline). A dispatched START is never retried. The replay world is STARTed later, after
    // the Witness is `sealed`.
    for s in selected.iter().filter(|s| s.role != RecipeRole::WorldReplay) {
        let start_id = match StartId::fresh() {
            Ok(id) => id,
            Err(e) => {
                out.fail("start", format!("cannot generate a START id: {e}"));
                return out;
            }
        };
        out.guests.push(Guest::retained(s, start_id));
    }
    out.enter("start");
    let mut order: Vec<usize> = (0..out.guests.len()).collect();
    order.sort_by_key(|&i| out.guests[i].role != RecipeRole::WorldLive);
    let window = bounds.start_window.max(1);
    let mut next = 0;
    let mut starts = JoinSet::new();
    let mut world_answered = false;
    loop {
        if !world_answered && next == 1 && starts.is_empty() && out.failure.is_none() {
            if *cancel.borrow() {
                out.fail("world-ready", INTERRUPTED);
                break;
            }
            match bounded(bounds.control, clients.world.state()).await {
                Ok(state) if !state.open && !state.closed => {
                    out.world = Some(state);
                    world_answered = true;
                }
                Ok(_) => out.fail("world-ready", "world API is not waiting before agent START"),
                Err(error) => out.fail("world-ready", error.to_string()),
            }
            if *cancel.borrow() {
                out.fail("world-ready", INTERRUPTED);
            }
            if out.failure.is_some() {
                break;
            }
        }
        // the live world (order[0]) runs alone; the rest only once it has a handle
        while out.failure.is_none() &&
            next < order.len() &&
            starts.len() < window &&
            (next == 0 || out.guests[order[0]].handle.is_some())
        {
            let i = order[next];
            next += 1;
            out.guests[i].start_sent_ms = Some(now_unix_ms());
            let g = &out.guests[i];
            let (lc, recipe, id, limit) =
                (lc.clone(), g.recipe.clone(), g.start_id.clone(), bounds.start);
            starts.spawn(async move {
                let r = tokio::time::timeout(limit, lc.start(&recipe, &id)).await;
                (i, r)
            });
        }
        if starts.is_empty() {
            break;
        }
        tokio::select! {
            joined = starts.join_next() => match joined {
                Some(Ok((i, Ok(Ok(started))))) => accept_started(&mut out, "start", i, started.handle, started.state),
                Some(Ok((i, Ok(Err(ClientError::UnknownOutcome))))) => {
                    // a lost reply: STATUS resolves it; never a second START. The handle is
                    // retained for teardown, but only a Starting or Running guest continues.
                    let sel = Selector::StartId(out.guests[i].start_id.clone());
                    match tokio::time::timeout(bounds.control, lc.status(&sel)).await {
                        Ok(Ok(Status { handle: Some(h), state })) => {
                            if !matches!(state, VmState::Starting | VmState::Running) {
                                out.fail("start", format!(
                                    "{}: START outcome unknown; STATUS reports state {state:?}, not starting or running",
                                    out.guests[i].participant
                                ));
                            }
                            out.guests[i].handle = Some(h);
                        }
                        Ok(Ok(st)) => out.fail("start", format!(
                            "{}: START outcome unknown; STATUS reports state {:?} with no handle",
                            out.guests[i].participant, st.state
                        )),
                        Ok(Err(e)) => out.fail("start", format!("{}: START outcome unknown; STATUS: {e}", out.guests[i].participant)),
                        Err(_) => out.fail("start", format!("{}: START outcome unknown; STATUS deadline elapsed", out.guests[i].participant)),
                    }
                }
                Some(Ok((i, Ok(Err(e))))) => out.fail("start", format!("{}: {e}", out.guests[i].participant)),
                Some(Ok((i, Err(_)))) => out.fail("start", format!("{}: START deadline elapsed", out.guests[i].participant)),
                Some(Err(e)) => out.fail("start", format!("start task: {e}")),
                None => break,
            },
            changed = cancel.changed() => {
                if changed.is_ok() && *cancel.borrow() { out.fail("start", INTERRUPTED); }
                if changed.is_err() {
                    // the signal task is gone; only the start results can end this loop now
                    while let Some(joined) = starts.join_next().await {
                        match joined {
                            Ok((i, Ok(Ok(started)))) => accept_started(&mut out, "start", i, started.handle, started.state),
                            Ok((i, Ok(Err(e)))) => out.fail("start", format!("{}: {e}", out.guests[i].participant)),
                            Ok((i, Err(_))) => out.fail("start", format!("{}: START deadline elapsed", out.guests[i].participant)),
                            Err(e) => out.fail("start", format!("start task: {e}")),
                        }
                    }
                }
            }
        }
        if out.failure.is_some() {
            starts.abort_all();
            while starts.join_next().await.is_some() {}
            break;
        }
    }
    if out.failure.is_some() {
        emergency_teardown(&mut out, clients, bounds).await;
        return out;
    }

    // preflight: every guest ready with its whole required probe set passed, from root facts,
    // within the bound. A guest ready with a required probe missing, skipped, failed or
    // conflicting, or with a probe outside its set, is refused before the world opens.
    out.enter("preflight");
    let deadline = Instant::now() + bounds.ready;
    loop {
        if let Some(why) = page_all(&mut out.guests, clients, bounds.control).await {
            out.fail("preflight", why);
        }
        if let Some(g) = out.guests.iter().find(|g| !g.failed_probes.is_empty()) {
            out.fail(
                "preflight",
                format!("{}: probe failed: {}", g.participant, g.failed_probes.join(", ")),
            );
        }
        if let Some(why) = out
            .guests
            .iter()
            .find_map(|g| g.required_refusal().map(|e| format!("{}: {e}", g.participant)))
        {
            out.fail("preflight", why);
        }
        // root marked this guest's facts failed: it will never become ready
        if let Some(g) = out.guests.iter().find(|g| g.facts_end == FactsEnd::Failed) {
            out.fail(
                "preflight",
                format!("{}: root facts ended failed before ready", g.participant),
            );
        }
        // the stream ended without `ready`: no later page can make this guest ready
        if let Some(g) = out.guests.iter().find(|g| g.facts_end == FactsEnd::Complete && !g.ready) {
            out.fail("preflight", format!("{}: root facts ended before ready", g.participant));
        }
        if out.failure.is_some() {
            break;
        }
        if out.guests.iter().all(|g| g.ready) {
            break;
        }
        if *cancel.borrow() {
            out.fail("preflight", INTERRUPTED);
            break;
        }
        if Instant::now() >= deadline {
            let late: Vec<&str> =
                out.guests.iter().filter(|g| !g.ready).map(|g| g.participant.as_str()).collect();
            out.fail(
                "preflight",
                format!("not ready within {} s: {}", bounds.ready.as_secs(), late.join(", ")),
            );
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    if out.failure.is_some() {
        emergency_teardown(&mut out, clients, bounds).await;
        return out;
    }

    // every live-side guest passed its set: the counts go to the log before the world opens (the
    // host workflow's progress probe shows this line while the run lasts)
    let at_open =
        probe_summary(selected.iter().filter(|s| s.role != RecipeRole::WorldReplay), &out.guests);
    eprintln!("openswarm run: {at_open}");
    out.probes_at_open = Some(at_open);
    // open, then watch to the close; the controller only issues close with a reason
    out.enter("open");
    if let Err(e) = bounded(bounds.control, clients.world.open()).await {
        out.fail("open", e.to_string());
        emergency_teardown(&mut out, clients, bounds).await;
        return out;
    }
    out.enter("watch");
    let deadline = Instant::now() + bounds.watch;
    loop {
        match bounded(bounds.control, clients.world.state()).await {
            Ok(st) => {
                let closed = st.closed;
                out.world = Some(st);
                if closed {
                    break;
                }
            }
            Err(e) => {
                // a service that disappeared: stop model admission, then tear down
                out.fail("watch", format!("world control: {e}"));
                let _ = bounded(bounds.control, clients.gateway.stop_admission()).await;
                emergency_teardown(&mut out, clients, bounds).await;
                return out;
            }
        }
        if let Some(why) = page_all(&mut out.guests, clients, bounds.control).await {
            out.fail("watch", why);
        }
        if out.failure.is_some() {
            let _ = bounded(bounds.control, clients.world.close("facts failed")).await;
            emergency_teardown(&mut out, clients, bounds).await;
            return out;
        }
        let why = if *cancel.borrow() {
            Some(INTERRUPTED)
        } else if out
            .guests
            .iter()
            .filter(|g| g.role == RecipeRole::Agent)
            .all(|g| g.done.is_some())
        {
            Some(ALL_DONE)
        } else if Instant::now() >= deadline {
            Some("watch deadline elapsed")
        } else {
            None
        };
        if let Some(why) = why {
            match bounded(bounds.control, clients.world.close(why)).await {
                // The close is acknowledged: re-read the world's own state and store it, so the
                // completion check judges the closed world rather than the last pre-close poll.
                Ok(()) => match bounded(bounds.control, clients.world.state()).await {
                    Ok(st) => {
                        if !st.closed {
                            out.fail("watch", "world still not closed after an acknowledged close");
                        }
                        out.world = Some(st);
                    }
                    Err(e) => out.fail("watch", format!("state after close: {e}")),
                },
                Err(e) => out.fail("watch", format!("close: {e}")),
            }
            if why == INTERRUPTED {
                out.fail("watch", INTERRUPTED);
            }
            break;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }

    // Stop model admission as soon as the world closes, before the guest drain. (Each agent's
    // runner cancels its running episode itself when it sees the close: guest/swarm `runner.rs`
    // `await_or_cancel_at_close`.)
    if let Err(e) = bounded(bounds.control, clients.gateway.stop_admission()).await {
        out.fail("ledger", format!("stop admission: {e}"));
    }
    // seal, then the replay START. The world server seals the Witness after its close; the
    // Witness holds no helper grant and starts nothing, so the coordinator STARTs the registered
    // replay recipe (an owned request id, the same helper path as the live world) once, and only
    // once, the Witness reports `sealed`. A run that already failed starts no replay.
    let mut replay_at = None;
    let mut replay_live = false;
    if out.failure.is_none() {
        out.enter("seal");
        let seen =
            witness_until(&mut out, clients, &cancel, bounds.control, bounds.seal, "seal", |s| {
                !matches!(s, WState::Recording)
            })
            .await;
        match seen {
            Some(WState::Sealed) => {
                replay_at = start_replay(&mut out, selected, clients, bounds).await;
                // a refused or terminal replay START is retained for teardown, never awaited
                replay_live = out.failure.is_none();
            }
            Some(other) => out.fail("seal", format!("witness is {}, not sealed", other.name())),
            None => {}
        }
    }
    // endgame: drain the live side's root facts (the live world's stream ends after the seal
    // acknowledgment), then the normal STOP lane; the replay guest boots meanwhile
    out.enter("endgame");
    let live_side = |g: &Guest| g.role != RecipeRole::WorldReplay;
    let deadline = Instant::now() + bounds.drain;
    while out.guests.iter().filter(|g| live_side(g)).any(|g| g.facts_end == FactsEnd::Open) &&
        Instant::now() < deadline
    {
        if let Some(why) = page_all(&mut out.guests, clients, bounds.control).await {
            out.fail("endgame", why);
        }
        if out.guests.iter().filter(|g| live_side(g)).all(|g| g.facts_end != FactsEnd::Open) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    // The Witness gives the replay guest's ready receipt 2 s after the guest reaches it, and the
    // helper persists a guest's facts one durable receipt at a time: a concurrent teardown of the
    // live side slows every one of them (a 100-agent run's replay was ready 1.1 s into its boot
    // but its receipt landed 9.9 s after Running). The live side is stopped once the replay guest
    // is ready, its facts end, or its ready bound passes; nothing else here waits on it.
    if replay_live {
        let deadline = Instant::now() + bounds.ready;
        while let Some(g) = out.guests.iter_mut().find(|g| g.role == RecipeRole::WorldReplay) {
            if g.ready || g.facts_end != FactsEnd::Open || Instant::now() >= deadline {
                break;
            }
            if let Err(e) = page(g, clients, bounds.control).await {
                g.facts_end = FactsEnd::Failed;
                out.fail("endgame", format!("replay world: facts: {e}"));
                break;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        // the replay world owes a world guest's required set, like the live one in preflight
        if let Some(e) = out
            .guests
            .iter()
            .find(|g| g.role == RecipeRole::WorldReplay)
            .and_then(|g| g.required_refusal().map(ToString::to_string))
        {
            out.fail("replay", format!("replay world: {e}"));
        }
    }
    stop_lane(&mut out.guests, live_side, clients, bounds.stop, false).await;
    // Read only sealed accounting; Busy is a pending durable close, never completion.
    let deadline = Instant::now() + bounds.ledger;
    loop {
        match bounded(bounds.control, clients.gateway.status()).await {
            Ok(summary) => {
                let done = summary.reconciled_complete();
                out.ledger = Some(summary);
                if done {
                    break;
                }
            }
            Err(ClientError::Busy) => {}
            Err(e) => {
                out.fail("ledger", format!("gateway status: {e}"));
                break;
            }
        }
        if Instant::now() >= deadline {
            out.fail("ledger", "the ledger did not reconcile within the drain and settle bound");
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    // replay: the Witness feeds the sealed inputs over the relayed replay guest and records
    // `replayed {match}`, then closes its carrier; the coordinator drains that guest's facts and
    // STOPs it in the same order as the live side. Anything short of `replayed` is an emergency
    // STOP.
    let mut replayed = None;
    let mut terminal = false;
    if let Some(i) = replay_at {
        if replay_live && out.guests[i].handle.is_some() {
            out.enter("replay");
            let seen = witness_until(
                &mut out,
                clients,
                &cancel,
                bounds.control,
                bounds.replay,
                "replay",
                |s| matches!(s, WState::Replayed { .. } | WState::Accepted),
            )
            .await;
            // Any terminal Witness state means it closed its carrier: the replay guest's own
            // terminal facts follow, so it is drained and STOPped normally. The real Witness
            // fails a mismatch in the same step (`replaying -> failed {why}`).
            terminal = seen.is_some();
            match seen {
                Some(WState::Replayed { matched }) => replayed = Some(matched),
                Some(WState::Failed { .. } | WState::Poisoned { .. }) | None => {}
                Some(other) => {
                    out.fail("replay", format!("witness is {}, not replayed", other.name()))
                }
            }
            if replayed == Some(false) {
                out.fail("replay", "the replay did not match the live record");
            }
        }
        if terminal {
            let deadline = Instant::now() + bounds.drain;
            while out.guests[i].facts_end == FactsEnd::Open && Instant::now() < deadline {
                if let Err(e) = page(&mut out.guests[i], clients, bounds.control).await {
                    out.guests[i].facts_end = FactsEnd::Failed;
                    out.fail("replay", format!("replay world: facts: {e}"));
                    break;
                }
                if out.guests[i].facts_end != FactsEnd::Open {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            if let Some(p) = out.guests[i].failed_probes.first().cloned() {
                out.fail("replay", format!("replay world: probe failed: {p}"));
            }
            // before the verdict: a replay guest that never became ready was not checked above
            if let Some(e) = out.guests[i].required_refusal().map(ToString::to_string) {
                out.fail("replay", format!("replay world: {e}"));
            }
            normal_stop(&mut out.guests[i], clients, bounds.stop).await;
        } else {
            let g = &mut out.guests[i];
            g.emergency = true;
            match tokio::time::timeout(bounds.stop, clients.lifecycle.emergency_stop(&g.selector()))
                .await
            {
                Ok(Ok(r)) => g.stop = Some(r),
                Ok(Err(e)) => g.stop_error = Some(e),
                Err(_) => g.stop_error = Some(ClientError::Deadline),
            }
        }
    }

    // teardown proof for BOTH world guests and every agent, from root facts and host readback,
    // before the verdict is requested: the Witness verifies the same receipts independently
    let guests_clean = out.guests.iter().all(|g| {
        g.clean() &&
            g.stop.as_ref().is_some_and(|s| s.host_cleanup_proven && s.guest_facts_complete)
    });
    let worlds = [RecipeRole::WorldLive, RecipeRole::WorldReplay]
        .map(|r| out.guests.iter().find(|g| g.role == r).and_then(|g| g.handle.clone()));
    if guests_clean && replayed == Some(true) && worlds.iter().all(Option::is_some) {
        out.enter("verdict");
        // `pending` until the Witness has verified both stop receipts: bounded, not a failure
        let deadline = Instant::now() + bounds.seal;
        loop {
            match bounded(bounds.control, clients.witness.verdict()).await {
                Ok(Some(v)) => {
                    out.verdict = Some(v);
                    break;
                }
                Ok(None) => {}
                Err(e) => {
                    out.fail("verdict", format!("verdict: {e}"));
                    break;
                }
            }
            if Instant::now() >= deadline {
                out.fail("verdict", "verdict still pending at the deadline");
                break;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        if let Ok(st) = bounded(bounds.control, clients.witness.status()).await {
            out.witness = Some(st.state.name().to_owned());
        }
    }

    // completion: nothing here is asserted by the controller alone
    let closed = out.world.as_ref().is_some_and(|w| w.closed);
    let recipe_of = |r: RecipeRole| selected.iter().find(|s| s.role == r).map(|s| &s.recipe);
    let binds = |gi: &openswarm_witness::GuestIdentity, r: RecipeRole, h: &Option<VmHandle>| {
        h.as_ref().is_some_and(|h| h.as_str() == gi.handle.as_str()) &&
            recipe_of(r)
                .is_some_and(|d| d.as_str().strip_prefix("sha256:") == Some(gi.recipe.as_str()))
    };
    let verdict_ok = out.verdict.as_ref().is_some_and(|v| {
        v.schema == "openswarm.world-verdict.v1" &&
            v.matched &&
            v.live.survivors == 0 &&
            v.replay.survivors == 0 &&
            v.first_mismatch.is_none() &&
            binds(&v.live, RecipeRole::WorldLive, &worlds[0]) &&
            binds(&v.replay, RecipeRole::WorldReplay, &worlds[1])
    });
    let ledger_ok = out.ledger.as_ref().is_some_and(Summary::reconciled_complete);
    // Terminal agent non-zero without a later healthy episode cannot be complete: an agent with a
    // root `episode` failure not cleared by a later Exited(0) fails the run (its teardown already
    // ran normally above). Deadline/Oom/ProofFailed/unexpected Running are client failures;
    // Cancelled is neutral and never clears; only Exited(0) clears, so a failed episode followed
    // by an Exited(0) one is a bounded retry. Worlds end by the close, not by an episode, so only
    // agents are judged here. Action counts are not judged: `Runner.moves` is guest-reported.
    let failed_agent =
        out.guests.iter().find(|g| g.role == RecipeRole::Agent && g.episode_failure.is_some());
    if !closed {
        out.fail("completion", "world never closed");
    } else if let Some(g) = failed_agent {
        let why = format!(
            "{}: last episode failed: {}",
            g.participant,
            g.episode_failure.as_deref().unwrap_or_default()
        );
        out.fail("completion", why);
    } else if !guests_clean {
        out.fail("completion", "a guest is not proven clean by root facts and host readback");
    } else if !ledger_ok {
        out.fail(
            "completion",
            "model calls are not reconciled by the ledger (unknown, uncertain, held, budget, storage or blocked)",
        );
    } else if !verdict_ok {
        out.fail("completion", "no independent witness verdict bound to this run's world guests");
    }
    out.completed = out.failure.is_none();
    out
}

/// START the registered WorldReplay recipe under a fresh coordinator-owned request id, retaining
/// the guest before dispatch. A lost reply is resolved by STATUS, never a second START. Returns
/// the guest's index whenever it was retained, so failure cleanup can stop it by its request id.
async fn start_replay(
    out: &mut Drive,
    selected: &[Selected],
    clients: &Clients,
    bounds: &Bounds,
) -> Option<usize> {
    out.enter("replay-start");
    let Some(s) = selected.iter().find(|s| s.role == RecipeRole::WorldReplay) else {
        out.fail("replay-start", "no registered replay recipe was selected");
        return None;
    };
    let id = match StartId::fresh() {
        Ok(id) => id,
        Err(e) => {
            out.fail("replay-start", format!("cannot generate a START id: {e}"));
            return None;
        }
    };
    out.guests.push(Guest::retained(s, id.clone()));
    let i = out.guests.len() - 1;
    let lc = &clients.lifecycle;
    match tokio::time::timeout(bounds.start, lc.start(&s.recipe, &id)).await {
        Ok(Ok(started)) => accept_started(out, "replay-start", i, started.handle, started.state),
        Ok(Err(ClientError::UnknownOutcome)) => {
            match bounded(bounds.control, lc.status(&Selector::StartId(id))).await {
                Ok(Status { handle: Some(h), state }) => {
                    accept_started(out, "replay-start", i, h, state);
                }
                _ => out.fail("replay-start", "replay world: START outcome unknown"),
            }
        }
        Ok(Err(e)) => out.fail("replay-start", format!("replay world: {e}")),
        Err(_) => out.fail("replay-start", "replay world: START deadline elapsed"),
    }
    Some(i)
}

/// Poll the Witness's `status` until `done` holds, bounded by `limit`. `failed`/`poisoned` are
/// terminal: they fail `phase` with the Witness's `why` and are returned. A status error,
/// interruption or the deadline fails `phase` and returns `None`.
async fn witness_until(
    out: &mut Drive,
    clients: &Clients,
    cancel: &watch::Receiver<bool>,
    call: Duration,
    limit: Duration,
    phase: &'static str,
    done: impl Fn(&WState) -> bool,
) -> Option<WState> {
    let deadline = Instant::now() + limit;
    loop {
        match bounded(call, clients.witness.status()).await {
            Ok(st) => {
                out.witness = Some(st.state.name().to_owned());
                match st.state {
                    WState::Failed { ref why } | WState::Poisoned { ref why } => {
                        out.fail(phase, format!("witness {}: {why}", st.state.name()));
                        return Some(st.state);
                    }
                    s if done(&s) => return Some(s),
                    _ => {}
                }
            }
            Err(e) => {
                out.fail(phase, format!("witness status: {e}"));
                return None;
            }
        }
        if *cancel.borrow() {
            out.fail(phase, INTERRUPTED);
            return None;
        }
        if Instant::now() >= deadline {
            out.fail(
                phase,
                format!(
                    "witness still {} at the deadline",
                    out.witness.as_deref().unwrap_or("unknown")
                ),
            );
            return None;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// A direct START outcome: the handle is retained for teardown, but only a Starting or Running
/// guest continues the start sequence.
fn accept_started(
    out: &mut Drive,
    phase: &'static str,
    i: usize,
    handle: VmHandle,
    state: VmState,
) {
    out.guests[i].start_replied_ms = Some(now_unix_ms());
    if !matches!(state, VmState::Starting | VmState::Running) {
        let who = guest_label(&out.guests[i]);
        out.fail(phase, format!("{who}: START returned state {state:?}, not starting or running"));
    }
    out.guests[i].handle = Some(handle);
}

/// Wall-clock Unix ms, for start measurements that line up with the helper's and the guests'.
fn now_unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

fn guest_label(g: &Guest) -> String {
    if g.role == RecipeRole::WorldReplay {
        "replay world".into()
    } else {
        g.participant.clone()
    }
}

/// The normal STOP lane for one guest, bounded; the report or the error is retained.
async fn normal_stop(g: &mut Guest, clients: &Clients, limit: Duration) {
    match tokio::time::timeout(limit, clients.lifecycle.stop(&g.selector())).await {
        Ok(Ok(r)) => g.stop = Some(r),
        Ok(Err(e)) => g.stop_error = Some(e),
        Err(_) => g.stop_error = Some(ClientError::Deadline),
    }
}

async fn bounded<T>(
    limit: Duration,
    f: impl std::future::Future<Output = Result<T, ClientError>>,
) -> Result<T, ClientError> {
    tokio::time::timeout(limit, f).await.unwrap_or(Err(ClientError::Deadline))
}

/// One page for every guest whose stream is open; the first failure, which also marks that
/// guest's evidence failed (root stopped it; missing facts stay missing).
async fn page_all(guests: &mut [Guest], clients: &Clients, limit: Duration) -> Option<String> {
    let mut first = None;
    for g in guests.iter_mut() {
        if g.facts_end != FactsEnd::Open {
            continue;
        }
        if let Err(e) = page(g, clients, limit).await {
            g.facts_end = FactsEnd::Failed;
            first.get_or_insert_with(|| format!("{}: facts: {e}", g.participant));
        }
    }
    first
}

/// Fetch one FACTS page for a started guest and apply it.
async fn page(g: &mut Guest, clients: &Clients, limit: Duration) -> Result<(), ClientError> {
    let Some(h) = g.handle.clone() else { return Ok(()) };
    if g.facts_end != FactsEnd::Open {
        return Ok(());
    }
    let p = bounded(limit, clients.lifecycle.facts(&h, g.cursor)).await?;
    for f in &p.facts {
        g.apply(f);
    }
    g.cursor = p.next;
    g.facts_end = p.end;
    Ok(())
}

/// Emergency STOP for every retained selector, bounded, through the reserved lane. Host cleanup
/// and missing guest facts are retained separately; nothing here is a success.
async fn emergency_teardown(out: &mut Drive, clients: &Clients, bounds: &Bounds) {
    stop_lane(&mut out.guests, |_| true, clients, bounds.stop, true).await;
}

/// STOPs in flight at once on the normal lane (the helper accepts 64 normal connections).
const STOP_WINDOW: usize = 16;
/// STOPs in flight at once on the reserved emergency lane: half its 8 connections, so another
/// emergency caller (the host workflow, an operator) still gets one; the helper drops a
/// connection beyond them.
const EMERGENCY_STOP_WINDOW: usize = 4;

/// STOP every guest `pick` selects, at most [`STOP_WINDOW`] at once ([`EMERGENCY_STOP_WINDOW`] on
/// the emergency lane), each bounded by `limit` and
/// the whole lane by twice that: a guest still unstopped at the lane's deadline records
/// `Deadline` (the helper's own shutdown still drains it, and the host readback proves it). A
/// STOP root refused is sent once more within the lane, so cleanup can still finish in the run;
/// the refusal stays recorded. `emergency` uses the reserved lane. Each guest keeps its own
/// result; the run's first failure is never replaced here.
async fn stop_lane(
    guests: &mut [Guest],
    pick: impl Fn(&Guest) -> bool,
    clients: &Clients,
    limit: Duration,
    emergency: bool,
) {
    let todo: Vec<usize> = (0..guests.len()).filter(|&i| pick(&guests[i])).collect();
    let deadline = tokio::time::Instant::now() + limit.saturating_mul(2);
    let mut stops = JoinSet::new();
    let mut queue: std::collections::VecDeque<usize> = todo.iter().copied().collect();
    let mut retried = std::collections::BTreeSet::new();
    let window = if emergency { EMERGENCY_STOP_WINDOW } else { STOP_WINDOW };
    loop {
        while stops.len() < window &&
            let Some(i) = queue.pop_front()
        {
            guests[i].emergency |= emergency;
            let (lc, selector) = (clients.lifecycle.clone(), guests[i].selector());
            stops.spawn(async move {
                let stopped = if emergency {
                    tokio::time::timeout(limit, lc.emergency_stop(&selector)).await
                } else {
                    tokio::time::timeout(limit, lc.stop(&selector)).await
                };
                (i, stopped)
            });
        }
        match tokio::time::timeout_at(deadline, stops.join_next()).await {
            Ok(None) => break,
            Ok(Some(Ok((i, stopped)))) => match stopped {
                Ok(Ok(r)) => guests[i].stop = Some(r),
                Ok(Err(e)) => {
                    guests[i].stop_error.get_or_insert(e);
                    if retried.insert(i) {
                        queue.push_back(i);
                    }
                }
                Err(_) => {
                    guests[i].stop_error.get_or_insert(ClientError::Deadline);
                }
            },
            // a STOP task that panicked leaves its guest without a stop record (unclean)
            Ok(Some(Err(_))) => {}
            Err(_) => {
                stops.abort_all();
                for &i in &todo {
                    if guests[i].stop.is_none() && guests[i].stop_error.is_none() {
                        guests[i].stop_error = Some(ClientError::Deadline);
                    }
                }
                break;
            }
        }
    }
}

/// Where the controller's evidence goes: `<evidence>/<run id>/<unix ms>/controller.json`.
pub fn evidence_path(evidence: &Path, run_id: &str) -> PathBuf {
    let ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    evidence.join(run_id).join(ms.to_string()).join("controller.json")
}

fn write_evidence(path: &Path, v: &Value) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| dir.display().to_string())?;
    }
    std::fs::write(path, serde_json::to_vec_pretty(v)?)
        .with_context(|| path.display().to_string())?;
    Ok(())
}

/// This process's kernel UID, from a socket pair's peer credentials (no unsafe, no `/proc`).
pub fn own_uid() -> Result<u32> {
    let (a, _b) = tokio::net::UnixStream::pair().context("socket pair for own uid")?;
    Ok(a.peer_cred().context("peer credentials")?.uid())
}

/// The whole journey. Returns the process exit code; the evidence file records every step.
pub async fn run(opts: &run::Opts, deployment: &Path) -> Result<i32> {
    // Validate the complete launch before platform probes or even refusal evidence can mutate
    // the host. Custom declarations come only from the root-owned registration, never source.
    let spec_bytes = crate::resolved::read_spec(&opts.spec)?.into_bytes();
    let spec =
        SwarmSpec::from_toml(std::str::from_utf8(&spec_bytes)?).map_err(anyhow::Error::msg)?;
    let sealed = if openswarm_record::world::BUILTIN.contains(&spec.world.name.as_str()) {
        super::register::resolve_native(&spec, None)?;
        None
    } else {
        let sealed = Descriptor::read(deployment, FileTrust::RootOwned)?;
        super::register::resolve_native(&spec, sealed.descriptor.world_manifest.as_ref())?;
        Some(sealed)
    };
    let evidence = opts.evidence.clone();
    let stamp = |run_id: &str| evidence_path(&evidence, run_id);
    let refuse = |run_id: &str, r: Refusal, extra: Value| -> Result<i32> {
        let path = stamp(run_id);
        let mut v = json!({ "outcome": "refused", "refusal": r, "message": r.to_string() });
        if let Value::Object(m) = extra {
            for (k, x) in m {
                v[k] = x;
            }
        }
        write_evidence(&path, &v)?;
        eprintln!("openswarm run: refused: {r}");
        eprintln!("openswarm run: evidence {}", path.display());
        Ok(1)
    };
    if !cfg!(target_os = "linux") {
        return refuse("unregistered", Refusal::Platform { os: std::env::consts::OS }, json!({}));
    }
    let sealed = match sealed {
        Some(sealed) => sealed,
        None => match Descriptor::read(deployment, FileTrust::RootOwned) {
            Ok(x) => x,
            Err(e) => return refuse("unregistered", Refusal::from(e), json!({})),
        },
    };
    let SealedDescriptor { descriptor, facts: file, dir } = sealed;
    let run_id = descriptor.run_id.clone();
    let exe = std::env::current_exe().context("this binary's path")?;
    let exe_digest = Digest::parse(&openswarm_record::digest::file(&exe)?)
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    let adm = match admit(descriptor, file, Peers::native, &spec_bytes, own_uid()?, &exe_digest) {
        Ok(a) => a,
        Err(r) => return refuse(&run_id, r, json!({ "descriptor_file": deployment })),
    };
    if let Err(r) = check_session_slice(adm.descriptor.roles.coordinator.uid) {
        return refuse(&run_id, r, json!({ "descriptor": adm.file }));
    }
    let bounds = Bounds::from(&adm.descriptor, &adm.spec);
    // the registry directory must still be the inode the sealed read walked to
    let retained =
        SealedDescriptor { descriptor: adm.descriptor.clone(), facts: adm.file.clone(), dir };
    if let Err(e) = retained.verify() {
        return refuse(&run_id, Refusal::from(e), json!({ "descriptor": adm.file }));
    }
    // the approved projections this role writes (LIVE_API N2): the plan before the first START,
    // the seal document last. Best effort: a failure is logged and never fails the run.
    let public = publication(&adm, deployment, opts.rid.as_deref(), own_uid()?);
    let plan_at = now_unix_ms() as i64;
    if let Err(e) = public
        .write("plan.json", &native_plan(&adm, public.rid.as_deref(), plan_at, opts.no_archive))
    {
        eprintln!("openswarm run: public/plan.json not written: {e}");
    }
    let attached = match attach(&adm.descriptor, &adm.peers, bounds.control).await {
        Ok(a) => a,
        Err(r) => {
            return refuse(&run_id, r, json!({ "descriptor": adm.file, "selected": adm.selected }))
        }
    };
    if let Err(e) = retained.verify() {
        return refuse(
            &run_id,
            Refusal::from(e),
            json!({ "descriptor": adm.file, "attached": attached }),
        );
    }
    let sock = |name: &str| adm.descriptor.sockets[name].path.clone();
    let call: Arc<dyn super::client::NativeCall> = Arc::new(UdsCall);
    let clients = Clients {
        lifecycle: Arc::new(
            HelperClient::new(
                &sock("lifecycle-control"),
                &sock("lifecycle-stop"),
                adm.peers.for_endpoint("lifecycle-control")?,
                bounds.control,
            )
            .with_warm(adm.descriptor.recipes.iter().filter(|(_, r)| r.warm).map(|(d, _)| d)),
        ),
        witness: Arc::new(WitnessVerify::new(
            &sock("witness-verify"),
            adm.peers.for_endpoint("witness-verify")?,
        )),
        gateway: Arc::new(GatewayAdminHttp::new(
            call.clone(),
            &sock("gateway-admin"),
            adm.peers.for_endpoint("gateway-admin")?,
            bounds.control,
            &adm.descriptor.run_id,
        )),
        world: Arc::new(CheckedWorldControl::new(
            call,
            &sock("world-control"),
            adm.peers.for_endpoint("world-control")?,
            bounds.control,
        )),
    };
    let (tx, rx) = watch::channel(false);
    let signals = tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            let _ = tx.send(true);
        }
        // keep the sender alive either way: a dropped sender is not a cancellation
        std::future::pending::<()>().await;
    });
    let d = drive(&adm.selected, &clients, &bounds, rx).await;
    signals.abort();
    let files = seal_table(&d, &public.dir);
    let seal_at = now_unix_ms() as i64;
    // what the run ran on, gathered now that every guest is stopped and only for an archived run
    // (#8 A5): nothing of it runs before the seal, and with `[archive]` off the seal is as before
    let provenance =
        (adm.spec.archive.enabled && !opts.no_archive).then(|| native_provenance(&adm, deployment));
    if let Err(e) = public.write(
        "seal.json",
        &native_seal(&d, public.rid.as_deref(), plan_at, seal_at, files, provenance),
    ) {
        eprintln!("openswarm run: public/seal.json not written: {e}");
    }
    let path = stamp(&run_id);
    // one value for the final line and the evidence: every selected guest's probe counts
    let probes = d.probes.clone().unwrap_or_else(|| probe_summary(&adm.selected, &d.guests));
    write_evidence(
        &path,
        &json!({
            "outcome": if d.completed { "completed" } else { "failed" },
            "probes": { "line": probes.to_string(), "summary": &probes },
            "probes_at_open_line": d.probes_at_open.as_ref().map(ToString::to_string),
            "descriptor": adm.file,
            "agents": adm.plans.len(),
            "attached": attached,
            "selected": adm.selected,
            "drive": d,
            "clients": { "lifecycle": "openswarm.lifecycle.v1 over control.sock/stop.sock", "witness": "openswarm.witness.v1 (openswarm_witness::client::WitnessClient)", "gateway_admin": "/status + /stop-admission", "world": "/control routes", "call": "uds::call_checked" },
        }),
    )?;
    eprintln!("{}", end_line(&d, &probes));
    eprintln!("openswarm run: evidence {}", path.display());
    Ok(if d.completed { 0 } else { 1 })
}

/// The controller's final log line. A completed run names the Witness verdict it recorded
/// (`drive.verdict`, the value `controller.json` and the seal carry); a failed run names the phase
/// and reason of its first failure and then that same verdict, `none` when none was recorded.
/// `drive.phase` is the last phase entered, so on success it is `verdict` and says nothing about
/// the verdict itself.
fn end_line(d: &Drive, probes: &impl std::fmt::Display) -> String {
    let verdict = match &d.verdict {
        Some(v) if v.matched => "match",
        Some(_) => "MISMATCH",
        None => "none",
    };
    if d.completed {
        format!("openswarm run: completed (verdict: {verdict}); {probes}")
    } else {
        format!(
            "openswarm run: FAILED ({}: {}; verdict: {verdict}); {probes}",
            d.phase,
            d.failure.as_deref().unwrap_or("-")
        )
    }
}

/// Where this role's approved projections go (LIVE_API N2): the run's `public/`, root 0755, with
/// `plan.json` and `seal.json` pre-created by registration and owned by the coordinator. Files are
/// written whole into the pre-created file (never created, never followed); the rid is the
/// operator's, from `--rid` or `<deployment>/config.json`, when either names one.
pub struct Publication {
    /// The run's `public/` directory.
    pub dir: PathBuf,
    /// The rid the plan and seal name, when the operator gave one.
    pub rid: Option<String>,
    uid: u32,
}

impl Publication {
    /// Write `v` as `<public>/<name>`: a regular file owned by `uid` with one link.
    pub fn write(&self, name: &str, v: &Value) -> Result<()> {
        use std::{
            io::Write as _,
            os::unix::fs::{MetadataExt as _, OpenOptionsExt as _},
        };
        let path = self.dir.join(name);
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .truncate(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&path)
            .with_context(|| format!("open {}", path.display()))?;
        let m = f.metadata()?;
        if !m.is_file() || m.uid() != self.uid || m.nlink() != 1 {
            anyhow::bail!("{} is not a regular file owned by uid {}", path.display(), self.uid);
        }
        let mut bytes = serde_json::to_vec(v)?;
        bytes.push(b'\n');
        f.write_all(&bytes)?;
        f.flush()?;
        Ok(())
    }
}

/// The run's `public/` beside the receipts' state directory, and the rid: `--rid`, else the
/// `rid` of `<deployment>/config.json` (how the operator's plan reaches the host), else none.
fn publication(adm: &Admission, deployment: &Path, rid: Option<&str>, uid: u32) -> Publication {
    let state = adm
        .descriptor
        .receipts_dir
        .parent()
        .and_then(Path::parent)
        .map_or_else(|| PathBuf::from("/nonexistent"), Path::to_path_buf);
    let configured = || {
        let dir = deployment.parent()?;
        let text = std::fs::read(dir.join("config.json")).ok()?;
        let v: Value = serde_json::from_slice(&text).ok()?;
        v["rid"].as_str().map(str::to_string)
    };
    let rid = rid.map(str::to_string).or_else(configured).filter(|r| {
        (1..=128).contains(&r.len()) &&
            !r.starts_with('.') &&
            r.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    });
    Publication { dir: state.join("public"), rid, uid }
}

/// `public/plan.json` (N2): the plan a development run writes (`openswarm.plan/1`, SPEC §5.3)
/// from the admitted spec and descriptor: slots, the world, the services, the image digest, no
/// endpoint, socket, cap or secret. With an `[archive]` table in the spec, the plan's `archive`
/// block (`{enabled, bodies, url}`, ARCHIVE_CONTRACT.md §3) says whether the host's collector
/// bundles the run; `no_archive` (the operator's `--no-archive`) turns it off for this run. The
/// token never enters: the spec names only its variable.
pub fn native_plan(adm: &Admission, rid: Option<&str>, at_ms: i64, no_archive: bool) -> Value {
    let spec = &adm.spec;
    let agents: Vec<Value> = adm
        .plans
        .iter()
        .enumerate()
        .map(|(i, p)| {
            json!({
                "agent": p.short,
                "slot": adm.descriptor.edge_slots.iter().find(|s| s.participant == p.id).map_or(i as u32 + 1, |s| s.slot),
                "client": p.client,
                "model": p.settings.get("model"),
                "policy": p.policy,
            })
        })
        .collect();
    let image = adm.descriptor.artifacts.get("guest-image");
    let mut plan = json!({
        "schema": "openswarm.plan/1",
        "live": spec.observe.live,
        "name": adm.descriptor.run_id,
        // the run directory's name (`/var/lib/openswarm/<run>`), the row's `name` (LIVE_API §3)
        "sourceName": adm.descriptor.run_id,
        "spec": spec.name,
        "world": {"name": spec.world.name, "seed": spec.world.seed, "durationS": spec.world.duration_s},
        "agents": agents,
        "services": ["edge", "world", "gateway", "witness"],
        "sandbox": {"kind": spec.sandbox.kind, "runtime": "firecracker"},
        "image": {
            "reference": image.and_then(|a| a.path.file_name()).map(|n| n.to_string_lossy().into_owned()),
            "digest": image.map(|a| a.sha256.as_str().to_string()),
        },
        "gateway": {"mode": spec.gateway.mode},
        "host": {"name": adm.descriptor.run_id, "os": std::env::consts::OS},
        "atMs": at_ms,
    });
    if let Some(r) = rid {
        plan["rid"] = json!(r);
    }
    // the call bodies the gateway publishes as `public/bodies.jsonl` (LIVE_API §9.2), from which
    // the collector builds `live/calls/`; absent otherwise, so the plan is as before
    if super::register::publishes_bodies(spec) {
        plan["gateway"]["recordBodies"] = json!(true);
    }
    // the world state record the world server was configured with (`world.json`'s `state`)
    if let Some(state) = crate::run::world_state(spec) {
        plan["world"]["state"] = state;
    }
    let a = &spec.archive;
    if *a != openswarm_proto::spec::ArchiveSpec::default() {
        plan["archive"] = json!({
            "enabled": a.enabled && !no_archive,
            "bodies": a.bodies,
            "url": a.url,
        });
    }
    plan
}

/// The seal's digest table of `public/` (#8 A8), or `None`, which leaves the run digest null.
/// The gateway and the edge append to `public/calls.jsonl` until the ledger reconciles, so the
/// drive having returned is not enough: the table is built only when the gateway's ledger
/// reconciled completely ([`Summary::reconciled_complete`]), when no producer can still write.
/// Otherwise it is omitted: a null digest, never a wrong one.
pub fn seal_table(d: &Drive, public: &Path) -> Option<serde_json::Map<String, Value>> {
    if !d.ledger.as_ref().is_some_and(Summary::reconciled_complete) {
        eprintln!(
            "openswarm run: public/seal.json has no file table: the ledger did not reconcile"
        );
        return None;
    }
    match openswarm_collector::source::seal_files(public) {
        Ok(t) => Some(t),
        Err(e) => {
            eprintln!("openswarm run: public/seal.json has no file table: {e}");
            None
        }
    }
}

/// `public/seal.json` (N2, `openswarm.seal/1`): the outcome, the wall time from the plan, the
/// Witness verdict, the agent count, when it could be built, `files`, the digest table of every
/// other `public/` file ([`openswarm_collector::source::seal_files`], #8 A8), and, for an
/// archived run, its provenance ([`native_provenance`]); the native stand-in for
/// `manifest.json` and `replay.json`.
pub fn native_seal(
    d: &Drive,
    rid: Option<&str>,
    plan_at: i64,
    at_ms: i64,
    files: Option<serde_json::Map<String, Value>>,
    provenance: Option<Value>,
) -> Value {
    let close = d.world.as_ref().and_then(|w| w.close_reason.clone());
    let mut seal = json!({
        "schema": "openswarm.seal/1",
        "atMs": at_ms,
        "outcome": {
            "ok": d.completed,
            "phase": if d.completed { "completed" } else { d.phase },
            "why": d.failure,
            "closeReason": close,
        },
        "wallMs": at_ms - plan_at,
        "verdict": {"match": d.verdict.as_ref().map(|v| v.matched), "by": "witness"},
        "agents": d.guests.iter().filter(|g| g.role == RecipeRole::Agent).count(),
    });
    if let Some(r) = rid {
        seal["rid"] = json!(r);
    }
    if let Some(f) = files {
        seal["files"] = Value::Object(f);
    }
    if let Some(p) = provenance {
        seal["provenance"] = p;
    }
    seal
}

/// The most bytes read from one registration document for the provenance.
const PROVENANCE_DOC_MAX: u64 = 4 << 20;

/// `sha256:<hex>` from `sha256:<hex>` or a bare 64 lowercase hex; `None` for anything else.
pub fn sha256_of(s: &str) -> Option<String> {
    let hex = s.strip_prefix("sha256:").unwrap_or(s);
    (hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
        .then(|| format!("sha256:{hex}"))
}

/// The version in `firecracker --version`'s first line (`Firecracker v1.10.1`): `1.10.1`.
pub fn firecracker_version(line: &str) -> Option<String> {
    let v = line.strip_prefix("Firecracker v")?.split_whitespace().next()?;
    (!v.is_empty() && v.bytes().all(|b| b.is_ascii_alphanumeric() || b".+-".contains(&b)))
        .then(|| v.to_string())
}

/// A root-owned registration document beside the descriptor, at most [`PROVENANCE_DOC_MAX`]
/// bytes, never through a symlink; `Null` when absent or unreadable.
fn registration_doc(dir: &Path, name: &str) -> Value {
    use std::{io::Read as _, os::unix::fs::OpenOptionsExt as _};
    let Ok(f) = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(dir.join(name))
    else {
        return Value::Null;
    };
    let mut raw = Vec::new();
    if f.take(PROVENANCE_DOC_MAX + 1).read_to_end(&mut raw).is_err() ||
        raw.len() as u64 > PROVENANCE_DOC_MAX
    {
        return Value::Null;
    }
    serde_json::from_slice(&raw).unwrap_or(Value::Null)
}

/// One of the operator's claims in `<deployment>/config.json` (`{"claims": {key: hex}}`, written by
/// the host workflow): what its lock says the run is made from. Exactly `n` lowercase hex, else
/// `None`. A file and not flags, so a controller that predates a key ignores it rather than
/// refusing the run; recorded as a claim, never checked on the host.
pub fn config_claim(config: &Value, key: &str, n: usize) -> Option<String> {
    config["claims"][key]
        .as_str()
        .filter(|v| {
            v.len() == n && v.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        })
        .map(str::to_string)
}

/// `public/seal.json`'s `provenance` (`provenance.json`, #8 A5): what this run ran on, from what
/// the host holds at the seal and nothing guessed. This binary's version and commit; every
/// registered artifact's sha256 from the admitted descriptor (`openswarm`, `kernel`,
/// `firecracker`, `jailer`, `guest-image`, `world-image`, the pinned clients); the firecracker
/// version from the pinned binary's `--version` ([`openswarm_record::host::command_output`]:
/// bounded in time and bytes, absent on any failure); the world (spec name and seed, the
/// registered declaration's entry and api, else the live world recipe's entry or built-in name,
/// the resolved params) and the bundle, SDK, Python and
/// spec digests from the root-owned `witness.json`; the agent image's launch-manifest digest from
/// `helper.json`; the machine ([`openswarm_record::host::facts`]); and the operator's claims
/// (`controller`) from `<deployment>/config.json`'s `claims`, which the host workflow writes
/// beside the descriptor ([`config_claim`]). A value the host does not hold is absent, never
/// null.
pub fn native_provenance(adm: &Admission, deployment: &Path) -> Value {
    let d = &adm.descriptor;
    let dir = deployment.parent().unwrap_or(Path::new("/nonexistent"));
    let witness = registration_doc(dir, "witness.json");
    let helper = registration_doc(dir, "helper.json");
    let config = registration_doc(dir, "config.json");
    let mut p = serde_json::Map::new();
    let mut openswarm = json!({"version": env!("CARGO_PKG_VERSION")});
    if let Some(c) = option_env!("OPENSWARM_COMMIT").filter(|c| !c.is_empty()) {
        openswarm["commit"] = c.into();
    }
    if let Some(a) = d.artifacts.get("openswarm") {
        openswarm["sha256"] = a.sha256.as_str().into();
    }
    p.insert("openswarm".into(), openswarm);
    let artifacts: serde_json::Map<String, Value> = d
        .artifacts
        .iter()
        .filter_map(|(n, a)| Some((n.clone(), sha256_of(a.sha256.as_str())?.into())))
        .collect();
    p.insert("artifacts".into(), artifacts.into());
    if let Some(v) = d.artifacts.get("firecracker").and_then(|a| {
        openswarm_record::host::command_output(&a.path, &["--version"])
            .and_then(|l| firecracker_version(&l))
    }) {
        p.insert("firecracker".into(), json!({ "version": v }));
    }
    let mut world = json!({ "name": adm.spec.world.name });
    if let Some(seed) = adm.spec.world.seed.as_ref().filter(|v| !v.is_null()) {
        world["seed"] = seed.clone();
    }
    if let Some(m) = d.world_manifest.as_ref() {
        for k in ["entry", "api"] {
            if let Some(v) = m.get(k).filter(|v| !v.is_null()) {
                world[k] = v.clone();
            }
        }
    }
    // without a declaration, what the world guest loads: the registered live world recipe's
    // bundle entry, or the built-in's name (`settings.world`)
    if world.get("entry").is_none() &&
        let Some(e) = helper["recipes"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|r| r["role"] == "live_world")
            .and_then(|r| r["settings"]["entry"].as_str().or(r["settings"]["world"].as_str()))
            .filter(|e| !e.is_empty() && e.len() <= 256)
    {
        world["entry"] = e.into();
    }
    if let Some(params) = witness["engine_config"].get("params").filter(|v| v.is_object()) {
        world["params"] = params.clone();
    }
    if let Some(b) = witness["bundle_sha256"].as_str().and_then(sha256_of) {
        world["bundleSha256"] = b.into();
    }
    world["specSha256"] = d.spec_digest.as_str().into();
    p.insert("world".into(), world);
    for (key, field) in [("sdk", "sdk_sha256"), ("python", "python_sha256")] {
        if let Some(h) = witness[field].as_str().and_then(sha256_of) {
            p.insert(key.into(), json!({ "sha256": h }));
        }
    }
    let launches = helper["recipes"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|r| r["role"] == "agent")
        .and_then(|r| r["launches_digest"].as_str())
        .and_then(sha256_of);
    if let Some(l) = launches {
        p.insert("image".into(), json!({ "launchesDigest": l }));
    }
    p.insert("host".into(), openswarm_record::host::facts());
    let claim = |key: &str, n: usize| config_claim(&config, key, n);
    let mut controller = serde_json::Map::new();
    if let Some(l) = claim("lock_sha256", 64) {
        controller.insert("lockSha256".into(), format!("sha256:{l}").into());
    }
    let mut kit = serde_json::Map::new();
    if let Some(k) = claim("kit_digest", 64) {
        kit.insert("digest".into(), format!("sha256:{k}").into());
    }
    if let Some(k) = claim("kit_source", 64) {
        kit.insert("source".into(), format!("sha256:{k}").into());
    }
    if let Some(k) = claim("kit_commit", 40) {
        kit.insert("commit".into(), k.into());
    }
    if !kit.is_empty() {
        controller.insert("kit".into(), kit.into());
    }
    if !controller.is_empty() {
        p.insert("controller".into(), controller.into());
    }
    Value::Object(p)
}

/// Summaries the tests share.
#[cfg(test)]
pub fn summarize(d: &Drive) -> std::collections::BTreeMap<&'static str, Value> {
    std::collections::BTreeMap::from([
        ("phase", json!(d.phase)),
        ("failure", json!(d.failure)),
        ("completed", json!(d.completed)),
        ("guests", json!(d.guests.len())),
        ("emergency", json!(d.guests.iter().filter(|g| g.emergency).count())),
    ])
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use openswarm_sandbox::BoxFut;
    use openswarm_service_auth::{ExpectedPeer, PeerProfile};

    use super::{
        super::{
            client::{
                Described, FactsPage, GatewayAdmin, LifecycleClient, Started, Status, VmState,
                WitnessClient, WorldControl,
            },
            descriptor::fixture,
        },
        *,
    };

    const SPEC: &str = "name = \"native-two\"\n[world]\nname = \"market\"\nduration_s = 2\n[agents]\ncount = 2\nclient = \"scripted\"\n[sandbox]\nkind = \"firecracker\"\nstart_parallel = 1\n";

    fn facts() -> FileFacts {
        FileFacts {
            path: "/etc/openswarm/deployments/run-1/deployment.json".into(),
            bytes: 1,
            trust: "root-owned",
            digest: Digest::of(b"d"),
        }
    }

    fn registered(spec: &str) -> (Descriptor, Digest) {
        let mut d = fixture::descriptor();
        d.spec_digest = Digest::of(spec.as_bytes());
        let exe = fixture::digest(10);
        (d, exe)
    }

    #[test]
    fn admission_binds_uid_binary_spec_and_recipes() {
        let (d, exe) = registered(SPEC);
        let a = admit(d.clone(), facts(), Peers::development, SPEC.as_bytes(), 2001, &exe).unwrap();
        assert_eq!(a.peers.uid(ServiceRole::Coordinator), 2001);
        assert_eq!(a.selected.len(), 4);
        assert_eq!(a.selected[0].participant, "local/agent-1");
        assert_eq!(a.selected[3].role, RecipeRole::WorldReplay);
        assert!(matches!(
            admit(d.clone(), facts(), Peers::development, SPEC.as_bytes(), 2002, &exe),
            Err(Refusal::CoordinatorUid { expected: 2001, actual: 2002 })
        ));
        assert!(matches!(
            admit(d.clone(), facts(), Peers::development, SPEC.as_bytes(), 0, &exe),
            Err(Refusal::CoordinatorUid { .. })
        ));
        assert!(matches!(
            admit(
                d.clone(),
                facts(),
                Peers::development,
                SPEC.as_bytes(),
                2001,
                &fixture::digest(99)
            ),
            Err(Refusal::Binary { .. })
        ));
        let changed = SPEC.replace("count = 2", "count = 3");
        assert!(matches!(
            admit(d, facts(), Peers::development, changed.as_bytes(), 2001, &exe),
            Err(Refusal::Spec { .. })
        ));
        let three = registered(&changed).0;
        assert!(matches!(
            admit(three, facts(), Peers::development, changed.as_bytes(), 2001, &exe),
            Err(Refusal::UnregisteredRecipe { participant, role: RecipeRole::Agent }) if participant == "local/agent-3"
        ));
        for kind in ["process", "docker", "apple"] {
            let spec = SPEC
                .replace("kind = \"firecracker\"", &format!("kind = \"{kind}\"\nreason = \"dev\""));
            let d = registered(&spec).0;
            assert!(
                matches!(admit(d, facts(), Peers::development, spec.as_bytes(), 2001, &exe), Err(Refusal::HostProc { kind: k }) if k == kind)
            );
        }
        let junk = "not toml [";
        let d = registered(junk).0;
        assert!(matches!(
            admit(d, facts(), Peers::development, junk.as_bytes(), 2001, &exe),
            Err(Refusal::SpecInvalid(_))
        ));
        let mut d = registered(SPEC).0;
        d.recipes.remove(&fixture::digest(0x51));
        // bypasses validate on purpose: admission itself must notice the missing world recipe
        assert!(matches!(
            admit(d, facts(), Peers::development, SPEC.as_bytes(), 2001, &exe),
            Err(Refusal::UnregisteredRecipe { role: RecipeRole::WorldReplay, .. })
        ));
    }

    #[test]
    fn admission_refuses_colliding_or_root_role_uids_even_unvalidated() {
        let (mut d, exe) = registered(SPEC);
        d.roles.witness.uid = d.roles.edge.uid;
        assert!(matches!(
            admit(d, facts(), Peers::development, SPEC.as_bytes(), 2001, &exe),
            Err(Refusal::Peer(m)) if m.contains("share UID 2002")
        ));
        let (mut d, exe) = registered(SPEC);
        d.roles.gateway.uid = 0;
        assert!(matches!(
            admit(d, facts(), Peers::development, SPEC.as_bytes(), 2001, &exe),
            Err(Refusal::Peer(m)) if m.contains("must not use root")
        ));
    }

    /// Records the expectation of every call; proves the world client asks `Peers`, nothing else.
    struct Recording(Mutex<Vec<(String, u32, PeerProfile)>>);
    impl super::super::client::NativeCall for Recording {
        fn call_checked<'a>(
            &'a self,
            _sock: &'a Path,
            expected: ExpectedPeer,
            _method: &'a str,
            path: &'a str,
            _body: &'a str,
            _limit: Duration,
        ) -> BoxFut<'a, Result<(u16, Vec<u8>), ClientError>> {
            Box::pin(async move {
                self.0.lock().unwrap().push((path.into(), expected.uid(), expected.profile()));
                Ok((200, b"{\"ok\":true,\"opened\":true,\"state\":\"closed\"}".to_vec()))
            })
        }
    }

    #[tokio::test]
    async fn every_world_control_call_carries_the_role_maps_expectation() {
        let (d, exe) = registered(SPEC);
        let a = admit(d, facts(), Peers::development, SPEC.as_bytes(), 2001, &exe).unwrap();
        let rec = Arc::new(Recording(Mutex::new(Vec::new())));
        let w = CheckedWorldControl::new(
            rec.clone(),
            &a.descriptor.sockets["world-control"].path,
            a.peers.for_endpoint("world-control").unwrap(),
            Duration::from_secs(1),
        );
        w.open().await.unwrap();
        w.state().await.unwrap();
        w.close("x").await.unwrap();
        let calls = rec.0.lock().unwrap().clone();
        assert_eq!(calls.len(), 3);
        let want = a.peers.roles().uid(ServiceRole::World);
        assert!(
            calls.iter().all(|(_, uid, p)| *uid == want && *p == a.peers.profile()),
            "{calls:?}"
        );
        assert_eq!(want, 2003);
    }

    /// The seal's provenance (#8 A5): every registered artifact as `sha256:<hex>`, the world and
    /// image digests from the root-owned registration documents, the machine and the operator's
    /// claims; a document the host lacks leaves its fields absent, never null.
    #[test]
    fn the_native_provenance_names_what_the_host_holds_and_nothing_else() {
        let (d, exe) = registered(SPEC);
        let adm = admit(d, facts(), Peers::development, SPEC.as_bytes(), 2001, &exe).unwrap();
        let dir = std::env::temp_dir().join(format!("osw-provenance-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let deployment = dir.join("deployment.json");
        let hex = |c: char| c.to_string().repeat(64);
        // nothing beside the descriptor: the registration's digests are absent, never guessed
        let bare = native_provenance(&adm, &deployment);
        assert!(bare.get("sdk").is_none() && bare.get("image").is_none());
        assert!(bare.get("controller").is_none() && bare["world"].get("bundleSha256").is_none());
        std::fs::write(
            dir.join("witness.json"),
            json!({"bundle_sha256": hex('b'), "sdk_sha256": hex('c'), "python_sha256": hex('d'),
                   "engine_config": {"params": {"rounds": 3}}})
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            dir.join("helper.json"),
            json!({"recipes": [{"role": "live_world", "launches_digest": hex('e'),
                                "settings": {"world": "market"}},
                               {"role": "agent", "launches_digest": format!("sha256:{}", hex('f'))}]})
            .to_string(),
        )
        .unwrap();
        // the host workflow's config.json: the rid and the claims; a malformed claim is dropped
        std::fs::write(
            dir.join("config.json"),
            json!({"rid": "01JCONFIGURED", "claims": {"lock_sha256": hex('1'), "kit_digest": hex('2'),
                   "kit_source": "not hex", "kit_commit": "3".repeat(40)}})
            .to_string(),
        )
        .unwrap();
        let p = native_provenance(&adm, &deployment);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(p["openswarm"]["version"], env!("CARGO_PKG_VERSION"));
        for name in ["openswarm", "kernel", "firecracker", "jailer", "guest-image"] {
            let h = p["artifacts"][name].as_str().unwrap();
            assert!(sha256_of(h).as_deref() == Some(h), "{name}: {h}");
        }
        // the fixture's firecracker path does not exist: no version, and no guess
        assert!(p.get("firecracker").is_none());
        assert_eq!(p["world"]["name"], "market");
        assert_eq!(p["world"]["entry"], "market", "a built-in's name, from the live world recipe");
        assert_eq!(p["world"]["params"], json!({"rounds": 3}));
        assert_eq!(p["world"]["bundleSha256"], format!("sha256:{}", hex('b')));
        assert_eq!(p["world"]["specSha256"], adm.descriptor.spec_digest.as_str());
        assert_eq!(p["sdk"]["sha256"], format!("sha256:{}", hex('c')));
        assert_eq!(p["python"]["sha256"], format!("sha256:{}", hex('d')));
        assert_eq!(p["image"]["launchesDigest"], format!("sha256:{}", hex('f')));
        assert_eq!(p["host"]["os"], std::env::consts::OS);
        assert_eq!(
            p["controller"],
            json!({"lockSha256": format!("sha256:{}", hex('1')),
                   "kit": {"digest": format!("sha256:{}", hex('2')), "commit": "3".repeat(40)}})
        );
        fn no_null(v: &Value) -> bool {
            match v {
                Value::Null => false,
                Value::Object(m) => m.values().all(no_null),
                Value::Array(a) => a.iter().all(no_null),
                _ => true,
            }
        }
        assert!(no_null(&p), "{p}");
        assert_eq!(firecracker_version("Firecracker v1.10.1"), Some("1.10.1".into()));
        assert_eq!(firecracker_version("Firecracker v1.7.0-dev extra"), Some("1.7.0-dev".into()));
        assert_eq!(firecracker_version("firecracker 1.0"), None);
        assert_eq!(sha256_of("AB"), None);
    }

    /// `public/plan.json` and `public/seal.json` (N2): the plan's slots, world, image and rid,
    /// nothing of a socket, cap or secret; the seal's outcome, wall time and the Witness verdict;
    /// the rid from `--rid` first, else the deployment's `config.json`, else none.
    #[test]
    fn the_native_plan_and_seal_name_the_run_without_secrets() {
        let (d, exe) = registered(SPEC);
        let adm = admit(d, facts(), Peers::development, SPEC.as_bytes(), 2001, &exe).unwrap();
        let plan = native_plan(&adm, Some("01J9ZTESTRID0000000000000"), 5_000, false);
        assert_eq!(plan["schema"], "openswarm.plan/1");
        assert!(plan.get("archive").is_none(), "no [archive] in the spec, no block in the plan");
        assert_eq!(plan["rid"], "01J9ZTESTRID0000000000000");
        assert_eq!(plan["atMs"], 5_000);
        assert_eq!(plan["sourceName"], plan["name"], "the run directory's name, for the row");
        assert_eq!(plan["world"]["name"], "market");
        assert!(plan["world"].get("state").is_none(), "no world state record, no archive: no key");
        assert_eq!(plan["sandbox"]["kind"], "firecracker");
        let agents = plan["agents"].as_array().unwrap();
        assert_eq!(agents.len(), 2);
        assert_eq!(
            (agents[0]["agent"].as_str(), agents[0]["slot"].as_u64()),
            (Some("agent-1"), Some(1))
        );
        assert_eq!(
            (agents[1]["agent"].as_str(), agents[1]["slot"].as_u64()),
            (Some("agent-2"), Some(2))
        );
        assert!(plan["image"]["digest"].as_str().unwrap().starts_with("sha256:"));
        let text = plan.to_string();
        for bad in ["sock", "secret", "/run/", "key", "uid", "cap"] {
            assert!(!text.contains(bad), "the plan carries {bad}: {text}");
        }
        assert!(native_plan(&adm, None, 1, false).get("rid").is_none());
        // an [archive] table reaches the plan as its block; --no-archive turns it off, the token
        // variable's name never enters
        let archived = format!(
            "{SPEC}\n[archive]\nenabled = true\nurl = \"https://a.example/v1\"\ntoken_env = \"MY_TOKEN_VAR\"\n"
        );
        let (d2, exe2) = registered(&archived);
        let adm2 =
            admit(d2, facts(), Peers::development, archived.as_bytes(), 2001, &exe2).unwrap();
        let on = native_plan(&adm2, None, 1, false);
        assert_eq!(
            on["archive"],
            json!({"enabled": true, "bodies": true, "url": "https://a.example/v1"})
        );
        assert!(!on.to_string().contains("MY_TOKEN_VAR"));
        // `[world] state` unset follows `[archive] enabled` (spec.md): the plan names the world
        // state record the world server's config asks for, with its defaults
        assert_eq!(on["world"]["state"], json!({"every": 1024, "maxBytes": 262_144}));
        assert_eq!(Some(&on["world"]["state"]), crate::run::world_state(&adm2.spec).as_ref());
        let off = native_plan(&adm2, None, 1, true);
        assert_eq!(off["archive"]["enabled"], false);
        // the plan says `recordBodies` only when the gateway publishes `public/bodies.jsonl`
        // (record_bodies with archiving on, `register::publishes_bodies`); otherwise as before
        assert!(on["gateway"].get("recordBodies").is_none(), "{on}");
        let recorded = format!("{archived}[gateway]\nrecord_bodies = true\n");
        let (d3, exe3) = registered(&recorded);
        let adm3 =
            admit(d3, facts(), Peers::development, recorded.as_bytes(), 2001, &exe3).unwrap();
        assert_eq!(native_plan(&adm3, None, 1, false)["gateway"]["recordBodies"], true);
        let unarchived = format!("{SPEC}[gateway]\nrecord_bodies = true\n");
        let (d4, exe4) = registered(&unarchived);
        let adm4 =
            admit(d4, facts(), Peers::development, unarchived.as_bytes(), 2001, &exe4).unwrap();
        assert!(native_plan(&adm4, None, 1, false)["gateway"].get("recordBodies").is_none());

        let drive = Drive {
            phase: "completion",
            failure: None,
            guests: Vec::new(),
            world: None,
            witness: Some("accepted".into()),
            verdict: None,
            ledger: None,
            probes_at_open: None,
            probes: None,
            completed: true,
        };
        let table = serde_json::Map::from_iter([(
            "public/plan.json".to_string(),
            json!(format!("sha256:{}", "a".repeat(64))),
        )]);
        let seal = native_seal(
            &drive,
            Some("r"),
            1_000,
            7_000,
            Some(table.clone()),
            Some(json!({"host": {}})),
        );
        assert_eq!(seal["schema"], "openswarm.seal/1");
        assert_eq!((seal["atMs"].as_i64(), seal["wallMs"].as_i64()), (Some(7_000), Some(6_000)));
        assert_eq!(
            seal["outcome"],
            json!({"ok": true, "phase": "completed", "why": null, "closeReason": null})
        );
        assert_eq!(seal["verdict"], json!({"match": null, "by": "witness"}));
        assert_eq!(seal["rid"], "r");
        assert_eq!(seal["files"], Value::Object(table));
        assert_eq!(seal["provenance"], json!({"host": {}}));
        let failed =
            Drive { failure: Some("world never closed".into()), completed: false, ..drive };
        let seal = native_seal(&failed, None, 1_000, 2_000, None, None);
        assert!(seal.get("provenance").is_none(), "an unarchived run's seal is as before");
        assert_eq!(seal["outcome"]["ok"], false);
        assert_eq!(seal["outcome"]["phase"], "completion");
        assert_eq!(seal["outcome"]["why"], "world never closed");
        assert!(seal.get("rid").is_none());
        assert!(seal.get("files").is_none(), "no table, no key: the run digest stays null");

        // the table is built only from a fully reconciled ledger: a null digest, never a wrong one
        let public = std::env::temp_dir().join(format!("osw-seal-table-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&public);
        std::fs::create_dir_all(&public).unwrap();
        std::fs::write(public.join("plan.json"), b"{}\n").unwrap();
        std::fs::write(public.join("calls.jsonl"), b"").unwrap();
        let no_ledger = Drive { ledger: None, ..failed };
        assert!(seal_table(&no_ledger, &public).is_none(), "no ledger status, no table");
        let mut held = ledger();
        held.held_reservations = 1;
        let unreconciled = Drive { ledger: Some(held), ..no_ledger };
        assert!(seal_table(&unreconciled, &public).is_none(), "calls may still be appended");
        let reconciled = Drive { ledger: Some(ledger()), ..unreconciled };
        let table = seal_table(&reconciled, &public).expect("a reconciled ledger gives a table");
        assert!(table.contains_key("public/plan.json") && table.contains_key("public/calls.jsonl"));
        let _ = std::fs::remove_dir_all(&public);

        // the rid's sources
        let dir = std::env::temp_dir().join(format!("osw-publication-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let deployment = dir.join("deployment.json");
        assert_eq!(
            publication(&adm, &deployment, Some("01JEXPLICIT"), 2001).rid.as_deref(),
            Some("01JEXPLICIT")
        );
        assert_eq!(publication(&adm, &deployment, None, 2001).rid, None);
        std::fs::write(dir.join("config.json"), b"{\"rid\": \"01JCONFIGURED\"}").unwrap();
        assert_eq!(
            publication(&adm, &deployment, None, 2001).rid.as_deref(),
            Some("01JCONFIGURED")
        );
        assert_eq!(
            publication(&adm, &deployment, Some("01JEXPLICIT"), 2001).rid.as_deref(),
            Some("01JEXPLICIT")
        );
        assert_eq!(
            publication(&adm, &deployment, Some("../bad"), 2001).rid,
            None,
            "an unsafe rid is dropped"
        );
        assert!(publication(&adm, &deployment, None, 2001).dir.ends_with("public"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn refusals_serialize_as_evidence() {
        let v = serde_json::to_value(Refusal::CoordinatorUid { expected: 1, actual: 2 }).unwrap();
        assert_eq!(v["refusal"], "coordinator-uid");
        assert_eq!(v["actual"], 2);
        assert!(Refusal::NoDeployment.to_string().contains("needs a registered deployment"));
    }

    #[tokio::test]
    async fn attach_refuses_a_missing_or_wrong_peer() {
        let d = fixture::descriptor();
        let r = attach(&d, &Peers::native(&d).unwrap(), Duration::from_millis(200)).await;
        if cfg!(target_os = "linux") {
            // the fixture's sockets do not exist here: a connect failure before any byte
            assert!(
                matches!(r, Err(Refusal::Attach { endpoint, .. }) if endpoint == "lifecycle-control")
            );
        } else {
            assert!(matches!(r, Err(Refusal::Peer(_))));
        }
        // the development profile on a missing socket: the same typed refusal, before any byte
        let r = attach(&d, &Peers::development(&d).unwrap(), Duration::from_millis(200)).await;
        assert!(
            matches!(r, Err(Refusal::Attach { endpoint, .. }) if endpoint == "lifecycle-control")
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn attach_wrong_peer_uid_sends_no_bytes() {
        // a live listener under this test's uid, registered as the world (2003): the probe must
        // refuse at the kernel credential check and the listener must receive zero bytes
        let dir = std::env::temp_dir().join(format!("osw-attach-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut d = fixture::descriptor();
        for (_, e) in d.sockets.iter_mut() {
            e.path = dir.join("s.sock");
        }
        let listener = tokio::net::UnixListener::bind(dir.join("s.sock")).unwrap();
        let got = tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 1];
            tokio::time::timeout(
                Duration::from_millis(300),
                tokio::io::AsyncReadExt::read(&mut s, &mut buf),
            )
            .await
        });
        let r = attach(&d, &Peers::native(&d).unwrap(), Duration::from_millis(500)).await;
        assert!(matches!(r, Err(Refusal::Attach { .. })), "{r:?}");
        let bytes = got.await.unwrap();
        assert!(matches!(bytes, Ok(Ok(0)) | Err(_)), "listener saw bytes: {bytes:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A scripted helper, witness, gateway and world for the drive. Every verb is logged.
    #[derive(Default)]
    struct Script {
        log: Mutex<Vec<String>>,
        fail_start_of: Option<&'static str>,
        hang_start_of: Option<&'static str>,
        /// This guest's STOP (normal or emergency) never answers.
        hang_stop_of: Option<&'static str>,
        /// This guest's first STOP is refused `CleanupIncomplete`; later ones succeed.
        refuse_stop_once_of: Option<&'static str>,
        stop_refused: Mutex<bool>,
        /// The replay guest's first page withholds `ready` this many times (a slow boot).
        replay_ready_delay: Mutex<u32>,
        /// Emergency STOPs in flight now and at most (each held briefly to overlap).
        emergency_in_flight: Mutex<usize>,
        peak_emergency: Mutex<usize>,
        witness_down: bool,
        unknown_outcome_of: Option<&'static str>,
        /// The state STATUS reports for a resolved unknown START outcome (default Running).
        status_state: Option<VmState>,
        /// Root's FACTS for this guest end failed before it is ready.
        failed_facts_of: Option<&'static str>,
        /// This guest's direct START outcome carries this state instead of Running.
        started_state_of: Option<(&'static str, VmState)>,
        /// Root's FACTS for this guest end complete before it reports `ready`.
        ended_early_of: Option<&'static str>,
        /// (guest label, exit code, then a healthy retry): that guest's episode exits non-zero.
        exit_of: Option<(&'static str, i32, bool)>,
        /// Both world guests' episodes end cancelled (signalled at the close), not exit 0.
        worlds_cancelled: bool,
        /// (guest label, episodes as (state, exit code, signal)): that guest's root episodes.
        episodes_of: Option<(&'static str, Vec<Ep>)>,
        world: Mutex<WorldState>,
        auto_close: bool,
        /// Guests report `done` only once the world is closed (a run in progress).
        hold_done: bool,
        /// The gateway's ledger still holds a reservation at the end.
        ledger_held: bool,
        /// Root reports an episode whose cgroup was not empty.
        unclean_episode: bool,
        /// The Witness's replay comparison does not match.
        replay_mismatch: bool,
        /// Root reports a surviving process in the replay world.
        replay_survivor: bool,
        /// world-control refuses every call until the live world VM was STARTed.
        world_gated: bool,
        /// The world VM exists, but the world API cannot answer its readiness request.
        world_state_refused: bool,
        world_state_pending: bool,
        /// `verdict` answers `pending` this many times before publishing.
        verdict_pending: u32,
        /// The published verdict names a live handle this run never started.
        verdict_foreign: bool,
        /// (guest label, probe name): root's page leaves that required probe out.
        drop_probe_of: Option<(&'static str, &'static str)>,
        /// (guest label, probe name): root reports that required probe skipped.
        skip_probe_of: Option<(&'static str, &'static str)>,
        /// (guest label, probe name): root reports that required probe failed.
        fail_probe_of: Option<(&'static str, &'static str)>,
        /// (label, START id, handle, recipe hex) per START root accepted.
        starts: Mutex<Vec<(String, String, String, String)>>,
        replay_polls: Mutex<u32>,
        verdicts: Mutex<u32>,
        /// Agent recipes beyond the fixture's two: digest -> participant.
        extra: std::collections::BTreeMap<Digest, String>,
        /// STARTs in flight now; the strict helper refuses beyond `CONCURRENT_STARTS`.
        in_flight: Mutex<usize>,
        peak_in_flight: Mutex<usize>,
    }

    /// One scripted root episode: (state, exit code, signal).
    type Ep = (openswarm_proto::EpisodeState, Option<i32>, Option<i32>);

    /// The registered helper's ceiling the strict fake enforces.
    const CONCURRENT_STARTS: usize = 2;

    fn ledger() -> Summary {
        Summary {
            complete: true,
            reconciled: true,
            sealed: true,
            spend_reconciled: true,
            journal_digest: Some("a".repeat(64)),
            calls: 2,
            held_reservations: 0,
            unknown_settlements: 0,
            uncertain_settlements: 0,
            budget_violations: 0,
            storage_failures: 0,
            blocked: false,
            secrets_profile: "native".into(),
            format_version: 2,
            run: "run-1".into(),
            last_seq: 4,
            agents: std::collections::BTreeMap::new(),
        }
    }

    impl Script {
        fn note(&self, s: String) {
            self.log.lock().unwrap().push(s);
        }
        fn log(&self) -> Vec<String> {
            self.log.lock().unwrap().clone()
        }
        fn handle_for(id: &StartId) -> VmHandle {
            VmHandle::parse(&format!("{}{}", &id.as_str()[..16], "f".repeat(16))).unwrap()
        }
        /// `world`, `replay` or the agent id a selector or handle belongs to.
        fn label_of(&self, key: &str) -> String {
            let starts = self.starts.lock().unwrap();
            starts
                .iter()
                .find(|(_, id, h, _)| id == key || h == key)
                .map_or_else(|| "?".into(), |(l, ..)| l.clone())
        }
        fn info(&self, recipe: &Digest) -> (RecipeRole, String) {
            match fixture::descriptor().recipes.get(recipe) {
                Some(r) => (r.role, r.participant.clone()),
                None => (RecipeRole::Agent, self.extra[recipe].clone()),
            }
        }
        async fn started_inner(
            &self,
            recipe: &Digest,
            id: &StartId,
            who: String,
        ) -> Result<Started, ClientError> {
            self.note(format!("start {who}"));
            // overlap with any concurrent START, as a real dispatch would
            tokio::time::sleep(Duration::from_millis(2)).await;
            let handle = Self::handle_for(id);
            self.starts.lock().unwrap().push((
                who.clone(),
                id.as_str().into(),
                handle.as_str().into(),
                recipe.as_str().trim_start_matches("sha256:").into(),
            ));
            if self.fail_start_of == Some(who.as_str()) {
                return Err(ClientError::Refused);
            }
            if self.hang_start_of == Some(who.as_str()) {
                std::future::pending::<()>().await;
            }
            if self.unknown_outcome_of == Some(who.as_str()) {
                return Err(ClientError::UnknownOutcome);
            }
            self.note(format!("started {who}"));
            let state = match self.started_state_of {
                Some((w, st)) if w == who => st,
                _ => VmState::Running,
            };
            Ok(Started { handle, state })
        }
        /// Root's probe facts for a guest, as `swarm-init` reports them: its kind's whole
        /// required set passed, less the scripted drop or skip.
        fn probes_of(&self, label: &str) -> Vec<RootFact> {
            let kind = if label == "world" || label == "replay" {
                GuestKind::World
            } else {
                GuestKind::Agent
            };
            kind.required()
                .filter(|n| self.drop_probe_of != Some((label, n)))
                .map(|n| RootFact::Probe {
                    name: n.into(),
                    ok: self.fail_probe_of != Some((label, n)),
                    detail: if self.skip_probe_of == Some((label, n)) {
                        "skipped: scripted".into()
                    } else {
                        String::new()
                    },
                })
                .collect()
        }
        fn label_sel(&self, sel: &Selector) -> String {
            match sel {
                Selector::Handle(h) => self.label_of(h.as_str()),
                Selector::StartId(id) => self.label_of(id.as_str()),
            }
        }
        fn started(&self, label: &str) -> bool {
            self.starts.lock().unwrap().iter().any(|(l, ..)| l == label)
        }
        fn stopped(&self, label: &str) -> bool {
            self.log().contains(&format!("stop handle {label}"))
        }
        fn identity(&self, label: &str) -> openswarm_witness::GuestIdentity {
            let starts = self.starts.lock().unwrap();
            let (_, _, h, r) = starts.iter().find(|(l, ..)| l == label).unwrap();
            openswarm_witness::GuestIdentity {
                handle: serde_json::from_value(json!(h)).unwrap(),
                recipe: serde_json::from_value(json!(r)).unwrap(),
                survivors: 0,
                stop_receipt_sha256: format!("sha256:{}", "ab".repeat(32)),
            }
        }
    }

    impl LifecycleClient for Script {
        fn describe<'a>(
            &'a self,
            recipe: &'a Digest,
        ) -> BoxFut<'a, Result<Described, ClientError>> {
            Box::pin(async move {
                let (role, participant) = self.info(recipe);
                Ok(Described {
                    recipe: recipe.clone(),
                    role,
                    participant,
                    image: fixture::digest(14),
                })
            })
        }
        fn start<'a>(
            &'a self,
            recipe: &'a Digest,
            id: &'a StartId,
        ) -> BoxFut<'a, Result<Started, ClientError>> {
            Box::pin(async move {
                let (role, participant) = self.info(recipe);
                let who =
                    if role == RecipeRole::WorldReplay { "replay".to_owned() } else { participant };
                {
                    // the strict helper: an excess in-flight START is refused, never queued
                    let mut n = self.in_flight.lock().unwrap();
                    if *n >= CONCURRENT_STARTS {
                        self.note(format!("start refused {who}: concurrent starts"));
                        return Err(ClientError::Refused);
                    }
                    *n += 1;
                    let mut peak = self.peak_in_flight.lock().unwrap();
                    *peak = (*peak).max(*n);
                }
                let r = self.started_inner(recipe, id, who).await;
                *self.in_flight.lock().unwrap() -= 1;
                r
            })
        }
        fn status<'a>(&'a self, sel: &'a Selector) -> BoxFut<'a, Result<Status, ClientError>> {
            Box::pin(async move {
                self.note("status".into());
                let Selector::StartId(id) = sel else { return Err(ClientError::Invalid) };
                let state = self.status_state.unwrap_or(VmState::Running);
                Ok(Status { state, handle: Some(Self::handle_for(id)) })
            })
        }
        fn facts<'a>(
            &'a self,
            h: &'a VmHandle,
            cursor: u64,
        ) -> BoxFut<'a, Result<FactsPage, ClientError>> {
            Box::pin(async move {
                if self.failed_facts_of.is_some_and(|w| self.label_of(h.as_str()) == w) {
                    return Ok(FactsPage { facts: vec![], next: cursor, end: FactsEnd::Failed });
                }
                if self.ended_early_of.is_some_and(|w| self.label_of(h.as_str()) == w) {
                    return Ok(FactsPage { facts: vec![], next: cursor, end: FactsEnd::Complete });
                }
                if cursor == 0 && self.label_of(h.as_str()) == "replay" {
                    let mut delay = self.replay_ready_delay.lock().unwrap();
                    if *delay > 0 {
                        *delay -= 1;
                        return Ok(FactsPage { facts: vec![], next: 0, end: FactsEnd::Open });
                    }
                    drop(delay);
                    self.note("replay ready served".into());
                }
                if cursor == 1 && self.hold_done && !self.world.lock().unwrap().closed {
                    return Ok(FactsPage { facts: vec![], next: 1, end: FactsEnd::Open });
                }
                Ok(match cursor {
                    0 => FactsPage {
                        facts: {
                            let mut facts = self.probes_of(&self.label_of(h.as_str()));
                            facts.push(RootFact::Ready {});
                            facts
                        },
                        next: 1,
                        end: FactsEnd::Open,
                    },
                    1 => FactsPage {
                        facts: {
                            use openswarm_proto::EpisodeState as E;
                            let label = self.label_of(h.as_str());
                            let world = label == "world" || label == "replay";
                            let eps = match (&self.episodes_of, self.exit_of) {
                                (Some((w, eps)), _) if *w == label => eps.clone(),
                                (_, Some((w, code, retry))) if w == label => {
                                    let mut v = vec![(E::Exited, Some(code), None)];
                                    if retry {
                                        v.push((E::Exited, Some(0), None));
                                    }
                                    v
                                }
                                _ if world && self.worlds_cancelled => {
                                    vec![(E::Cancelled, None, Some(15))]
                                }
                                _ => vec![(E::Exited, Some(0), None)],
                            };
                            let mut facts: Vec<RootFact> = eps
                                .into_iter()
                                .zip(1..)
                                .map(|((state, exit_code, signal), n)| RootFact::Episode {
                                    n,
                                    launch: "nanocodex".into(),
                                    state,
                                    exit_code,
                                    signal,
                                    ms: 5,
                                    stdout_bytes: 0,
                                    stderr_bytes: 0,
                                    truncated: false,
                                    peak_mem_bytes: 1,
                                    oom_kills: 0,
                                    pids_max_events: 0,
                                    cpu_usec: 1,
                                    escaped: 0,
                                    cgroup_empty: !self.unclean_episode,
                                    agent_procs: 0,
                                })
                                .collect();
                            facts.push(RootFact::Runner { n: 1, why: "closed".into(), moves: 0 });
                            facts.extend([
                                RootFact::Done { why: "closed".into() },
                                RootFact::Survivors {
                                    n: u64::from(
                                        self.replay_survivor &&
                                            self.label_of(h.as_str()) == "replay",
                                    ),
                                },
                            ]);
                            facts
                        },
                        next: 2,
                        end: FactsEnd::Complete,
                    },
                    _ => FactsPage { facts: vec![], next: cursor, end: FactsEnd::Complete },
                })
            })
        }
        fn stop<'a>(&'a self, sel: &'a Selector) -> BoxFut<'a, Result<StopReport, ClientError>> {
            Box::pin(async move {
                self.note(format!("stop {} {}", selector_kind(sel), self.label_sel(sel)));
                Ok(StopReport {
                    host_cleanup_proven: true,
                    guest_facts_complete: true,
                    readback: vec!["cgroup removed".into()],
                })
            })
        }
        fn emergency_stop<'a>(
            &'a self,
            sel: &'a Selector,
        ) -> BoxFut<'a, Result<StopReport, ClientError>> {
            Box::pin(async move {
                self.note(format!("emergency {} {}", selector_kind(sel), self.label_sel(sel)));
                if self.hang_stop_of.is_some_and(|l| l == self.label_sel(sel)) {
                    std::future::pending::<()>().await;
                }
                if self.refuse_stop_once_of.is_some_and(|l| l == self.label_sel(sel)) &&
                    !std::mem::replace(&mut *self.stop_refused.lock().unwrap(), true)
                {
                    return Err(ClientError::CleanupIncomplete);
                }
                {
                    let mut now = self.emergency_in_flight.lock().unwrap();
                    *now += 1;
                    let mut peak = self.peak_emergency.lock().unwrap();
                    *peak = (*peak).max(*now);
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
                *self.emergency_in_flight.lock().unwrap() -= 1;
                Ok(StopReport {
                    host_cleanup_proven: true,
                    guest_facts_complete: false,
                    readback: vec![],
                })
            })
        }
    }

    fn selector_kind(s: &Selector) -> &'static str {
        match s {
            Selector::Handle(_) => "handle",
            Selector::StartId(_) => "start-id",
        }
    }

    /// The Witness's coordinator-side contract: `recording` until the world closes (the world
    /// server seals), `sealed` until the coordinator STARTs the replay, `replaying` once, then
    /// `replayed {match}`; `verdict` is pending until both world guests were STOPped.
    impl WitnessClient for Script {
        fn status(&self) -> BoxFut<'_, Result<openswarm_witness::Status, ClientError>> {
            Box::pin(async move {
                use openswarm_witness::State as S;
                let state = if self.witness_down {
                    S::Failed { why: "storage".into() }
                } else if *self.verdicts.lock().unwrap() > self.verdict_pending {
                    S::Accepted
                } else if !self.world.lock().unwrap().closed {
                    S::Recording
                } else if !self.started("replay") {
                    S::Sealed
                } else {
                    let mut n = self.replay_polls.lock().unwrap();
                    *n += 1;
                    if *n == 1 {
                        S::Replaying
                    } else {
                        if self.replay_mismatch {
                            // the real Witness fails a mismatch in the same lock hold
                            S::Failed { why: "replay mismatch at event 3".into() }
                        } else {
                            S::Replayed { matched: true }
                        }
                    }
                };
                Ok(openswarm_witness::Status { state, inputs: 2, events: 4, calls: 2 })
            })
        }
        fn verdict(&self) -> BoxFut<'_, Result<Option<openswarm_witness::Verdict>, ClientError>> {
            Box::pin(async move {
                if self.replay_mismatch || !(self.stopped("world") && self.stopped("replay")) {
                    self.note("verdict pending".into());
                    return Ok(None);
                }
                let n = {
                    let mut n = self.verdicts.lock().unwrap();
                    *n += 1;
                    *n
                };
                if n <= self.verdict_pending {
                    self.note("verdict pending".into());
                    return Ok(None);
                }
                self.note("verdict".into());
                let mut live = self.identity("world");
                if self.verdict_foreign {
                    live.handle = openswarm_lifecycle::protocol::Handle::from_bytes([7; 16]);
                }
                Ok(Some(openswarm_witness::Verdict {
                    schema: "openswarm.world-verdict.v1".into(),
                    matched: true,
                    inputs_sha256: format!("sha256:{}", "01".repeat(32)),
                    events_sha256: format!("sha256:{}", "02".repeat(32)),
                    final_sha256: format!("sha256:{}", "03".repeat(32)),
                    world_sha256: "04".repeat(32),
                    spec_sha256: "05".repeat(32),
                    live,
                    replay: self.identity("replay"),
                    first_mismatch: None,
                }))
            })
        }
    }

    impl GatewayAdmin for Script {
        fn status(&self) -> BoxFut<'_, Result<Summary, ClientError>> {
            Box::pin(async move {
                self.note("ledger-status".into());
                let mut s = ledger();
                if self.ledger_held {
                    s.held_reservations = 1;
                }
                // the ledger seals only after admission was stopped: before that it is pending
                if !self.log().contains(&"stop-admission".to_string()) {
                    s.complete = false;
                }
                Ok(s)
            })
        }
        fn stop_admission(&self) -> BoxFut<'_, Result<(), ClientError>> {
            Box::pin(async move {
                self.note("stop-admission".into());
                Ok(())
            })
        }
    }

    impl WorldControl for Script {
        fn open(&self) -> BoxFut<'_, Result<(), ClientError>> {
            Box::pin(async move {
                if self.world_gated && !self.started("world") {
                    self.note("world-control refused".into());
                    return Err(ClientError::Refused);
                }
                self.note("open".into());
                self.world.lock().unwrap().open = true;
                Ok(())
            })
        }
        fn state(&self) -> BoxFut<'_, Result<WorldState, ClientError>> {
            Box::pin(async move {
                if self.world_gated && !self.started("world") {
                    self.note("world-control refused".into());
                    return Err(ClientError::Refused);
                }
                if self.world_state_refused {
                    return Err(ClientError::Refused);
                }
                if self.world_state_pending {
                    std::future::pending::<()>().await;
                }
                self.note("world-state answered".into());
                let mut w = self.world.lock().unwrap();
                if self.auto_close && w.open {
                    w.closed = true;
                    w.close_reason = Some("duration".into());
                }
                Ok(w.clone())
            })
        }
        fn close<'a>(&'a self, why: &'a str) -> BoxFut<'a, Result<(), ClientError>> {
            Box::pin(async move {
                self.note(format!("close {why}"));
                let mut w = self.world.lock().unwrap();
                w.closed = true;
                w.close_reason = Some(why.into());
                Ok(())
            })
        }
    }

    fn clients(s: &Arc<Script>) -> Clients {
        Clients { lifecycle: s.clone(), witness: s.clone(), gateway: s.clone(), world: s.clone() }
    }

    fn bounds() -> Bounds {
        let d = Duration::from_millis(400);
        Bounds {
            control: d,
            start: d,
            ready: d,
            drain: d,
            ledger: d,
            stop: d,
            watch: Duration::from_secs(2),
            seal: Duration::from_secs(1),
            replay: Duration::from_secs(1),
            start_window: CONCURRENT_STARTS,
        }
    }

    fn selected() -> Vec<Selected> {
        let (d, exe) = registered(SPEC);
        admit(d, facts(), Peers::development, SPEC.as_bytes(), 2001, &exe).unwrap().selected
    }

    #[tokio::test]
    async fn happy_path_completes_only_with_root_facts_and_the_verdict() {
        let s = Arc::new(Script { auto_close: true, verdict_pending: 2, ..Default::default() });
        let (_tx, rx) = watch::channel(false);
        let d = drive(&selected(), &clients(&s), &bounds(), rx).await;
        assert!(d.completed, "{:?}", summarize(&d));
        assert_eq!(d.guests.len(), 4, "two agents, the live world and the replay world");
        assert!(d.guests.iter().all(|g| g.handle.is_some() && g.clean() && !g.emergency));
        let log = s.log();
        assert_eq!(log.iter().filter(|l| l.starts_with("start ")).count(), 4);
        assert_eq!(log.iter().filter(|l| l.starts_with("stop handle")).count(), 4);
        assert!(!log.iter().any(|l| l.starts_with("emergency")));
        assert!(log.contains(&"open".to_string()));
        let stop_at = log.iter().position(|l| l == "stop-admission").expect("admission stopped");
        assert!(
            log[stop_at..].iter().filter(|l| l.starts_with("stop ")).count() == 4,
            "admission stops before guest teardown"
        );
        assert!(
            log[stop_at..].contains(&"ledger-status".to_string()),
            "the ledger is read after admission stops"
        );
        assert_eq!(d.witness.as_deref(), Some("accepted"));
        assert!(serde_json::to_value(&d).unwrap()["verdict"]["match"].as_bool().unwrap());
        // sealed -> START replay -> replayed -> STOP replay -> verdict, in that order
        let at =
            |x: &str| log.iter().position(|l| l == x).unwrap_or_else(|| panic!("{x}: {log:?}"));
        assert!(at("start world") < at("open"), "the live world STARTs before world-control");
        assert!(at("stop-admission") < at("start replay"), "replay STARTs after the close");
        assert!(at("start replay") < at("stop handle replay"));
        assert!(
            at("stop handle world") < at("verdict") && at("stop handle replay") < at("verdict")
        );
        assert!(
            log.iter().position(|l| l == "verdict pending").unwrap() < at("verdict"),
            "a pending verdict is retried, not a failure"
        );
        assert_eq!(*s.replay_polls.lock().unwrap(), 2, "replaying, then replayed");
        // the final line names the verdict the drive recorded, never the phase's empty failure
        let probes = d.probes.clone().unwrap();
        assert_eq!(
            end_line(&d, &probes),
            format!("openswarm run: completed (verdict: match); {probes}")
        );
    }

    /// `n` agents (admission's order: agents first), the live world and the replay world, with
    /// the agent recipes the fixture does not carry.
    fn selected_n(n: usize) -> (Vec<Selected>, std::collections::BTreeMap<Digest, String>) {
        let mut extra = std::collections::BTreeMap::new();
        let mut sel = Vec::new();
        for k in 1..=n {
            let recipe = Digest::of(format!("agent-{k}").as_bytes());
            let participant = format!("local/agent-{k}");
            extra.insert(recipe.clone(), participant.clone());
            sel.push(Selected { participant, role: RecipeRole::Agent, recipe });
        }
        for (d, role) in [(0x50, RecipeRole::WorldLive), (0x51, RecipeRole::WorldReplay)] {
            sel.push(Selected { participant: "world".into(), role, recipe: fixture::digest(d) });
        }
        (sel, extra)
    }

    async fn live_first_within_the_ceiling(n: usize) {
        let (sel, extra) = selected_n(n);
        let s = Arc::new(Script { auto_close: true, extra, ..Default::default() });
        let (_tx, rx) = watch::channel(false);
        let d = drive(&sel, &clients(&s), &bounds(), rx).await;
        assert!(d.completed, "{n} agents: {:?}", summarize(&d));
        let log = s.log();
        assert!(!log.iter().any(|l| l.starts_with("start refused")), "{log:?}");
        let starts: Vec<&String> = log.iter().filter(|l| l.starts_with("start ")).collect();
        assert_eq!(starts.len(), n + 2, "every agent, the live world and the replay world");
        assert_eq!(starts[0], "start world", "the live world is dispatched first");
        let live_done = log.iter().position(|l| l == "started world").unwrap();
        let first_agent = log.iter().position(|l| l.starts_with("start local/")).unwrap();
        assert!(live_done < first_agent, "no agent START before the live world's outcome");
        let world_answered = log.iter().position(|l| l == "world-state answered").unwrap();
        assert!(
            live_done < world_answered && world_answered < first_agent,
            "agent probes require an answering world API, not only a running VMM: {log:?}"
        );
        assert_eq!(*s.peak_in_flight.lock().unwrap(), CONCURRENT_STARTS.min(n));
        assert_eq!(
            log.iter().filter(|l| l.starts_with("start ") && l.contains("world")).count(),
            1
        );
    }

    #[tokio::test]
    async fn three_agents_and_the_live_world_start_within_the_helper_ceiling() {
        live_first_within_the_ceiling(3).await;
    }

    #[tokio::test]
    async fn fifty_agents_and_the_live_world_start_within_the_helper_ceiling() {
        live_first_within_the_ceiling(50).await;
    }

    #[tokio::test]
    async fn the_native_window_honors_the_registered_spec() {
        let text = SPEC.replace("start_parallel = 1", "start_parallel = 2");
        let (mut d, exe) = registered(&text);
        d.start_parallel = 2;
        let admitted =
            admit(d.clone(), facts(), Peers::development, text.as_bytes(), 2001, &exe).unwrap();
        let b = Bounds::from(&d, &admitted.spec);
        assert_eq!(b.start_window, 2);
        let (sel, extra) = selected_n(5);
        let s = Arc::new(Script { auto_close: true, extra, ..Default::default() });
        let (_tx, rx) = watch::channel(false);
        let result =
            drive(&sel, &clients(&s), &Bounds { start_window: b.start_window, ..bounds() }, rx)
                .await;
        assert!(result.completed, "{:?}", summarize(&result));
        assert_eq!(*s.peak_in_flight.lock().unwrap(), 2);
        d.start_parallel = 1;
        assert!(matches!(admit(d, facts(), Peers::development, text.as_bytes(), 2001, &exe),
            Err(Refusal::SpecInvalid(message)) if message.contains("start_parallel")));
    }

    #[tokio::test]
    async fn the_native_window_is_one_start_at_a_time() {
        let (d, _) = registered(SPEC);
        let spec = SwarmSpec::from_toml(SPEC).unwrap();
        assert_eq!(Bounds::from(&d, &spec).start_window, 1);
        let (sel, extra) = selected_n(5);
        let s = Arc::new(Script { auto_close: true, extra, ..Default::default() });
        let (_tx, rx) = watch::channel(false);
        let b = Bounds { start_window: 1, ..bounds() };
        let d = drive(&sel, &clients(&s), &b, rx).await;
        assert!(d.completed, "{:?}", summarize(&d));
        assert_eq!(*s.peak_in_flight.lock().unwrap(), 1);
    }

    #[tokio::test]
    async fn start_is_not_gated_on_world_control_readiness() {
        // world-control answers only once its live guest exists: the drive must START first
        let s = Arc::new(Script { auto_close: true, world_gated: true, ..Default::default() });
        let (_tx, rx) = watch::channel(false);
        let d = drive(&selected(), &clients(&s), &bounds(), rx).await;
        assert!(d.completed, "{:?}", summarize(&d));
        assert!(!s.log().contains(&"world-control refused".to_string()), "{:?}", s.log());
    }

    #[tokio::test]
    async fn an_unavailable_world_api_prevents_agent_start_and_stops_the_world() {
        for pending in [false, true] {
            let s = Arc::new(Script {
                world_state_refused: !pending,
                world_state_pending: pending,
                ..Default::default()
            });
            let (_tx, rx) = watch::channel(false);
            let d = drive(&selected(), &clients(&s), &bounds(), rx).await;
            assert!(!d.completed && d.phase == "world-ready", "{:?}", summarize(&d));
            let log = s.log();
            assert!(!log.iter().any(|l| l.starts_with("start local/")), "{log:?}");
            assert!(log.contains(&"emergency handle world".to_string()), "{log:?}");
        }
    }

    #[tokio::test]
    async fn a_refused_replay_start_fails_and_stops_everything_started() {
        let s = Arc::new(Script {
            auto_close: true,
            fail_start_of: Some("replay"),
            ..Default::default()
        });
        let (_tx, rx) = watch::channel(false);
        let d = drive(&selected(), &clients(&s), &bounds(), rx).await;
        assert!(!d.completed && d.phase == "replay-start", "{:?}", summarize(&d));
        let log = s.log();
        assert!(log.contains(&"emergency start-id replay".to_string()), "{log:?}");
        assert_eq!(log.iter().filter(|l| l.starts_with("stop handle")).count(), 3);
        assert!(!log.iter().any(|l| l.starts_with("verdict")), "no verdict without a replay");
        assert!(d.verdict.is_none());
        let line = end_line(&d, &"probes: -");
        assert!(line.starts_with("openswarm run: FAILED (replay-start: "), "{line}");
        assert!(line.ends_with("; verdict: none); probes: -"), "{line}");
    }

    #[tokio::test]
    async fn a_terminal_replay_start_fails_fast_and_stops_its_handle() {
        let s = Arc::new(Script {
            auto_close: true,
            started_state_of: Some(("replay", VmState::Failed)),
            ..Default::default()
        });
        let (_tx, rx) = watch::channel(false);
        let b = Bounds { replay: Duration::from_secs(180), ..bounds() };
        let t = Instant::now();
        let d = drive(&selected(), &clients(&s), &b, rx).await;
        assert!(t.elapsed() < Duration::from_secs(5), "waited {:?}", t.elapsed());
        assert!(!d.completed && d.phase == "replay-start", "{:?}", summarize(&d));
        let why = d.failure.as_deref().unwrap();
        assert!(why.contains("replay world") && why.contains("Failed"), "{why}");
        let replay = d.guests.iter().find(|g| g.role == RecipeRole::WorldReplay).unwrap();
        assert!(replay.handle.is_some() && replay.emergency, "retained, then stopped");
        let log = s.log();
        assert!(log.contains(&"emergency handle replay".to_string()), "{log:?}");
        assert_eq!(log.iter().filter(|l| l.starts_with("stop handle")).count(), 3);
        assert!(!log.iter().any(|l| l.starts_with("verdict")), "no verdict without a replay");
        assert!(d.verdict.is_none());
    }

    #[tokio::test]
    async fn an_agent_whose_last_episode_failed_cannot_complete() {
        let s = Arc::new(Script {
            auto_close: true,
            exit_of: Some(("local/agent-1", 127, false)),
            ..Default::default()
        });
        let (_tx, rx) = watch::channel(false);
        let d = drive(&selected(), &clients(&s), &bounds(), rx).await;
        assert!(!d.completed && d.phase == "completion", "{:?}", summarize(&d));
        let why = d.failure.as_deref().unwrap();
        assert!(why.contains("local/agent-1") && why.contains("exit 127"), "{why}");
        let g = d.guests.iter().find(|g| g.participant == "local/agent-1").unwrap();
        assert_eq!(g.failed_episodes, 1);
        assert!(g.clean(), "the cgroup was clean; only the exit fails the run");
        let v = serde_json::to_value(&d).unwrap();
        assert!(v["guests"].as_array().unwrap().iter().any(|g| g["episode_failure"].is_string()));
        let log = s.log();
        assert_eq!(log.iter().filter(|l| l.starts_with("stop handle")).count(), 4);
        assert!(!log.iter().any(|l| l.starts_with("emergency")), "normal teardown: {log:?}");
        assert!(d.guests.iter().all(|g| !g.emergency));
    }

    #[tokio::test]
    async fn a_failed_episode_retried_healthy_and_cancelled_worlds_still_complete() {
        let s = Arc::new(Script {
            auto_close: true,
            exit_of: Some(("local/agent-2", 127, true)),
            worlds_cancelled: true,
            ..Default::default()
        });
        let (_tx, rx) = watch::channel(false);
        let d = drive(&selected(), &clients(&s), &bounds(), rx).await;
        assert!(d.completed, "{:?}", summarize(&d));
        let g = d.guests.iter().find(|g| g.participant == "local/agent-2").unwrap();
        assert_eq!((g.failed_episodes, g.episode_failure.as_deref()), (1, None));
    }

    async fn agent_episodes(eps: Vec<Ep>) -> (Arc<Script>, Drive) {
        let s = Arc::new(Script {
            auto_close: true,
            episodes_of: Some(("local/agent-1", eps)),
            ..Default::default()
        });
        let (_tx, rx) = watch::channel(false);
        let d = drive(&selected(), &clients(&s), &bounds(), rx).await;
        (s, d)
    }

    #[tokio::test]
    async fn a_cancelled_episode_never_clears_a_prior_failure() {
        use openswarm_proto::EpisodeState as E;
        let (s, d) =
            agent_episodes(vec![(E::Exited, Some(127), None), (E::Cancelled, None, Some(15))])
                .await;
        assert!(!d.completed && d.phase == "completion", "{:?}", summarize(&d));
        let why = d.failure.as_deref().unwrap();
        assert!(why.contains("local/agent-1") && why.contains("exit 127"), "{why}");
        assert!(!s.log().iter().any(|l| l.starts_with("emergency")));
    }

    #[tokio::test]
    async fn a_last_episode_at_its_deadline_fails_the_run() {
        use openswarm_proto::EpisodeState as E;
        let (s, d) = agent_episodes(vec![(E::Deadline, None, Some(9))]).await;
        assert!(!d.completed && d.phase == "completion", "{:?}", summarize(&d));
        let why = d.failure.as_deref().unwrap();
        assert!(why.contains("local/agent-1") && why.contains("Deadline"), "{why}");
        let g = d.guests.iter().find(|g| g.participant == "local/agent-1").unwrap();
        assert!(g.clean() && g.failed_episodes == 1);
        assert!(!s.log().iter().any(|l| l.starts_with("emergency")));
    }

    /// The world only closes because the coordinator closes it (all agents done; the world's own
    /// duration never ends it). Completion must judge the state re-read after that acknowledged
    /// close, not the last pre-close poll, which still says open (native3i stalled exactly here).
    #[tokio::test]
    async fn an_explicitly_closed_world_is_reread_and_completes() {
        let s = Arc::new(Script { auto_close: false, ..Default::default() });
        let (_tx, rx) = watch::channel(false);
        let d = drive(&selected(), &clients(&s), &bounds(), rx).await;
        let log = s.log();
        assert!(log.iter().any(|l| l.starts_with("close ")), "{log:?}");
        assert!(d.world.as_ref().is_some_and(|w| w.closed), "{:?}", summarize(&d));
        assert!(d.completed, "{:?}", summarize(&d));
    }

    #[tokio::test]
    async fn a_healthy_agent_cancelled_at_the_close_completes() {
        use openswarm_proto::EpisodeState as E;
        let (_s, d) = agent_episodes(vec![(E::Cancelled, None, Some(15))]).await;
        assert!(d.completed, "{:?}", summarize(&d));
        let g = d.guests.iter().find(|g| g.participant == "local/agent-1").unwrap();
        assert_eq!((g.failed_episodes, g.episode_failure.as_deref()), (0, None));
    }

    #[tokio::test]
    async fn a_survivor_in_the_replay_world_refuses_the_verdict() {
        let s = Arc::new(Script { auto_close: true, replay_survivor: true, ..Default::default() });
        let (_tx, rx) = watch::channel(false);
        let d = drive(&selected(), &clients(&s), &bounds(), rx).await;
        assert!(!d.completed && d.phase == "completion", "{:?}", summarize(&d));
        assert!(d.failure.as_deref().unwrap().contains("not proven clean"));
        let log = s.log();
        assert!(log.contains(&"stop handle replay".to_string()));
        assert!(!log.iter().any(|l| l.starts_with("verdict")), "{log:?}");
    }

    #[tokio::test]
    async fn a_replay_mismatch_fails_and_still_stops_the_replay() {
        let s = Arc::new(Script { auto_close: true, replay_mismatch: true, ..Default::default() });
        let (_tx, rx) = watch::channel(false);
        let d = drive(&selected(), &clients(&s), &bounds(), rx).await;
        assert!(!d.completed && d.phase == "replay", "{:?}", summarize(&d));
        assert_eq!(d.witness.as_deref(), Some("failed"));
        assert!(d.failure.as_deref().unwrap().contains("replay mismatch"), "{:?}", d.failure);
        let log = s.log();
        assert!(log.contains(&"stop handle replay".to_string()));
        assert!(!log.iter().any(|l| l.starts_with("verdict") || l.starts_with("emergency")));
    }

    #[tokio::test]
    async fn a_verdict_for_another_guest_is_not_completion() {
        let s = Arc::new(Script { auto_close: true, verdict_foreign: true, ..Default::default() });
        let (_tx, rx) = watch::channel(false);
        let d = drive(&selected(), &clients(&s), &bounds(), rx).await;
        assert!(!d.completed && d.phase == "completion", "{:?}", summarize(&d));
        assert!(d.failure.as_deref().unwrap().contains("bound to this run"));
        // the line keeps the first failure and still shows what the Witness said
        let line = end_line(&d, &"probes: -");
        assert!(line.starts_with("openswarm run: FAILED (completion: no independent"), "{line}");
        assert!(line.ends_with("; verdict: match); probes: -"), "{line}");
    }

    /// The emergency lane stops guests concurrently and is bounded as a whole: a STOP that never
    /// answers records `Deadline` for its guest alone while every other guest is stopped, the
    /// run's first failure (the START) stands, and the lane ends within twice the STOP bound.
    #[tokio::test]
    async fn a_hung_stop_is_bounded_and_the_rest_are_stopped() {
        let s = Arc::new(Script {
            fail_start_of: Some("local/agent-2"),
            hang_stop_of: Some("local/agent-1"),
            ..Default::default()
        });
        let (_tx, rx) = watch::channel(false);
        let t = Instant::now();
        let d = drive(&selected(), &clients(&s), &bounds(), rx).await;
        assert!(t.elapsed() < bounds().stop * 2 + Duration::from_secs(1), "{:?}", t.elapsed());
        assert!(!d.completed && d.phase == "start");
        assert!(d.failure.as_deref().unwrap().contains("local/agent-2"), "{:?}", d.failure);
        let hung = d.guests.iter().find(|g| g.participant == "local/agent-1").unwrap();
        assert!(matches!(hung.stop_error, Some(ClientError::Deadline)), "{:?}", hung.stop_error);
        for g in d.guests.iter().filter(|g| g.participant != "local/agent-1") {
            assert!(g.stop.is_some(), "{} was not stopped", g.participant);
        }
    }

    /// The live side's STOP lane waits for the replay guest's `ready`: its receipt must land
    /// within the Witness's window, and a concurrent teardown slows every receipt behind it.
    #[tokio::test]
    async fn the_live_side_is_stopped_after_the_replay_guest_is_ready() {
        let s = Arc::new(Script {
            auto_close: true,
            replay_ready_delay: Mutex::new(1),
            ..Default::default()
        });
        let (_tx, rx) = watch::channel(false);
        let d = drive(&selected(), &clients(&s), &bounds(), rx).await;
        assert!(d.completed, "{:?}", summarize(&d));
        let log = s.log();
        let ready = log.iter().position(|l| l == "replay ready served").unwrap();
        let first_stop = log.iter().position(|l| l.starts_with("stop handle local/")).unwrap();
        assert!(ready < first_stop, "{log:?}");
    }

    /// The emergency lane overlaps its STOPs but never exceeds its window, which stays below the
    /// helper's 8 reserved connections (beyond them the helper drops the connection).
    #[tokio::test]
    async fn emergency_stops_overlap_within_the_reserved_lane() {
        let (sel, extra) = selected_n(12);
        let s = Arc::new(Script {
            fail_start_of: Some("local/agent-12"),
            auto_close: true,
            extra,
            ..Default::default()
        });
        let (_tx, rx) = watch::channel(false);
        let _d = drive(&sel, &clients(&s), &bounds(), rx).await;
        let peak = *s.peak_emergency.lock().unwrap();
        assert!(peak > 1 && peak <= EMERGENCY_STOP_WINDOW && EMERGENCY_STOP_WINDOW < 8, "{peak}");
    }

    /// A STOP root refused is sent once more in the same lane: the guest ends stopped (cleanup
    /// finished in the run) and the refusal stays recorded for it.
    #[tokio::test]
    async fn a_refused_stop_is_retried_once_and_the_refusal_kept() {
        let s = Arc::new(Script {
            fail_start_of: Some("local/agent-2"),
            refuse_stop_once_of: Some("local/agent-1"),
            ..Default::default()
        });
        let (_tx, rx) = watch::channel(false);
        let d = drive(&selected(), &clients(&s), &bounds(), rx).await;
        let g = d.guests.iter().find(|g| g.participant == "local/agent-1").unwrap();
        assert!(g.stop.is_some(), "the retry stopped it");
        assert!(matches!(g.stop_error, Some(ClientError::CleanupIncomplete)), "{:?}", g.stop_error);
        let log = s.log();
        assert_eq!(
            log.iter()
                .filter(|l| l.ends_with(" local/agent-1") && l.starts_with("emergency"))
                .count(),
            2
        );
    }

    #[tokio::test]
    async fn a_failed_start_tears_down_every_retained_selector() {
        let s = Arc::new(Script { fail_start_of: Some("local/agent-2"), ..Default::default() });
        let (_tx, rx) = watch::channel(false);
        let d = drive(&selected(), &clients(&s), &bounds(), rx).await;
        assert!(!d.completed && d.phase == "start");
        assert!(d.guests.iter().all(|g| g.emergency));
        let log = s.log();
        assert_eq!(log.iter().filter(|l| l.starts_with("emergency")).count(), 3);
        assert!(
            log.contains(&"emergency start-id local/agent-2".to_string()),
            "the failed START is stopped by its request id"
        );
        assert!(!log.contains(&"open".to_string()));
    }

    #[tokio::test]
    async fn a_hung_start_is_bounded_then_stopped() {
        let s = Arc::new(Script { hang_start_of: Some("world"), ..Default::default() });
        let (_tx, rx) = watch::channel(false);
        let t = Instant::now();
        let d = drive(&selected(), &clients(&s), &bounds(), rx).await;
        assert!(
            !d.completed &&
                d.phase == "start" &&
                d.failure.as_deref().unwrap().contains("deadline")
        );
        assert!(t.elapsed() < Duration::from_secs(5));
        assert_eq!(s.log().iter().filter(|l| l.starts_with("emergency")).count(), 3);
    }

    #[tokio::test]
    async fn a_lost_start_reply_is_resolved_by_status_not_a_second_start() {
        let s = Arc::new(Script {
            unknown_outcome_of: Some("local/agent-1"),
            auto_close: true,
            ..Default::default()
        });
        let (_tx, rx) = watch::channel(false);
        let d = drive(&selected(), &clients(&s), &bounds(), rx).await;
        assert!(d.completed, "{:?}", summarize(&d));
        let log = s.log();
        assert_eq!(log.iter().filter(|l| l == &"start local/agent-1").count(), 1);
        assert_eq!(log.iter().filter(|l| l == &"status").count(), 1);
    }

    #[tokio::test]
    async fn a_lost_world_start_reply_resolved_as_failed_stops_before_any_agent() {
        let s = Arc::new(Script {
            unknown_outcome_of: Some("world"),
            status_state: Some(VmState::Failed),
            ..Default::default()
        });
        let (_tx, rx) = watch::channel(false);
        let d = drive(&selected(), &clients(&s), &bounds(), rx).await;
        assert!(!d.completed && d.phase == "start", "{:?}", summarize(&d));
        let why = d.failure.as_deref().unwrap();
        assert!(why.contains("world") && why.contains("Failed"), "{why}");
        let log = s.log();
        assert!(!log.iter().any(|l| l.starts_with("start local/")), "no agent START: {log:?}");
        let world = d.guests.iter().find(|g| g.role == RecipeRole::WorldLive).unwrap();
        assert!(world.handle.is_some(), "the resolved handle is retained for teardown");
        assert!(d.guests.iter().all(|g| g.emergency));
        assert!(log.contains(&"emergency handle world".to_string()), "{log:?}");
        assert_eq!(log.iter().filter(|l| l.starts_with("emergency")).count(), 3);
        assert!(!log.contains(&"open".to_string()));
    }

    #[tokio::test]
    async fn failed_root_facts_abort_preflight_before_the_readiness_deadline() {
        let s = Arc::new(Script { failed_facts_of: Some("local/agent-2"), ..Default::default() });
        let (_tx, rx) = watch::channel(false);
        let b = Bounds { ready: Duration::from_secs(180), ..bounds() };
        let t = Instant::now();
        let d = drive(&selected(), &clients(&s), &b, rx).await;
        assert!(t.elapsed() < Duration::from_secs(5), "waited {:?}", t.elapsed());
        assert!(!d.completed && d.phase == "preflight", "{:?}", summarize(&d));
        let why = d.failure.as_deref().unwrap();
        assert!(why.contains("local/agent-2") && why.contains("failed"), "{why}");
        assert!(d.guests.iter().all(|g| g.emergency));
        let log = s.log();
        assert_eq!(log.iter().filter(|l| l.starts_with("emergency handle")).count(), 3);
        assert!(!log.contains(&"open".to_string()));
    }

    #[tokio::test]
    async fn a_terminal_started_world_stops_before_any_agent() {
        let s = Arc::new(Script {
            started_state_of: Some(("world", VmState::Failed)),
            ..Default::default()
        });
        let (_tx, rx) = watch::channel(false);
        let d = drive(&selected(), &clients(&s), &bounds(), rx).await;
        assert!(!d.completed && d.phase == "start", "{:?}", summarize(&d));
        let why = d.failure.as_deref().unwrap();
        assert!(why.contains("world") && why.contains("Failed"), "{why}");
        let log = s.log();
        assert!(!log.iter().any(|l| l.starts_with("start local/")), "no agent START: {log:?}");
        let world = d.guests.iter().find(|g| g.role == RecipeRole::WorldLive).unwrap();
        assert!(world.handle.is_some(), "the started handle is retained for teardown");
        assert!(d.guests.iter().all(|g| g.emergency));
        assert!(log.contains(&"emergency handle world".to_string()), "{log:?}");
        assert_eq!(log.iter().filter(|l| l.starts_with("emergency")).count(), 3);
        assert!(!log.contains(&"open".to_string()));
    }

    #[tokio::test]
    async fn a_facts_stream_that_ends_before_ready_aborts_preflight() {
        let s = Arc::new(Script { ended_early_of: Some("local/agent-1"), ..Default::default() });
        let (_tx, rx) = watch::channel(false);
        let b = Bounds { ready: Duration::from_secs(180), ..bounds() };
        let t = Instant::now();
        let d = drive(&selected(), &clients(&s), &b, rx).await;
        assert!(t.elapsed() < Duration::from_secs(5), "waited {:?}", t.elapsed());
        assert!(!d.completed && d.phase == "preflight", "{:?}", summarize(&d));
        let why = d.failure.as_deref().unwrap();
        assert!(why.contains("local/agent-1: root facts ended before ready"), "{why}");
        let g = d.guests.iter().find(|g| g.participant == "local/agent-1").unwrap();
        assert_eq!(g.facts_end, FactsEnd::Complete, "the state evidence is kept");
        assert!(d.guests.iter().all(|g| g.emergency));
        let log = s.log();
        assert_eq!(log.iter().filter(|l| l.starts_with("emergency handle")).count(), 3);
        assert!(!log.contains(&"open".to_string()));
    }

    #[tokio::test]
    async fn a_ready_guest_missing_a_required_probe_is_refused_before_open() {
        let s = Arc::new(Script {
            drop_probe_of: Some(("local/agent-2", "agent/seccomp-on")),
            ..Default::default()
        });
        let (_tx, rx) = watch::channel(false);
        let b = Bounds { ready: Duration::from_secs(180), ..bounds() };
        let t = Instant::now();
        let d = drive(&selected(), &clients(&s), &b, rx).await;
        assert!(t.elapsed() < Duration::from_secs(5), "waited {:?}", t.elapsed());
        assert!(!d.completed && d.phase == "preflight", "{:?}", summarize(&d));
        let g = d.guests.iter().find(|g| g.participant == "local/agent-2").unwrap();
        assert!(g.ready && g.failed_probes.is_empty(), "ready, nothing reported failed");
        let e = g.required_probes.as_ref().expect("the typed refusal is kept on the guest");
        assert_eq!(e.missing, ["agent/seccomp-on"]);
        assert!(e.skipped.is_empty() && e.failed.is_empty() && e.unknown.is_empty(), "{e:?}");
        assert_eq!(
            d.failure.as_deref(),
            Some("local/agent-2: required probes not passed: 1 missing (agent/seccomp-on)")
        );
        // the other guests reported their whole sets
        assert!(d
            .guests
            .iter()
            .filter(|g| g.participant != "local/agent-2")
            .all(|g| g.required_probes.is_none()));
        assert!(d.guests.iter().all(|g| g.emergency));
        assert!(!s.log().contains(&"open".to_string()), "the world never opened");
    }

    #[tokio::test]
    async fn the_probe_summary_counts_the_live_side_at_open_and_every_guest_at_the_end() {
        let (sel, extra) = selected_n(3);
        let s = Arc::new(Script { auto_close: true, extra, ..Default::default() });
        let (_tx, rx) = watch::channel(false);
        let d = drive(&sel, &clients(&s), &bounds(), rx).await;
        assert!(d.completed, "{:?}", summarize(&d));
        let open = d.probes_at_open.as_ref().expect("the world opened");
        assert_eq!(open.to_string(), "probes: 98 passed, 0 skipped, 0 failed, 0 missing");
        let end = d.probes.as_ref().unwrap();
        // 3 agents x 26, the live and the replay world 20 each
        assert_eq!(end.to_string(), "probes: 118 passed, 0 skipped, 0 failed, 0 missing");
        assert_eq!(
            *end,
            probe_summary(&sel, &d.guests),
            "one function for the line and the record"
        );
        let v = serde_json::to_value(&d).unwrap();
        assert_eq!(
            (v["probes"]["passed"].as_u64(), v["probes"]["missing"].as_u64()),
            (Some(118), Some(0))
        );
        assert_eq!(v["probes_at_open"]["passed"].as_u64(), Some(98));
    }

    #[tokio::test]
    async fn a_missing_probe_is_counted_and_an_unstarted_replay_owes_its_whole_set() {
        let s = Arc::new(Script {
            drop_probe_of: Some(("local/agent-2", "agent/seccomp-on")),
            ..Default::default()
        });
        let (_tx, rx) = watch::channel(false);
        let d = drive(&selected(), &clients(&s), &bounds(), rx).await;
        assert!(!d.completed && d.phase == "preflight", "{:?}", summarize(&d));
        assert!(d.probes_at_open.is_none(), "the world never opened");
        // agent-1 26 and agent-2 25 of 26, the live world 20; the replay world never started
        assert_eq!(
            d.probes.as_ref().unwrap().to_string(),
            "probes: 71 passed, 0 skipped, 0 failed, 21 missing"
        );
    }

    #[tokio::test]
    async fn a_failed_or_skipped_probe_is_counted_never_passed() {
        let s = Arc::new(Script {
            fail_probe_of: Some(("local/agent-1", "root/no-dns")),
            skip_probe_of: Some(("world", "root/yama")),
            ..Default::default()
        });
        let (_tx, rx) = watch::channel(false);
        let d = drive(&selected(), &clients(&s), &bounds(), rx).await;
        assert!(!d.completed && d.phase == "preflight", "{:?}", summarize(&d));
        assert!(d.failure.as_deref().unwrap().contains("probe failed: root/no-dns"), "{d:?}");
        assert!(d.probes_at_open.is_none());
        let p = d.probes.as_ref().unwrap();
        assert_eq!((p.passed, p.skipped, p.failed, p.missing), (70, 1, 1, 20));
        assert_eq!(
            p.to_string(),
            "probes: 70 passed, 1 skipped (1 scripted), 1 failed, 20 missing"
        );
    }

    #[tokio::test]
    async fn a_ready_world_guest_reporting_a_skip_is_refused_before_open() {
        let s = Arc::new(Script {
            skip_probe_of: Some(("world", "agent/no-vsock")),
            ..Default::default()
        });
        let (_tx, rx) = watch::channel(false);
        let d = drive(&selected(), &clients(&s), &bounds(), rx).await;
        assert!(!d.completed && d.phase == "preflight", "{:?}", summarize(&d));
        let g = d.guests.iter().find(|g| g.participant == "world").unwrap();
        assert_eq!(g.required_probes.as_ref().unwrap().skipped, ["agent/no-vsock"]);
        assert!(d.failure.as_deref().unwrap().contains("1 skipped (agent/no-vsock)"));
        assert!(!s.log().contains(&"open".to_string()));
    }

    #[test]
    fn a_guest_owes_its_recipe_roles_probe_set() {
        let mut g = Guest::retained(&selected()[0], StartId::fresh().unwrap());
        for (role, kind) in [
            (RecipeRole::Agent, GuestKind::Agent),
            (RecipeRole::WorldLive, GuestKind::World),
            (RecipeRole::WorldReplay, GuestKind::World),
        ] {
            g.role = role;
            assert_eq!(g.kind(), kind);
        }
        let world = |g: &mut Guest| {
            for n in GuestKind::World.required() {
                g.apply(&RootFact::Probe { name: n.into(), ok: true, detail: String::new() });
            }
        };
        // a world recipe: not ready, nothing is checked yet; ready with its whole set, accepted
        world(&mut g);
        assert!(g.required_refusal().is_none());
        g.apply(&RootFact::Ready {});
        assert!(g.required_refusal().is_none());
        // the same facts from an agent recipe owe the agent set: refused at ready, typed
        let mut a = Guest::retained(&selected()[0], StartId::fresh().unwrap());
        a.role = RecipeRole::Agent;
        world(&mut a);
        a.apply(&RootFact::Ready {});
        let e = a.required_refusal().unwrap();
        assert!(e.missing.contains(&"agent/no-signal-runner".to_string()), "{e}");
        assert!(e.unknown.contains(&"root/no-edge".to_string()), "{e}");
    }

    #[test]
    fn a_probe_after_ready_never_completes_the_set() {
        let mut g = Guest::retained(&selected()[0], StartId::fresh().unwrap());
        g.role = RecipeRole::WorldLive;
        let mut facts: Vec<RootFact> = GuestKind::World
            .required()
            .filter(|n| *n != "root/yama")
            .map(|n| RootFact::Probe { name: n.into(), ok: true, detail: String::new() })
            .collect();
        // one page: the last required probe arrives after `ready`
        facts.push(RootFact::Ready {});
        facts.push(RootFact::Probe { name: "root/yama".into(), ok: true, detail: String::new() });
        for f in &facts {
            g.apply(f);
        }
        assert_eq!(g.required_refusal().unwrap().missing, ["root/yama"]);
    }

    #[tokio::test]
    async fn a_replay_guest_reporting_a_skip_never_completes() {
        let s = Arc::new(Script {
            auto_close: true,
            skip_probe_of: Some(("replay", "agent/no-vsock")),
            ..Default::default()
        });
        let (_tx, rx) = watch::channel(false);
        let d = drive(&selected(), &clients(&s), &bounds(), rx).await;
        assert!(!d.completed, "{:?}", summarize(&d));
        assert_eq!(d.phase, "replay", "{:?}", summarize(&d));
        assert_eq!(
            d.failure.as_deref(),
            Some("replay world: required probes not passed: 1 skipped (agent/no-vsock)")
        );
        let g = d.guests.iter().find(|g| g.role == RecipeRole::WorldReplay).unwrap();
        assert_eq!(g.required_probes.as_ref().unwrap().skipped, ["agent/no-vsock"]);
        // the Witness's verdict is still collected as evidence, as for a failed replay probe;
        // the controller's failure alone keeps the run from completing
    }

    #[tokio::test]
    async fn witness_down_refuses_before_any_start() {
        let s = Arc::new(Script { witness_down: true, ..Default::default() });
        let (_tx, rx) = watch::channel(false);
        let d = drive(&selected(), &clients(&s), &bounds(), rx).await;
        assert_eq!(d.phase, "witness");
        assert!(s.log().is_empty());
    }

    #[tokio::test]
    async fn cancellation_closes_the_world_and_stops_normally() {
        let s = Arc::new(Script { hold_done: true, ..Default::default() });
        let (tx, rx) = watch::channel(false);
        let c = clients(&s);
        let sel = selected();
        let b = bounds();
        let d = tokio::join!(drive(&sel, &c, &b, rx), async {
            tokio::time::sleep(Duration::from_millis(300)).await;
            tx.send(true).unwrap();
        })
        .0;
        assert!(!d.completed && d.failure.as_deref() == Some(INTERRUPTED), "{:?}", summarize(&d));
        let log = s.log();
        assert!(log.contains(&format!("close {INTERRUPTED}")));
        assert_eq!(log.iter().filter(|l| l.starts_with("stop handle")).count(), 3);
        assert!(!log.contains(&"start replay".to_string()), "an interrupted run starts no replay");
    }

    #[tokio::test]
    async fn a_helper_that_is_not_up_refuses_at_describe_with_no_resources() {
        let missing = std::env::temp_dir().join(format!("osw-no-helper-{}", std::process::id()));
        let call: Arc<dyn super::super::client::NativeCall> = Arc::new(UdsCall);
        let peer = ExpectedPeer::development(1).unwrap();
        let c = Clients {
            lifecycle: Arc::new(HelperClient::new(
                &missing.join("control.sock"),
                &missing.join("stop.sock"),
                peer,
                Duration::from_millis(300),
            )),
            witness: Arc::new(WitnessVerify::new(&missing, peer)),
            gateway: Arc::new(GatewayAdminHttp::new(
                call.clone(),
                &missing,
                peer,
                Duration::from_millis(300),
                "run-1",
            )),
            world: Arc::new(CheckedWorldControl::new(
                call,
                &missing,
                peer,
                Duration::from_millis(300),
            )),
        };
        let (_tx, rx) = watch::channel(false);
        let d = drive(&selected(), &c, &bounds(), rx).await;
        assert_eq!(d.phase, "describe");
        assert!(d.failure.as_deref().unwrap().contains("peer: connect"), "{:?}", d.failure);
        assert!(d.guests.is_empty());
    }

    #[tokio::test]
    async fn an_unreconciled_ledger_refuses_completion() {
        let s = Arc::new(Script { auto_close: true, ledger_held: true, ..Default::default() });
        let (_tx, rx) = watch::channel(false);
        let d = drive(&selected(), &clients(&s), &bounds(), rx).await;
        assert!(!d.completed && d.phase == "ledger", "{:?}", summarize(&d));
        assert!(d.failure.as_deref().unwrap().contains("did not reconcile"));
        assert!(d.ledger.as_ref().is_some_and(|l| l.held_reservations == 1));
        assert!(
            d.guests.iter().all(|g| g.clean()),
            "the guests were clean; the ledger alone refused"
        );
        assert!(s.log().contains(&"ledger-status".to_string()));
    }

    #[tokio::test]
    async fn an_unclean_episode_fact_refuses_completion() {
        let s = Arc::new(Script { auto_close: true, unclean_episode: true, ..Default::default() });
        let (_tx, rx) = watch::channel(false);
        let d = drive(&selected(), &clients(&s), &bounds(), rx).await;
        assert!(!d.completed && d.phase == "completion", "{:?}", summarize(&d));
        assert!(d.guests.iter().any(|g| g.unclean_episodes == 1));
    }

    #[test]
    fn evidence_path_is_under_the_run() {
        let p = evidence_path(Path::new("/e"), "run-1");
        assert!(p.starts_with("/e/run-1") && p.ends_with("controller.json"));
    }
}
