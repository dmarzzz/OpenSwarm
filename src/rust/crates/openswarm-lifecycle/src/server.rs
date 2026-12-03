//! Owned lifecycle tasks with independent emergency admission and durable replies.

use std::{
    collections::BTreeMap,
    future::Future,
    pin::Pin,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};

use anyhow::{bail, Result};
use tokio::{
    net::{UnixListener, UnixStream},
    sync::{mpsc, Mutex, Notify, Semaphore},
    task::{JoinHandle, JoinSet},
};

use crate::{
    config::{Config, Recipe},
    frame,
    protocol::*,
    startup::{Attempt, Identity, Kind, Observer, Outcome, Stage},
    store::Store,
};

pub(crate) type Task<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;
pub(crate) enum GuestEvent {
    Fact(RootFact),
    End(FactsState),
    HostFault,
}

/// Allocation creates no host resource; all creation belongs to the retained START task.
pub(crate) trait Factory: Send + Sync {
    fn machine(
        &self,
        handle: &Handle,
        recipe: Arc<Recipe>,
        events: mpsc::Sender<GuestEvent>,
    ) -> Result<Arc<dyn Machine>>;

    /// A warm restore from the root-listed `template` (`docs/RUST_SNAPSHOTS.md` §2). A factory
    /// without a verified restore path refuses; a warm START never falls back to a cold boot.
    fn warm_machine(
        &self,
        _handle: &Handle,
        _recipe: Arc<Recipe>,
        _events: mpsc::Sender<GuestEvent>,
        _template: &crate::templates::TemplateEntry,
    ) -> Result<Arc<dyn Machine>> {
        bail!("warm restore is not available from this factory")
    }
}

/// Unix milliseconds of a monotonic instant (now's wall clock minus the instant's age), so the
/// helper's stage marks line up with the controller's and the guests' clocks.
pub(crate) fn unix_ms(at: std::time::Instant) -> u64 {
    let wall = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64);
    wall.saturating_sub(at.elapsed().as_millis() as u64)
}

pub(crate) trait Machine: Send + Sync {
    fn start(&self) -> Task<'_, Result<openswarm_sandbox::firecracker::StartupReadback>>;
    /// Optional fixed progress. Existing machines need not implement provider diagnostics.
    fn start_observed<'a>(
        &'a self,
        _progress: Option<&'a mut Attempt>,
    ) -> Task<'a, Result<openswarm_sandbox::firecracker::StartupReadback>> {
        self.start()
    }
    /// Synchronous cancellation + kernel kill; never takes the operation mutex.
    fn interrupt(&self) -> Result<()>;
    fn cleanup(&self) -> Task<'_, Result<HostReadback>>;
    /// The wall-clock seconds sent in this clone's `RestoreBind`; `None` until it was sent (and
    /// always for a cold machine), which makes a `bound` fact unacceptable.
    fn bind_realtime_s(&self) -> Option<i64> {
        None
    }
    /// The last START's stage boundaries in Unix ms, in order (the provider's `start.*` steps,
    /// then `start.readback` and `start.facts`); empty when the machine records none.
    fn start_timings(&self) -> Vec<(&'static str, u64)> {
        Vec::new()
    }
}

struct Entry {
    observation_identity: Identity,
    status: Mutex<Status>,
    published: AtomicBool,
    machine: Option<Arc<dyn Machine>>,
    start: Mutex<Option<JoinHandle<()>>>,
    collector: Mutex<Option<JoinHandle<()>>>,
    stop_lock: Mutex<()>,
    cancelled: AtomicBool,
    changed: Notify,
    facts: Mutex<Vec<RootFact>>,
    fact_bytes: AtomicUsize,
    /// Started by `START { warm: true }`: the restored-handle first-facts rule applies.
    warm: bool,
    /// When this handle was registered (its START received), for the start-timing record.
    registered_at: std::time::Instant,
}

struct Entries {
    handles: BTreeMap<Handle, Arc<Entry>>,
    requests: BTreeMap<RequestId, Handle>,
    recipes: BTreeMap<RecipeDigest, Handle>,
}

pub(crate) struct Service {
    startup: Option<Observer>,
    config: Arc<Config>,
    registered: BTreeMap<RecipeDigest, Arc<Recipe>>,
    factory: Arc<dyn Factory>,
    store: Arc<dyn Store>,
    entries: Mutex<Entries>,
    starts: Arc<Semaphore>,
    storage_failed: AtomicBool,
    closing: AtomicBool,
    recovered_unresolved: bool,
    total_fact_bytes: AtomicUsize,
    /// Every accepted clone's `random_sample`; a repeat refuses (`snapshot.py:133-138`).
    samples: std::sync::Mutex<std::collections::BTreeSet<String>>,
}

/// Operator diagnostics are bounded before formatting and never become guest facts.
fn start_error_text(error: &anyhow::Error) -> String {
    use std::fmt::Write;
    struct Bounded(String);
    impl std::fmt::Write for Bounded {
        fn write_str(&mut self, value: &str) -> std::fmt::Result {
            for ch in value.chars() {
                let ch = if ch.is_control() { ' ' } else { ch };
                if self.0.len() + ch.len_utf8() > 2048 {
                    return Err(std::fmt::Error);
                }
                self.0.push(ch);
            }
            Ok(())
        }
    }
    let mut output = Bounded(String::with_capacity(2048));
    if write!(&mut output, "{error:#}").is_err() {
        output.0.push_str(" [truncated]");
    }
    output.0
}

impl Service {
    pub(crate) fn new(
        config: Arc<Config>,
        factory: Arc<dyn Factory>,
        store: Arc<dyn Store>,
    ) -> Result<Arc<Self>> {
        Self::new_observed(config, factory, store, None)
    }

    pub(crate) fn new_observed(
        config: Arc<Config>,
        factory: Arc<dyn Factory>,
        store: Arc<dyn Store>,
        startup: Option<Observer>,
    ) -> Result<Arc<Self>> {
        let mut entries = Entries {
            handles: BTreeMap::new(),
            requests: BTreeMap::new(),
            recipes: BTreeMap::new(),
        };
        let mut unresolved = store.blocked();
        let mut recovered_facts = store.facts();
        let mut total_fact_bytes = 0;
        for status in store.recovered() {
            let facts = recovered_facts.remove(&status.handle).unwrap_or_default();
            let fact_bytes = facts
                .iter()
                .map(|fact| serde_json::to_vec(fact).map(|v| v.len()))
                .collect::<Result<Vec<_>, _>>()?
                .into_iter()
                .sum();
            total_fact_bytes += fact_bytes;
            unresolved |= status.state != State::Stopped ||
                status.readback.as_ref().is_none_or(|p| !p.complete());
            entries.requests.insert(status.request_id.clone(), status.handle.clone());
            entries.recipes.insert(status.recipe.clone(), status.handle.clone());
            entries.handles.insert(
                status.handle.clone(),
                Arc::new(Entry {
                    observation_identity: Identity::new(&status.handle, status.role, false),
                    status: Mutex::new(status),
                    published: AtomicBool::new(true),
                    machine: None,
                    start: Mutex::new(None),
                    collector: Mutex::new(None),
                    stop_lock: Mutex::new(()),
                    cancelled: AtomicBool::new(true),
                    changed: Notify::new(),
                    facts: Mutex::new(facts),
                    fact_bytes: AtomicUsize::new(fact_bytes),
                    warm: false,
                    registered_at: std::time::Instant::now(),
                }),
            );
        }
        Ok(Arc::new(Self {
            startup,
            registered: config.registered()?,
            starts: Arc::new(Semaphore::new(config.limits.concurrent_starts)),
            config,
            factory,
            store,
            entries: Mutex::new(entries),
            storage_failed: AtomicBool::new(false),
            closing: AtomicBool::new(false),
            recovered_unresolved: unresolved,
            total_fact_bytes: AtomicUsize::new(total_fact_bytes),
            samples: std::sync::Mutex::new(std::collections::BTreeSet::new()),
        }))
    }

    async fn retain(
        &self,
        entry: &Entry,
        update: impl FnOnce(&mut Status),
        fact: Option<RootFact>,
    ) -> Result<()> {
        let mut current = entry.status.lock().await;
        let mut next = current.clone();
        update(&mut next);
        let store = self.store.clone();
        let saved = next.clone();
        match tokio::task::spawn_blocking(move || store.append(&saved, fact, None)).await {
            Ok(Ok(())) => {
                *current = next;
                entry.changed.notify_waiters();
                Ok(())
            }
            result => {
                self.storage_failed.store(true, Ordering::Release);
                current.failure = Some(Failure::StorageFailed);
                entry.changed.notify_waiters();
                bail!("lifecycle durability failure: {result:?}")
            }
        }
    }

    async fn entry(&self, target: &Selector) -> Option<Arc<Entry>> {
        let entries = self.entries.lock().await;
        let handle = match target {
            Selector::Handle { handle } => handle,
            Selector::Request { request_id } => entries.requests.get(request_id)?,
        };
        entries.handles.get(handle).cloned()
    }

    async fn register(
        self: &Arc<Self>,
        recipe_id: RecipeDigest,
        request_id: RequestId,
        warm: bool,
    ) -> Result<(Arc<Entry>, bool), Failure> {
        let mut entries = self.entries.lock().await;
        if let Some(handle) = entries.requests.get(&request_id) {
            let entry = entries.handles.get(handle).ok_or(Failure::UnknownOutcome)?.clone();
            drop(entries);
            if entry.status.lock().await.recipe != recipe_id || entry.warm != warm {
                return Err(Failure::Refused);
            }
            if !entry.published.load(Ordering::Acquire) {
                return Err(Failure::UnknownOutcome);
            }
            return Ok((entry, false));
        }
        if self.closing.load(Ordering::Acquire) ||
            self.recovered_unresolved ||
            self.storage_failed.load(Ordering::Acquire)
        {
            return Err(Failure::UnknownOutcome);
        }
        let recipe = self.registered.get(&recipe_id).ok_or(Failure::Refused)?.clone();
        if entries.requests.len() >= self.config.limits.requests ||
            entries.handles.len() >= self.config.limits.guests ||
            entries.recipes.contains_key(&recipe_id)
        {
            return Err(Failure::Busy);
        }
        let mut handle = Handle::from_bytes(rand::random());
        while entries.handles.contains_key(&handle) {
            handle = Handle::from_bytes(rand::random());
        }
        // The helper resolves the template; the coordinator never names or learns it.
        let template = if warm {
            let templates = self.config.templates.as_ref().ok_or(Failure::Refused)?;
            let value = serde_json::to_value(&*recipe).map_err(|_| Failure::Invalid)?;
            let digest =
                crate::templates::recipe_limits_digest(&value).map_err(|_| Failure::Invalid)?;
            Some(templates.resolve(&digest, true).map_err(|_| Failure::Refused)?.cloned()).flatten()
        } else {
            None
        };
        let (events, receiver) = mpsc::channel(64);
        let machine = match &template {
            Some(t) => self.factory.warm_machine(&handle, recipe.clone(), events, t),
            None => self.factory.machine(&handle, recipe.clone(), events),
        }
        .map_err(|_| if warm { Failure::Refused } else { Failure::Invalid })?;
        let entry = Arc::new(Entry {
            observation_identity: Identity::new(&handle, recipe.role, warm),
            published: AtomicBool::new(false),
            status: Mutex::new(Status {
                handle: handle.clone(),
                request_id: request_id.clone(),
                recipe: recipe_id.clone(),
                role: recipe.role,
                state: State::Registered,
                failure: None,
                facts: FactsState::Pending,
                readback: None,
                startup: None,
            }),
            machine: Some(machine),
            start: Mutex::new(None),
            collector: Mutex::new(None),
            stop_lock: Mutex::new(()),
            cancelled: AtomicBool::new(false),
            changed: Notify::new(),
            facts: Mutex::new(Vec::new()),
            fact_bytes: AtomicUsize::new(0),
            warm,
            registered_at: std::time::Instant::now(),
        });
        let mut observed = Attempt::new(
            self.startup.as_ref(),
            entry.observation_identity,
            entry.registered_at,
            Kind::Start,
        );
        observed.begin(Stage::Ownership);
        let mut start_slot = entry.start.lock().await;
        // In-memory cleanup ownership also survives a failed publication.
        entries.requests.insert(request_id, handle.clone());
        entries.recipes.insert(recipe_id, handle.clone());
        entries.handles.insert(handle, entry.clone());
        drop(entries); // Disk I/O must never hold the lookup lock needed by emergency STOP.
        let retained = self.retain(&entry, |_| {}, None).await;
        observed.end(Stage::Ownership, retained.is_ok());
        if retained.is_err() {
            observed.outcome(Outcome::Failed(Stage::Ownership));
            return Err(Failure::StorageFailed);
        }
        entry.published.store(true, Ordering::Release);
        let service = self.clone();
        let owned = entry.clone();
        *entry.collector.lock().await = Some(tokio::spawn(async move {
            service.collect(owned, receiver).await;
        }));
        let service = self.clone();
        let owned = entry.clone();
        *start_slot = Some(tokio::spawn(async move {
            service.launch(owned, observed).await;
        }));
        drop(start_slot);
        Ok((entry, true))
    }

    async fn launch(self: Arc<Self>, entry: Arc<Entry>, mut observed: Attempt) {
        let wake = entry.changed.notified();
        let permit = if entry.cancelled.load(Ordering::Acquire) {
            None
        } else {
            observed.begin(Stage::PermitWait);
            tokio::select! { permit = self.starts.acquire() => permit.ok(), _ = wake => None }
        };
        observed.end(Stage::PermitWait, permit.is_some());
        observed.cancel(entry.cancelled.load(Ordering::Acquire));
        if permit.is_none() || entry.cancelled.load(Ordering::Acquire) {
            observed.outcome(Outcome::InterruptedBeforeStart);
            let _saved = self.retain(&entry, |s| s.state = State::Stopping, None).await;
            return;
        }
        observed.begin(Stage::Starting);
        let starting = self.retain(&entry, |s| s.state = State::Starting, None).await;
        observed.end(Stage::Starting, starting.is_ok());
        if starting.is_err() {
            observed.outcome(Outcome::Failed(Stage::Starting));
            entry.cancelled.store(true, Ordering::Release);
            observed.cancel(true);
            return;
        }
        let Some(machine) = &entry.machine else {
            return;
        };
        let permitted = std::time::Instant::now();
        observed.begin(Stage::MachineStart);
        let started = machine.start_observed(Some(&mut observed)).await;
        observed.machine_done(started.is_ok());
        observed.cancel(entry.cancelled.load(Ordering::Acquire));
        let (phase, error) = match started {
            Ok(startup) => {
                observed.begin(Stage::Running);
                let published = self.publish_startup(&entry, startup).await;
                observed.end(Stage::Running, published.is_ok());
                match published {
                    Ok(()) => {
                        observed.outcome(Outcome::Running);
                        observed.begin(Stage::TimingWrite);
                        let saved = self
                            .record_start(&entry, permitted, machine.start_timings(), None)
                            .await;
                        observed.end(Stage::TimingWrite, saved);
                        observed.cancel(entry.cancelled.load(Ordering::Acquire));
                        return;
                    }
                    Err(error) => {
                        observed.outcome(Outcome::Failed(Stage::Running));
                        ("startup publication", error)
                    }
                }
            }
            Err(error) => {
                observed.outcome(Outcome::Failed(Stage::MachineStart));
                ("native start", error)
            }
        };
        observed.begin(Stage::TimingWrite);
        let saved = self
            .record_start(
                &entry,
                permitted,
                machine.start_timings(),
                Some((phase, start_error_text(&error))),
            )
            .await;
        observed.end(Stage::TimingWrite, saved);
        // The native helper's stderr is root-owned operator evidence. A closed log must
        // never panic or prevent cleanup, and no error text enters the wire protocol.
        {
            use std::io::Write;
            let handle = entry.status.lock().await.handle.clone();
            let _ = writeln!(
                std::io::stderr().lock(),
                "lifecycle START {} {phase}: {}",
                handle.as_str(),
                start_error_text(&error)
            );
        }
        observed.begin(Stage::Cleanup);
        observed.cleanup(openswarm_sandbox::startup::Cleanup::Incomplete);
        let (cleaned, retained) = self.finish_failed_start(&entry, machine).await;
        observed.end(
            Stage::Cleanup,
            cleaned == openswarm_sandbox::startup::Cleanup::ReturnedComplete && retained,
        );
        observed.cleanup(cleaned);
        observed.cleanup_retained(retained);
        observed.cancel(entry.cancelled.load(Ordering::Acquire));
    }

    /// The start-timing record of one START (`evidence/timings/start-<handle>.json`): Unix ms of
    /// its registration, of the helper's start permit, of each machine stage, and of Running, or
    /// the failure's phase and text. Measurement only: a failed write never fails the start.
    async fn record_start(
        &self,
        entry: &Entry,
        permitted: std::time::Instant,
        stages: Vec<(&'static str, u64)>,
        failure: Option<(&str, String)>,
    ) -> bool {
        let status = entry.status.lock().await.clone();
        let record = serde_json::json!({
            "protocol": "openswarm.lifecycle.timing.v1",
            "handle": status.handle.as_str(),
            "role": status.role,
            "registered_ms": unix_ms(entry.registered_at),
            "permit_ms": unix_ms(permitted),
            "stages": stages,
            "running_ms": failure.is_none().then(|| unix_ms(std::time::Instant::now())),
            "failure": failure.map(|(phase, text)| serde_json::json!({"phase": phase, "error": text})),
        });
        let name = format!("start-{}.json", status.handle.as_str());
        if let Ok(bytes) = serde_json::to_vec(&record) {
            let store = self.store.clone();
            matches!(
                tokio::task::spawn_blocking(move || store.timing(&name, &bytes)).await,
                Ok(Ok(()))
            )
        } else {
            false
        }
    }

    async fn publish_startup(
        &self,
        entry: &Entry,
        startup: openswarm_sandbox::firecracker::StartupReadback,
    ) -> Result<()> {
        let mut current = entry.status.lock().await;
        // This check and publication share the status lock with STOP's Stopping transition.
        if current.state != State::Starting || entry.cancelled.load(Ordering::Acquire) {
            bail!("cancelled or obsolete startup cannot publish Running");
        }
        let mut next = current.clone();
        next.state = State::Running;
        next.startup = Some(crate::store::startup_digest(&startup)?);
        let store = self.store.clone();
        let saved = next.clone();
        if !matches!(
            tokio::task::spawn_blocking(move || store.append(&saved, None, Some(startup))).await,
            Ok(Ok(()))
        ) {
            self.storage_failed.store(true, Ordering::Release);
            bail!("startup receipt durability failed");
        }
        *current = next;
        entry.changed.notify_waiters();
        Ok(())
    }

    async fn finish_failed_start(
        &self,
        entry: &Entry,
        machine: &Arc<dyn Machine>,
    ) -> (openswarm_sandbox::startup::Cleanup, bool) {
        entry.cancelled.store(true, Ordering::Release);
        let _kill = machine.interrupt();
        let cleaned = machine.cleanup().await.ok();
        let outcome = if cleaned.as_ref().is_some_and(HostReadback::complete) {
            openswarm_sandbox::startup::Cleanup::ReturnedComplete
        } else {
            openswarm_sandbox::startup::Cleanup::Failed
        };
        let _retained = self
            .retain(
                entry,
                |s| {
                    s.state = State::Failed;
                    s.failure.get_or_insert(Failure::UnknownOutcome);
                    s.readback = cleaned;
                },
                None,
            )
            .await;
        entry.changed.notify_waiters();
        (outcome, _retained.is_ok())
    }

    async fn collect(self: Arc<Self>, entry: Arc<Entry>, mut receiver: mpsc::Receiver<GuestEvent>) {
        let recipe_id = entry.status.lock().await.recipe.clone();
        let expected = self
            .registered
            .get(&recipe_id)
            .map(|recipe| recipe.launches_digest.as_str().to_owned());
        let mut version_seen = false;
        let mut launches_seen = false;
        let registered = self.registered.get(&recipe_id).cloned();
        let world_required = registered.as_ref().is_some_and(|recipe| recipe.role != Role::Agent);
        let mut world_seen = false;
        let template_role = registered.as_ref().is_some_and(|r| r.role == Role::Template);
        let mut restored_seen = false;
        let mut bound_seen = false;
        let mut sealed_seen = false;
        let mut ended = false;
        let mut host_fault = false;
        let mut ready_observed = false;
        while let Some(event) = receiver.recv().await {
            match event {
                GuestEvent::HostFault => {
                    if host_fault {
                        continue;
                    }
                    host_fault = true;
                    entry.cancelled.store(true, Ordering::Release);
                    if let Some(machine) = &entry.machine {
                        let _kill = machine.interrupt();
                    }
                    let fact = RootFact::Log { line: HOST_RELAY_FAULT.into() };
                    if self
                        .retain(
                            &entry,
                            |s| {
                                s.failure = Some(Failure::EvidenceIncomplete);
                                s.facts = FactsState::Failed;
                                if matches!(
                                    s.state,
                                    State::Registered | State::Starting | State::Running
                                ) {
                                    s.state = State::Failed;
                                }
                            },
                            Some(fact.clone()),
                        )
                        .await
                        .is_ok()
                    {
                        entry.facts.lock().await.push(fact);
                    }
                    entry.changed.notify_waiters();
                }
                GuestEvent::Fact(fact) => {
                    let first_ready = matches!(&fact, RootFact::Ready {}) && !ready_observed;
                    let mut ready = if first_ready {
                        ready_observed = true;
                        Attempt::new(
                            self.startup.as_ref(),
                            entry.observation_identity,
                            entry.registered_at,
                            Kind::Ready,
                        )
                    } else {
                        Attempt::default()
                    };
                    ready.begin(Stage::ReadyValidation);
                    ready.cancel(entry.cancelled.load(Ordering::Acquire));
                    if host_fault {
                        ready.end(Stage::ReadyValidation, false);
                        ready.outcome(Outcome::ReadyRejected);
                        continue;
                    }
                    if ended {
                        ready.end(Stage::ReadyValidation, false);
                        ready.outcome(Outcome::ReadyRejected);
                        break;
                    }
                    if !version_seen {
                        if !matches!(&fact, RootFact::Facts { v } if *v == openswarm_proto::FACTS_VERSION)
                        {
                            ready.end(Stage::ReadyValidation, false);
                            ready.outcome(Outcome::ReadyRejected);
                            break;
                        }
                        version_seen = true;
                    } else if matches!(&fact, RootFact::Facts { .. }) {
                        ready.end(Stage::ReadyValidation, false);
                        ready.outcome(Outcome::ReadyRejected);
                        break;
                    }
                    if !self.snapshot_fact_ok(
                        &entry,
                        &fact,
                        template_role,
                        launches_seen,
                        &mut restored_seen,
                        &mut bound_seen,
                        &mut sealed_seen,
                    ) {
                        ready.end(Stage::ReadyValidation, false);
                        ready.outcome(Outcome::ReadyRejected);
                        break;
                    }
                    if let RootFact::Launches { digest } = &fact {
                        if launches_seen || expected.as_ref() != Some(digest) {
                            ready.end(Stage::ReadyValidation, false);
                            ready.outcome(Outcome::ReadyRejected);
                            break;
                        }
                        launches_seen = true;
                    }
                    if let RootFact::World { bundle_sha256, python, sdk_sha256 } = &fact {
                        let Some(recipe) = registered.as_ref() else {
                            ready.end(Stage::ReadyValidation, false);
                            ready.outcome(Outcome::ReadyRejected);
                            break;
                        };
                        let expected_bundle =
                            recipe.settings.get("bundle_sha256").map(String::as_str).unwrap_or("");
                        if !world_required ||
                            world_seen ||
                            !launches_seen ||
                            bundle_sha256 != expected_bundle ||
                            recipe.settings.get("python_sha256") != Some(python) ||
                            recipe.settings.get("sdk_sha256") != Some(sdk_sha256)
                        {
                            ready.end(Stage::ReadyValidation, false);
                            ready.outcome(Outcome::ReadyRejected);
                            break;
                        }
                        world_seen = true;
                    }
                    if matches!(&fact, RootFact::Ready {} | RootFact::Survivors { .. }) &&
                        (!launches_seen || (world_required && !world_seen))
                    {
                        ready.end(Stage::ReadyValidation, false);
                        ready.outcome(Outcome::ReadyRejected);
                        break;
                    }
                    let bytes = match serde_json::to_vec(&fact) {
                        Ok(v) => v.len(),
                        Err(_) => {
                            ready.end(Stage::ReadyValidation, false);
                            ready.outcome(Outcome::ReadyRejected);
                            break;
                        }
                    };
                    let mut facts = entry.facts.lock().await;
                    let total = self.total_fact_bytes.fetch_add(bytes, Ordering::AcqRel) + bytes;
                    let own = entry.fact_bytes.fetch_add(bytes, Ordering::AcqRel) + bytes;
                    if facts.len() >= self.config.limits.facts_per_guest ||
                        own > self.config.limits.fact_bytes_per_guest ||
                        total > self.config.limits.fact_bytes_total
                    {
                        ready.end(Stage::ReadyValidation, false);
                        ready.outcome(Outcome::ReadyRejected);
                        break;
                    }
                    ready.end(Stage::ReadyValidation, true);
                    ready.begin(Stage::ReadyRetention);
                    let retained = self
                        .retain(&entry, |s| s.facts = FactsState::Streaming, Some(fact.clone()))
                        .await;
                    ready.end(Stage::ReadyRetention, retained.is_ok());
                    if retained.is_err() {
                        ready.outcome(Outcome::Failed(Stage::ReadyRetention));
                        break;
                    }
                    ready.outcome(Outcome::ReadyRetained);
                    ready.cancel(entry.cancelled.load(Ordering::Acquire));
                    drop(ready); // The legacy timing write is not part of Ready retention.
                    if matches!(&fact, RootFact::Ready {}) {
                        // measurement only (`evidence/timings/ready-<handle>.json`)
                        let handle = entry.status.lock().await.handle.as_str().to_string();
                        let bytes = serde_json::to_vec(&serde_json::json!({
                            "protocol": "openswarm.lifecycle.timing.v1",
                            "handle": handle,
                            "ready_ms": unix_ms(std::time::Instant::now()),
                        }))
                        .unwrap_or_default();
                        let store = self.store.clone();
                        let name = format!("ready-{handle}.json");
                        let _measured =
                            tokio::task::spawn_blocking(move || store.timing(&name, &bytes)).await;
                    }
                    facts.push(fact);
                }
                GuestEvent::End(end) => {
                    if ended {
                        break;
                    }
                    ended = true;
                    let end = if host_fault ||
                        (end == FactsState::Complete &&
                            (!version_seen ||
                                !launches_seen ||
                                (world_required && !world_seen)))
                    {
                        FactsState::Failed
                    } else {
                        end
                    };
                    let _retained = self
                        .retain(
                            &entry,
                            |s| {
                                s.facts = end;
                                if end != FactsState::Complete {
                                    s.failure.get_or_insert(Failure::EvidenceIncomplete);
                                }
                            },
                            None,
                        )
                        .await;
                }
            }
        }
        if ended || host_fault {
            return;
        }
        entry.cancelled.store(true, Ordering::Release);
        if let Some(machine) = &entry.machine {
            let _kill = machine.interrupt();
        }
        let _retained = self
            .retain(
                &entry,
                |s| {
                    s.facts = FactsState::Failed;
                    s.failure = Some(Failure::EvidenceIncomplete);
                },
                None,
            )
            .await;
    }

    async fn stop(&self, entry: &Arc<Entry>) -> Result<Status, Failure> {
        entry.cancelled.store(true, Ordering::Release);
        entry.changed.notify_waiters();
        let interrupted = entry.machine.as_ref().map(|machine| machine.interrupt());
        let _stop = entry.stop_lock.lock().await;
        let status = entry.status.lock().await.clone();
        if status.state == State::Stopped &&
            status.readback.as_ref().is_some_and(HostReadback::complete)
        {
            return Ok(status);
        }
        let Some(machine) = &entry.machine else {
            return Err(Failure::CleanupIncomplete);
        };
        let durable = self.retain(entry, |s| s.state = State::Stopping, None).await;
        let start_task = { entry.start.lock().await.take() };
        if let Some(mut task) = start_task {
            match tokio::time::timeout(Duration::from_secs(30), &mut task).await {
                Err(_) => {
                    *entry.start.lock().await = Some(task);
                    return Err(Failure::CleanupIncomplete);
                }
                Ok(Err(_)) => {
                    let _saved = self
                        .retain(
                            entry,
                            |s| {
                                s.failure = Some(Failure::UnknownOutcome);
                            },
                            None,
                        )
                        .await;
                }
                Ok(Ok(())) => {}
            }
        }
        let proof = machine.cleanup().await.map_err(|_| Failure::CleanupIncomplete)?;
        let collector_task = { entry.collector.lock().await.take() };
        if let Some(mut task) = collector_task {
            match tokio::time::timeout(Duration::from_secs(5), &mut task).await {
                Ok(Ok(())) => {}
                outcome => {
                    if outcome.is_err() {
                        task.abort();
                        let _joined = task.await;
                    }
                    self.retain(
                        entry,
                        |s| {
                            s.facts = FactsState::Missing;
                            s.failure = Some(Failure::EvidenceIncomplete);
                        },
                        None,
                    )
                    .await
                    .map_err(|_| Failure::StorageFailed)?;
                }
            }
        }
        if interrupted.is_some_and(|result| result.is_err()) || !proof.complete() {
            return Err(Failure::CleanupIncomplete);
        }
        if durable.is_err() {
            return Err(Failure::StorageFailed);
        }
        self.retain(
            entry,
            |s| {
                s.state = State::Stopped;
                s.readback = Some(proof);
                if s.facts != FactsState::Complete {
                    if s.facts != FactsState::Failed {
                        s.facts = FactsState::Missing;
                    }
                    s.failure.get_or_insert(Failure::EvidenceIncomplete);
                }
            },
            None,
        )
        .await
        .map_err(|_| Failure::StorageFailed)?;
        Ok(entry.status.lock().await.clone())
    }

    /// The snapshot first-facts rule (`docs/RUST_SNAPSHOTS.md` §2.5): a restored handle reads
    /// `facts, restored, bound, launches, …` and `ready` requires both; a cold handle refuses
    /// `sealed`/`restored`/`bound`; a template handle refuses `ready`, `restored` and `bound` and
    /// reports `sealed` once, after `launches`. Called after the version check.
    #[allow(clippy::too_many_arguments)]
    fn snapshot_fact_ok(
        &self,
        entry: &Entry,
        fact: &RootFact,
        template_role: bool,
        launches_seen: bool,
        restored_seen: &mut bool,
        bound_seen: &mut bool,
        sealed_seen: &mut bool,
    ) -> bool {
        if template_role {
            return match fact {
                RootFact::Ready {} | RootFact::Restored { .. } | RootFact::Bound { .. } => false,
                RootFact::Sealed { .. } if *sealed_seen || !launches_seen => false,
                RootFact::Sealed { .. } => {
                    *sealed_seen = true;
                    true
                }
                _ => true,
            };
        }
        if !entry.warm {
            return !matches!(
                fact,
                RootFact::Sealed { .. } | RootFact::Restored { .. } | RootFact::Bound { .. }
            );
        }
        match fact {
            RootFact::Facts { .. } => true,
            RootFact::Sealed { .. } => false,
            RootFact::Restored { generation } => {
                if *restored_seen || *generation < 1 {
                    return false;
                }
                *restored_seen = true;
                true
            }
            RootFact::Bound { boot_id, random_sample, realtime_s } => {
                if !*restored_seen || *bound_seen {
                    return false;
                }
                let Some(sent) = entry.machine.as_ref().and_then(|m| m.bind_realtime_s()) else {
                    return false;
                };
                let Ok(mut samples) = self.samples.lock() else {
                    return false;
                };
                let bound = openswarm_sandbox::snapshot::Bound {
                    boot_id: boot_id.clone(),
                    random_sample: random_sample.clone(),
                    realtime_s: *realtime_s,
                };
                let restored = openswarm_sandbox::snapshot::Restored { generation: 1 };
                if openswarm_sandbox::snapshot::check_restore_facts(
                    &restored,
                    &bound,
                    sent,
                    samples.iter().map(String::as_str),
                )
                .is_err()
                {
                    return false;
                }
                // Boot ids are unique across clones too (`snapshot_smoke.py:87-92`); the set
                // holds 64-hex samples and 36-char UUIDs, which can never collide.
                if !samples.insert(boot_id.clone()) {
                    return false;
                }
                samples.insert(random_sample.clone());
                *bound_seen = true;
                true
            }
            // Nothing but `restored` then `bound` may precede `launches` on a restored handle.
            _ => *restored_seen && *bound_seen,
        }
    }

    async fn dispatch(self: &Arc<Self>, command: Command) -> Result<Reply, Failure> {
        match command {
            Command::Describe { recipe } => Ok(Reply::Described {
                recipe: self
                    .config
                    .public(self.registered.get(&recipe).ok_or(Failure::Refused)?)
                    .map_err(|_| Failure::Invalid)?,
            }),
            Command::Status { target } => Ok(Reply::Status {
                status: self
                    .entry(&target)
                    .await
                    .ok_or(Failure::Refused)?
                    .status
                    .lock()
                    .await
                    .clone(),
            }),
            Command::Stop { target } => Ok(Reply::Stopped {
                status: self.stop(&self.entry(&target).await.ok_or(Failure::Refused)?).await?,
            }),
            Command::Facts { handle, cursor } => {
                let entry = self
                    .entry(&Selector::Handle { handle: handle.clone() })
                    .await
                    .ok_or(Failure::Refused)?;
                let facts = entry.facts.lock().await;
                let from = usize::try_from(cursor).map_err(|_| Failure::Invalid)?;
                if from > facts.len() {
                    return Err(Failure::Invalid);
                }
                let mut page = Vec::new();
                let mut bytes = 0;
                for fact in facts.iter().skip(from).take(MAX_PAGE_FACTS) {
                    let size = serde_json::to_vec(fact).map_err(|_| Failure::Invalid)?.len();
                    if bytes + size > MAX_RESPONSE / 2 {
                        break;
                    }
                    bytes += size;
                    page.push(fact.clone());
                }
                let status = entry.status.lock().await;
                Ok(Reply::Facts {
                    page: FactsPage {
                        handle,
                        role: status.role,
                        cursor,
                        next_cursor: cursor + page.len() as u64,
                        state: status.facts,
                        facts: page,
                    },
                })
            }
            Command::Start { .. } => Err(Failure::Invalid),
        }
    }

    pub(crate) async fn connection(self: Arc<Self>, mut socket: UnixStream, emergency: bool) {
        if !socket.peer_cred().is_ok_and(|peer| peer.uid() == self.config.coordinator_uid) {
            return;
        }
        let request = match frame::read_request(&mut socket).await {
            Ok(v) => v,
            Err(_) => return,
        };
        if emergency && !matches!(request.command, Command::Stop { .. }) {
            return;
        }
        let mut original_entry = None;
        let result = if let Command::Start { recipe, request_id, warm } = request.command {
            match self.register(recipe, request_id, warm).await {
                Ok((entry, original)) => {
                    if !original {
                        Ok(Reply::Started { status: entry.status.lock().await.clone() })
                    } else {
                        original_entry = Some(entry.clone());
                        use tokio::io::AsyncReadExt;
                        let mut gone = [0];
                        let wait = async {
                            loop {
                                let notified = entry.changed.notified();
                                let status = entry.status.lock().await.clone();
                                if !matches!(status.state, State::Registered | State::Starting) {
                                    return status;
                                }
                                notified.await;
                            }
                        };
                        tokio::select! {
                            status = wait => Ok(Reply::Started { status }),
                            _ = socket.read(&mut gone) => { let _stopped = self.stop(&entry).await; return; }
                        }
                    }
                }
                Err(code) => Err(code),
            }
        } else {
            self.dispatch(request.command).await
        };
        let reply = result.unwrap_or_else(|code| Reply::Refused { code });
        if frame::write_response(&mut socket, &Response::new(reply)).await.is_err() &&
            let Some(entry) = original_entry
        {
            let _stopped = self.stop(&entry).await;
        }
    }

    pub(crate) async fn shutdown(&self) -> Result<()> {
        self.closing.store(true, Ordering::Release);
        let entries: Vec<_> = self.entries.lock().await.handles.values().cloned().collect();
        let mut failures = 0;
        for entry in &entries {
            entry.cancelled.store(true, Ordering::Release);
            if let Some(machine) = &entry.machine &&
                machine.interrupt().is_err()
            {
                failures += 1;
            }
        }
        for entry in entries {
            // A refused or incomplete cleanup gets one more attempt before shutdown reports it:
            // this is the last owner able to finish it.
            if self.stop(&entry).await.is_err() && self.stop(&entry).await.is_err() {
                failures += 1;
            }
        }
        if failures != 0 {
            bail!("{failures} owned VMs have incomplete shutdown evidence");
        }
        Ok(())
    }
}

pub(crate) async fn serve(
    service: Arc<Service>,
    normal: UnixListener,
    emergency: UnixListener,
    stop: impl Future<Output = ()>,
) -> Result<()> {
    let normal_slots = Arc::new(Semaphore::new(64));
    let emergency_slots = Arc::new(Semaphore::new(8));
    let mut connections = JoinSet::new();
    tokio::pin!(stop);
    let listening: Result<()> = async {
    loop {
        tokio::select! {
            _ = &mut stop => break,
            accepted = normal.accept() => {
                let (socket, _) = accepted?;
                if let Ok(permit) = normal_slots.clone().try_acquire_owned() {
                    let service = service.clone();
                    connections.spawn(async move { let _permit = permit; service.connection(socket, false).await; });
                }
            }
            accepted = emergency.accept() => {
                let (socket, _) = accepted?;
                if let Ok(permit) = emergency_slots.clone().try_acquire_owned() {
                    let service = service.clone();
                    connections.spawn(async move { let _permit = permit; service.connection(socket, true).await; });
                }
            }
            Some(result) = connections.join_next(), if !connections.is_empty() => { result?; }
        }
    }
    Ok(())
    }.await;
    let outcome = service.shutdown().await;
    connections.abort_all();
    while connections.join_next().await.is_some() {}
    outcome?;
    listening
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::config::{Artifact, Limits, SocketSlot};
    use std::sync::{atomic::AtomicUsize, Mutex as StdMutex};

    #[test]
    fn start_diagnostics_keep_causes_and_bound_control_safe_output() {
        let error = anyhow::anyhow!("lock busy\n\u{1b}[31m").context("native startup");
        assert_eq!(start_error_text(&error), "native startup: lock busy  [31m");
        let long = anyhow::anyhow!("é".repeat(4096));
        let output = start_error_text(&long);
        assert_eq!(output.len(), 2048 + " [truncated]".len());
        assert!(output.ends_with(" [truncated]"));
        assert!(!output.chars().any(char::is_control));
    }

    #[derive(Default)]
    struct MemoryStore {
        history: StdMutex<Vec<Status>>,
        writes: AtomicUsize,
        fail_at: AtomicUsize,
        blocked: AtomicBool,
    }
    impl Store for MemoryStore {
        fn append(
            &self,
            status: &Status,
            _: Option<RootFact>,
            _: Option<openswarm_sandbox::firecracker::StartupReadback>,
        ) -> Result<()> {
            let n = self.writes.fetch_add(1, Ordering::SeqCst) + 1;
            if self.fail_at.load(Ordering::SeqCst) == n {
                bail!("injected durability failure");
            }
            self.history.lock().unwrap().push(status.clone());
            Ok(())
        }
        fn recovered(&self) -> Vec<Status> {
            Vec::new()
        }
        fn blocked(&self) -> bool {
            self.blocked.load(Ordering::SeqCst)
        }
        fn facts(&self) -> BTreeMap<Handle, Vec<RootFact>> {
            BTreeMap::new()
        }
    }
    struct TestMachine {
        started: AtomicUsize,
        cleaned: AtomicUsize,
        cancelled: AtomicBool,
        wake: Notify,
        wait: bool,
        events: StdMutex<Option<mpsc::Sender<GuestEvent>>>,
    }
    impl Machine for TestMachine {
        fn start(&self) -> Task<'_, Result<openswarm_sandbox::firecracker::StartupReadback>> {
            Box::pin(async move {
                self.started.fetch_add(1, Ordering::SeqCst);
                if self.wait {
                    loop {
                        let wake = self.wake.notified();
                        if self.cancelled.load(Ordering::SeqCst) {
                            break;
                        }
                        wake.await;
                    }
                    bail!("cancelled fixture");
                }
                Ok(startup_fixture())
            })
        }
        fn interrupt(&self) -> Result<()> {
            self.cancelled.store(true, Ordering::SeqCst);
            self.wake.notify_waiters();
            Ok(())
        }
        fn cleanup(&self) -> Task<'_, Result<HostReadback>> {
            Box::pin(async move {
                self.cleaned.fetch_add(1, Ordering::SeqCst);
                let sender = self.events.lock().unwrap().take();
                if let Some(sender) = sender {
                    let _sent = sender.send(GuestEvent::End(FactsState::Missing)).await;
                }
                Ok(HostReadback {
                    vmm_gone: true,
                    cgroup_removed: true,
                    jail_removed: true,
                    namespace_removed: true,
                    uid_claim_released: true,
                    uid_processes_gone: true,
                    tasks_drained: true,
                    transient_files_removed: true,
                })
            })
        }
    }
    struct TestFactory {
        machines: StdMutex<Vec<Arc<TestMachine>>>,
        wait: bool,
    }
    impl Factory for TestFactory {
        fn machine(
            &self,
            _: &Handle,
            _: Arc<Recipe>,
            events: mpsc::Sender<GuestEvent>,
        ) -> Result<Arc<dyn Machine>> {
            let machine = Arc::new(TestMachine {
                started: AtomicUsize::new(0),
                cleaned: AtomicUsize::new(0),
                cancelled: AtomicBool::new(false),
                wake: Notify::new(),
                wait: self.wait,
                events: StdMutex::new(Some(events)),
            });
            self.machines.lock().unwrap().push(machine.clone());
            Ok(machine)
        }
    }
    /// A warm clone: the test machine plus the wall clock its `RestoreBind` carried.
    struct WarmMachine(Arc<TestMachine>, i64);
    impl Machine for WarmMachine {
        fn start(&self) -> Task<'_, Result<openswarm_sandbox::firecracker::StartupReadback>> {
            self.0.start()
        }
        fn interrupt(&self) -> Result<()> {
            self.0.interrupt()
        }
        fn cleanup(&self) -> Task<'_, Result<HostReadback>> {
            self.0.cleanup()
        }
        fn bind_realtime_s(&self) -> Option<i64> {
            Some(self.1)
        }
    }
    struct WarmFactory(TestFactory);
    impl Factory for WarmFactory {
        fn machine(
            &self,
            h: &Handle,
            r: Arc<Recipe>,
            e: mpsc::Sender<GuestEvent>,
        ) -> Result<Arc<dyn Machine>> {
            self.0.machine(h, r, e)
        }
        fn warm_machine(
            &self,
            h: &Handle,
            r: Arc<Recipe>,
            e: mpsc::Sender<GuestEvent>,
            _: &crate::templates::TemplateEntry,
        ) -> Result<Arc<dyn Machine>> {
            self.0.machine(h, r, e)?;
            let inner = self.0.machines.lock().unwrap().last().unwrap().clone();
            Ok(Arc::new(WarmMachine(inner, 1_000)))
        }
    }

    fn templated(config: &Config) -> Config {
        let mut config = config.clone();
        let digest = crate::templates::recipe_limits_digest(
            &serde_json::to_value(&config.recipes[0]).unwrap(),
        )
        .unwrap();
        let d = |c: char| c.to_string().repeat(64);
        config.templates = Some(crate::templates::TemplatesConfig {
            templates: vec![crate::templates::TemplateEntry {
                recipe_limits_digest: digest,
                image_digest: d('1'),
                kernel_digest: d('2'),
                vmm_digest: d('3'),
                jailer_digest: d('4'),
            }],
            pool: Default::default(),
            recover: Default::default(),
        });
        config
    }

    pub(crate) fn startup_fixture() -> openswarm_sandbox::firecracker::StartupReadback {
        use openswarm_admission::{
            CgroupReadback, KernelTask, Seccomp, StartReadback, VmmReadback,
        };
        use openswarm_sandbox::firecracker::{StartupReadback, ThreadReadback};
        StartupReadback {
            protocol: "openswarm.lifecycle.startup.v1".into(),
            admitted: StartReadback {
                cgroup: CgroupReadback {
                    controllers: Some(["cpu".into(), "memory".into(), "pids".into()].into()),
                    path: Some("0::/firecracker/fixture".into()),
                    cpu_max: Some("50000 100000".into()),
                    memory_max: Some("268435456".into()),
                    memory_swap_max: Some("0".into()),
                    memory_oom_group: Some("1".into()),
                    pids_max: Some("64".into()),
                    procs: Some(vec![10, 11]),
                },
                vmm: VmmReadback {
                    pid: 10,
                    vcpu_count: Some(1),
                    mem_size_mib: Some(128),
                    smt: Some(false),
                    nofile: Some(256),
                    seccomp: Some(Seccomp::Filter),
                },
                pit: Some(openswarm_admission::PitReadback {
                    pid: 11,
                    start_time: 100,
                    cgroup: Some("0::/firecracker/fixture".into()),
                }),
            },
            jailed_uid: 2_000_001,
            threads: [10, 12]
                .into_iter()
                .map(|tid| ThreadReadback {
                    tid,
                    uids: [2_000_001; 4],
                    gids: [2_000_001; 4],
                    effective_capabilities: 0,
                    seccomp: 2,
                    seccomp_filters: 1,
                })
                .collect(),
            root_device: 1,
            root_inode: 2,
            network_namespace_device: 3,
            network_namespace_inode: 4,
            mount_namespace_inode: 5,
            pit: KernelTask {
                pid: 11,
                start_time: 100,
                name: "kvm-pit/10".into(),
                cgroup: "0::/firecracker/fixture".into(),
                kernel_thread: true,
            },
            placement_pin_closed: true,
            no_network_device: true,
            readonly_root_bytes: 1024,
            console_cap_bytes: 1 << 20,
        }
    }

    pub(crate) fn config() -> Arc<Config> {
        let artifact = Artifact {
            file: "pin".into(),
            sha256: RecipeDigest::from_bytes([1; 32]),
            max_bytes: 1024,
        };
        Arc::new(Config {
            protocol: "openswarm.lifecycle.config.v1".into(),
            run: "fixture".into(),
            coordinator_uid: crate::fs::root_uid(),
            endpoint_gid: 31002,
            service_uids: vec![31001],
            witness_uid: 31001,
            witness_gid: 31001,
            socket_dir: "/root/fixture/socket".into(),
            state_dir: "/root/fixture/state".into(),
            evidence_dir: "/root/fixture/evidence".into(),
            public: None,
            artifact_dir: "/root/fixture/artifact".into(),
            world_dir: None,
            jail_base: "/root/fixture/jail".into(),
            firecracker: artifact.clone(),
            jailer: artifact.clone(),
            kernel: artifact.clone(),
            ip: artifact.clone(),
            admission: None,
            limits: Limits {
                guests: 2,
                concurrent_starts: 1,
                requests: 4,
                facts_per_guest: 8,
                fact_bytes_per_guest: 4096,
                fact_bytes_total: 8192,
            },
            templates: None,
            faults: None,
            recipes: vec![Recipe {
                participant: "agent".into(),
                role: Role::Agent,
                cpus: 1,
                memory_mib: 128,
                settings: BTreeMap::new(),
                rootfs: artifact,
                bundle: None,
                upstream_port: openswarm_proto::VSOCK_EDGE_PORT,
                single_connection: false,
                launches_digest: RecipeDigest::from_bytes([2; 32]),
                upstream: SocketSlot { path: "/root/fixture/edge.sock".into(), uid: 31001 },
            }],
        })
    }
    fn fixture(wait: bool) -> (Arc<Service>, Arc<TestFactory>, Arc<MemoryStore>, RecipeDigest) {
        let config = config();
        let recipe = config.public(&config.recipes[0]).unwrap().recipe;
        let factory = Arc::new(TestFactory { machines: StdMutex::new(Vec::new()), wait });
        let store = Arc::new(MemoryStore::default());
        (Service::new(config, factory.clone(), store.clone()).unwrap(), factory, store, recipe)
    }
    async fn until(mut condition: impl FnMut() -> bool) {
        tokio::time::timeout(Duration::from_secs(3), async {
            while !condition() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn startup_publication_rechecks_stop_under_the_status_lock() {
        let (service, factory, store, recipe) = fixture(true);
        let (entry, _) =
            service.register(recipe, RequestId::from_bytes([42; 16]), false).await.unwrap();
        until(|| factory.machines.lock().unwrap()[0].started.load(Ordering::SeqCst) == 1).await;
        let mut held = entry.status.lock().await;
        let caller = service.clone();
        let owned = entry.clone();
        let publication =
            tokio::spawn(async move { caller.publish_startup(&owned, startup_fixture()).await });
        tokio::task::yield_now().await;
        // STOP wins after the publisher has been dispatched, before it can take the lock.
        entry.cancelled.store(true, Ordering::Release);
        held.state = State::Stopping;
        drop(held);
        assert!(publication.await.unwrap().is_err());
        assert!(!store.history.lock().unwrap().iter().any(|s| s.state == State::Running));
        let status = service.stop(&entry).await.unwrap();
        assert!(status.readback.unwrap().complete());
    }

    #[tokio::test]
    async fn first_stop_before_survivors_preserves_failed_facts_and_complete_host_cleanup() {
        let (service, factory, _, recipe) = fixture(false);
        let (entry, _) =
            service.register(recipe, RequestId::from_bytes([43; 16]), false).await.unwrap();
        until(|| factory.machines.lock().unwrap()[0].started.load(Ordering::SeqCst) == 1).await;
        let status = service.stop(&entry).await.unwrap();
        assert_eq!(status.state, State::Stopped);
        assert!(status.readback.unwrap().complete());
        assert_eq!(status.facts, FactsState::Missing);
        assert_eq!(status.failure, Some(Failure::EvidenceIncomplete));
    }

    #[tokio::test]
    async fn host_fault_after_survivors_is_retained_and_cannot_be_cleared_by_stop() {
        let mut config = (*config()).clone();
        config.recipes[0] = crate::config::tests::world_recipe();
        let config = Arc::new(config);
        let recipe = config.public(&config.recipes[0]).unwrap().recipe;
        let factory = Arc::new(TestFactory { machines: StdMutex::new(Vec::new()), wait: false });
        let store = Arc::new(MemoryStore::default());
        let service = Service::new(config.clone(), factory.clone(), store.clone()).unwrap();
        let (entry, _) =
            service.register(recipe, RequestId::from_bytes([61; 16]), false).await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while entry.status.lock().await.state != State::Running {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let machine = factory.machines.lock().unwrap()[0].clone();
        let sender = machine.events.lock().unwrap().as_ref().unwrap().clone();
        for fact in [
            RootFact::Facts { v: 2 },
            RootFact::Launches { digest: config.recipes[0].launches_digest.as_str().into() },
            RootFact::World {
                bundle_sha256: String::new(),
                python: "a".repeat(64),
                sdk_sha256: "b".repeat(64),
            },
            RootFact::Ready {},
            RootFact::Survivors { n: 0 },
        ] {
            sender.send(GuestEvent::Fact(fact)).await.unwrap();
        }
        sender.send(GuestEvent::End(FactsState::Complete)).await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while entry.status.lock().await.facts != FactsState::Complete {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        sender.send(GuestEvent::HostFault).await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while entry.status.lock().await.facts != FactsState::Failed {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(machine.cancelled.load(Ordering::Acquire));
        assert!(entry
            .facts
            .lock()
            .await
            .iter()
            .any(|fact| matches!(fact, RootFact::Log { line } if line == HOST_RELAY_FAULT)));
        drop(sender);
        let stopped = service.stop(&entry).await.unwrap();
        assert_eq!(stopped.state, State::Stopped);
        assert_eq!(stopped.facts, FactsState::Failed);
        assert_eq!(stopped.failure, Some(Failure::EvidenceIncomplete));
        assert!(stopped.readback.unwrap().complete());
        assert!(store.history.lock().unwrap().iter().any(|s| s.state == State::Failed));
    }

    #[tokio::test]
    async fn missing_or_mismatched_world_identity_cancels_before_acceptance() {
        for field in 0..4 {
            let mut config = (*config()).clone();
            config.recipes[0] = crate::config::tests::world_recipe();
            let digest = config.recipes[0].launches_digest.as_str().to_owned();
            let recipe = config.public(&config.recipes[0]).unwrap().recipe;
            let factory =
                Arc::new(TestFactory { machines: StdMutex::new(Vec::new()), wait: false });
            let service =
                Service::new(Arc::new(config), factory.clone(), Arc::new(MemoryStore::default()))
                    .unwrap();
            let (entry, _) = service
                .register(recipe, RequestId::from_bytes([71 + field; 16]), false)
                .await
                .unwrap();
            until(|| factory.machines.lock().unwrap()[0].started.load(Ordering::Acquire) == 1)
                .await;
            let machine = factory.machines.lock().unwrap()[0].clone();
            let sender = machine.events.lock().unwrap().as_ref().unwrap().clone();
            let world = RootFact::World {
                bundle_sha256: if field == 0 { "c".repeat(64) } else { String::new() },
                python: if field == 1 { "c".repeat(64) } else { "a".repeat(64) },
                sdk_sha256: if field == 2 { "c".repeat(64) } else { "b".repeat(64) },
            };
            for fact in [
                RootFact::Facts { v: 2 },
                RootFact::Launches { digest },
                if field == 3 { RootFact::Ready {} } else { world },
            ] {
                let _sent = sender.send(GuestEvent::Fact(fact)).await;
            }
            until(|| machine.cancelled.load(Ordering::Acquire)).await;
            drop(sender);
            let status = service.stop(&entry).await.unwrap();
            assert_eq!(status.failure, Some(Failure::EvidenceIncomplete));
            assert_eq!(status.facts, FactsState::Failed);
            assert!(status.readback.unwrap().complete());
        }
    }

    #[tokio::test]
    async fn ownership_is_durable_before_dispatch_and_failed_storage_closes_admission() {
        let (service, factory, store, recipe) = fixture(false);
        store.fail_at.store(1, Ordering::SeqCst);
        assert!(matches!(
            service.register(recipe.clone(), RequestId::from_bytes([1; 16]), false).await,
            Err(Failure::StorageFailed)
        ));
        assert_eq!(factory.machines.lock().unwrap()[0].started.load(Ordering::SeqCst), 0);
        assert!(matches!(
            service.register(recipe, RequestId::from_bytes([2; 16]), false).await,
            Err(Failure::UnknownOutcome)
        ));
    }

    #[tokio::test]
    async fn request_retry_is_query_only_and_recipe_cannot_change() {
        let (service, factory, _, recipe) = fixture(false);
        let request = RequestId::from_bytes([1; 16]);
        let (first, original) =
            service.register(recipe.clone(), request.clone(), false).await.unwrap();
        assert!(original);
        let (second, original) = service.register(recipe, request.clone(), false).await.unwrap();
        assert!(!original);
        assert!(Arc::ptr_eq(&first, &second));
        assert!(matches!(
            service.register(RecipeDigest::from_bytes([8; 32]), request, false).await,
            Err(Failure::Refused)
        ));
        until(|| factory.machines.lock().unwrap()[0].started.load(Ordering::SeqCst) == 1).await;
        let stopped = service.stop(&first).await.unwrap();
        assert_eq!(stopped.state, State::Stopped);
        assert_eq!(stopped.facts, FactsState::Missing);
        assert!(stopped.readback.unwrap().complete());
        assert!(service.stop(&first).await.unwrap().readback.unwrap().complete());
    }

    #[tokio::test]
    async fn disconnecting_original_start_cancels_and_drains_without_start_retry() {
        let (service, factory, _, recipe) = fixture(true);
        let (mut client, server) = UnixStream::pair().unwrap();
        let task = tokio::spawn(service.clone().connection(server, false));
        frame::write_request(
            &mut client,
            &Request {
                protocol: Version::V1,
                command: Command::Start {
                    recipe,
                    request_id: RequestId::from_bytes([5; 16]),
                    warm: false,
                },
            },
        )
        .await
        .unwrap();
        until(|| {
            factory
                .machines
                .lock()
                .unwrap()
                .first()
                .is_some_and(|m| m.started.load(Ordering::SeqCst) == 1)
        })
        .await;
        drop(client);
        tokio::time::timeout(Duration::from_secs(3), task).await.unwrap().unwrap();
        let machines = factory.machines.lock().unwrap();
        assert_eq!(machines.len(), 1);
        assert!(machines[0].cancelled.load(Ordering::SeqCst));
        assert!(machines[0].cleaned.load(Ordering::SeqCst) >= 1);
    }

    #[tokio::test]
    async fn emergency_stop_progresses_during_silent_normal_connection_flood() {
        let (service, _, _, recipe) = fixture(true);
        let request_id = RequestId::from_bytes([6; 16]);
        let (_entry, _) = service.register(recipe, request_id.clone(), false).await.unwrap();
        let dir = std::env::temp_dir().join(format!(
            "lifecycle-flood-{}-{}",
            std::process::id(),
            hex::encode(rand::random::<[u8; 4]>())
        ));
        std::fs::create_dir(&dir).unwrap();
        let normal = UnixListener::bind(dir.join("normal")).unwrap();
        let emergency = UnixListener::bind(dir.join("emergency")).unwrap();
        let (exit, done) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(serve(service, normal, emergency, async {
            let _ = done.await;
        }));
        let mut silent = Vec::new();
        for _ in 0..64 {
            silent.push(UnixStream::connect(dir.join("normal")).await.unwrap());
        }
        let mut stop = UnixStream::connect(dir.join("emergency")).await.unwrap();
        frame::write_request(
            &mut stop,
            &Request {
                protocol: Version::V1,
                command: Command::Stop { target: Selector::Request { request_id } },
            },
        )
        .await
        .unwrap();
        let reply = tokio::time::timeout(Duration::from_secs(1), frame::read_response(&mut stop))
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(reply.reply, Reply::Stopped { .. }));
        exit.send(()).unwrap();
        server.await.unwrap().unwrap();
        drop(silent);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn emergency_stop_progresses_while_optional_sampler_is_blocked() {
        let report = crate::sampling::tests::with_blocked_task(|control, entered| {
            let mut guard = control.guard();
            guard.activate("fixture");
            entered.recv_timeout(Duration::from_secs(2)).unwrap();
            let runtime =
                tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            runtime.block_on(async {
                let (service, _, _, recipe) = fixture(true);
                let request_id = RequestId::from_bytes([21; 16]);
                service.register(recipe, request_id.clone(), false).await.unwrap();
                let (mut client, server) = UnixStream::pair().unwrap();
                // Both futures remain owned here. Timeout drops them, then shutdown still
                // drains the fake lifecycle before any assertion can unwind the test.
                let request = async {
                    frame::write_request(
                        &mut client,
                        &Request {
                            protocol: Version::V1,
                            command: Command::Stop { target: Selector::Request { request_id } },
                        },
                    )
                    .await?;
                    frame::read_response(&mut client).await
                };
                let result = tokio::time::timeout(Duration::from_secs(2), async {
                    tokio::join!(service.clone().connection(server, true), request).1
                })
                .await;
                let shutdown = service.shutdown().await;
                assert!(matches!(result.unwrap().unwrap().reply, Reply::Stopped { .. }));
                shutdown.unwrap();
            });
            guard.finished(true);
        });
        assert_eq!(report.end, crate::sampling::End::DaemonReturned);
        assert_eq!(report.attempts, 1);
    }

    #[tokio::test]
    async fn unauthorized_peer_is_closed_before_reading_any_frame() {
        let mut config = (*config()).clone();
        config.coordinator_uid = config.coordinator_uid.wrapping_add(10000);
        let factory = Arc::new(TestFactory { machines: StdMutex::new(Vec::new()), wait: false });
        let service =
            Service::new(Arc::new(config), factory.clone(), Arc::new(MemoryStore::default()))
                .unwrap();
        for emergency in [false, true] {
            let (mut client, server) = UnixStream::pair().unwrap();
            service.clone().connection(server, emergency).await;
            use tokio::io::AsyncReadExt;
            let mut b = [0];
            assert_eq!(client.read(&mut b).await.unwrap(), 0);
        }
        assert!(factory.machines.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn coordinator_peer_is_authorized_by_uid_not_endpoint_group() {
        let mut config = (*config()).clone();
        config.endpoint_gid = config.coordinator_uid.wrapping_add(20000);
        assert_ne!(config.endpoint_gid, config.coordinator_uid);
        let factory = Arc::new(TestFactory { machines: StdMutex::new(Vec::new()), wait: false });
        let service =
            Service::new(Arc::new(config), factory, Arc::new(MemoryStore::default())).unwrap();
        for emergency in [false, true] {
            let (mut client, server) = UnixStream::pair().unwrap();
            let task = tokio::spawn(service.clone().connection(server, emergency));
            frame::write_request(
                &mut client,
                &Request {
                    protocol: Version::V1,
                    command: Command::Stop {
                        target: Selector::Request { request_id: RequestId::from_bytes([9; 16]) },
                    },
                },
            )
            .await
            .unwrap();
            tokio::time::timeout(Duration::from_secs(3), frame::read_response(&mut client))
                .await
                .unwrap()
                .unwrap();
            task.await.unwrap();
        }
    }

    #[tokio::test]
    async fn unresolved_retained_publication_denies_new_start_without_override() {
        let config = config();
        let recipe = config.public(&config.recipes[0]).unwrap().recipe;
        let store = Arc::new(MemoryStore::default());
        store.blocked.store(true, Ordering::SeqCst);
        let service = Service::new(
            config,
            Arc::new(TestFactory { machines: StdMutex::new(Vec::new()), wait: false }),
            store,
        )
        .unwrap();
        assert!(matches!(
            service.register(recipe, RequestId::from_bytes([7; 16]), false).await,
            Err(Failure::UnknownOutcome)
        ));
    }
    #[tokio::test]
    async fn unrelated_publication_stall_cannot_block_emergency_kill_lookup() {
        struct BlockingStore {
            writes: AtomicUsize,
            entered: AtomicBool,
            released: StdMutex<bool>,
            wake: std::sync::Condvar,
        }
        impl Store for BlockingStore {
            fn append(
                &self,
                _: &Status,
                _: Option<RootFact>,
                _: Option<openswarm_sandbox::firecracker::StartupReadback>,
            ) -> Result<()> {
                if self.writes.fetch_add(1, Ordering::SeqCst) == 3 {
                    self.entered.store(true, Ordering::SeqCst);
                    let mut released = self.released.lock().unwrap();
                    while !*released {
                        released = self.wake.wait(released).unwrap();
                    }
                }
                Ok(())
            }
            fn recovered(&self) -> Vec<Status> {
                Vec::new()
            }
            fn blocked(&self) -> bool {
                false
            }
            fn facts(&self) -> BTreeMap<Handle, Vec<RootFact>> {
                BTreeMap::new()
            }
        }
        let mut config = (*config()).clone();
        let mut second = config.recipes[0].clone();
        second.participant = "second".into();
        config.recipes.push(second);
        let first_id = config.public(&config.recipes[0]).unwrap().recipe;
        let second_id = config.public(&config.recipes[1]).unwrap().recipe;
        let factory = Arc::new(TestFactory { machines: StdMutex::new(Vec::new()), wait: false });
        let store = Arc::new(BlockingStore {
            writes: AtomicUsize::new(0),
            entered: AtomicBool::new(false),
            released: StdMutex::new(false),
            wake: std::sync::Condvar::new(),
        });
        let service = Service::new(Arc::new(config), factory.clone(), store.clone()).unwrap();
        let (first, _) =
            service.register(first_id, RequestId::from_bytes([1; 16]), false).await.unwrap();
        until(|| store.writes.load(Ordering::SeqCst) >= 3).await;
        let other = service.clone();
        let registration = tokio::spawn(async move {
            other.register(second_id, RequestId::from_bytes([2; 16]), false).await
        });
        until(|| store.entered.load(Ordering::SeqCst)).await;
        let other = service.clone();
        let stop = tokio::spawn(async move {
            let entry = other
                .entry(&Selector::Request { request_id: RequestId::from_bytes([1; 16]) })
                .await
                .unwrap();
            other.stop(&entry).await
        });
        let cancelled = tokio::time::timeout(Duration::from_millis(250), async {
            loop {
                if factory.machines.lock().unwrap()[0].cancelled.load(Ordering::SeqCst) {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await;
        *store.released.lock().unwrap() = true;
        store.wake.notify_all();
        assert!(cancelled.is_ok(), "emergency kill waited on another VM's durable publication");
        stop.await.unwrap().unwrap();
        let (second, _) = registration.await.unwrap().unwrap();
        service.stop(&second).await.unwrap();
        assert_eq!(first.status.lock().await.state, State::Stopped);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[ignore = "Linux root only, dedicated worker; native distinct-UID peers"]
    async fn native_distinct_uid_acl_each_verb() {
        assert_eq!(crate::fs::root_uid(), 0);
        let root = std::env::var_os("OPENSWARM_NATIVE_TEST_ROOT").expect("dedicated root");
        let root = crate::fs::Directory::root(std::path::Path::new(&root)).unwrap();
        let dir = root
            .child(&format!("acl-{}", hex::encode(rand::random::<[u8; 4]>())), 0o755, 0)
            .unwrap();
        let mut config = (*config()).clone();
        config.coordinator_uid = 31000;
        let recipe = config.public(&config.recipes[0]).unwrap().recipe;
        let factory = Arc::new(TestFactory { machines: StdMutex::new(Vec::new()), wait: false });
        let service =
            Service::new(Arc::new(config), factory.clone(), Arc::new(MemoryStore::default()))
                .unwrap();
        let normal_path = dir.path().join("n");
        let emergency_path = dir.path().join("s");
        let normal = UnixListener::bind(&normal_path).unwrap();
        let emergency = UnixListener::bind(&emergency_path).unwrap();
        use std::os::unix::fs::PermissionsExt;
        for path in [&normal_path, &emergency_path] {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o666)).unwrap();
        }
        let (exit, done) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(serve(service, normal, emergency, async {
            let _ = done.await;
        }));
        for uid in [31000u32, 31001, 31002, 31003, 2_000_123] {
            let output = tokio::process::Command::new("/usr/bin/setpriv")
                .args(["--reuid", &uid.to_string(), "--regid", &uid.to_string(), "--clear-groups"])
                .arg(std::env::current_exe().unwrap())
                .args(["--ignored", "--exact", "server::tests::native_peer_child", "--nocapture"])
                .env_clear()
                .env("LIFECYCLE_ACL_SOCKET", &normal_path)
                .env("LIFECYCLE_STOP_SOCKET", &emergency_path)
                .env("LIFECYCLE_RECIPE", recipe.as_str())
                .env("LIFECYCLE_EXPECT_AUTH", if uid == 31000 { "yes" } else { "no" })
                .output()
                .await
                .unwrap();
            assert!(
                output.status.success(),
                "uid {uid}: {} {}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
        assert_eq!(factory.machines.lock().unwrap().len(), 1);
        assert!(factory.machines.lock().unwrap()[0].cleaned.load(Ordering::SeqCst) > 0);
        exit.send(()).unwrap();
        server.await.unwrap().unwrap();
        std::fs::remove_dir_all(dir.path()).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[ignore = "subprocess of native_distinct_uid_acl_each_verb"]
    async fn native_peer_child() {
        let socket = std::env::var("LIFECYCLE_ACL_SOCKET")
            .expect("native peer child requires parent fixture");
        let recipe: RecipeDigest =
            serde_json::from_str(&format!("\"{}\"", std::env::var("LIFECYCLE_RECIPE").unwrap()))
                .unwrap();
        let authorized = std::env::var("LIFECYCLE_EXPECT_AUTH").unwrap() == "yes";
        let handle = Handle::from_bytes([3; 16]);
        let request_id = RequestId::from_bytes([4; 16]);
        if authorized {
            async fn call(socket: &str, command: Command) -> Reply {
                let mut stream = UnixStream::connect(socket).await.unwrap();
                assert_eq!(stream.peer_cred().unwrap().uid(), 0);
                frame::write_request(&mut stream, &Request { protocol: Version::V1, command })
                    .await
                    .unwrap();
                frame::read_response(&mut stream).await.unwrap().reply
            }
            assert!(matches!(
                call(&socket, Command::Describe { recipe: recipe.clone() }).await,
                Reply::Described { .. }
            ));
            let Reply::Started { status } = call(
                &socket,
                Command::Start { recipe, request_id: request_id.clone(), warm: false },
            )
            .await
            else {
                panic!("authorized START denied");
            };
            let target = Selector::Handle { handle: status.handle.clone() };
            assert!(matches!(
                call(&socket, Command::Status { target: target.clone() }).await,
                Reply::Status { .. }
            ));
            assert!(matches!(
                call(&socket, Command::Status { target: Selector::Request { request_id } }).await,
                Reply::Status { .. }
            ));
            assert!(matches!(
                call(&socket, Command::Facts { handle: status.handle, cursor: 0 }).await,
                Reply::Facts { .. }
            ));
            assert!(matches!(
                call(
                    &std::env::var("LIFECYCLE_STOP_SOCKET").unwrap(),
                    Command::Stop { target: target.clone() }
                )
                .await,
                Reply::Stopped { .. }
            ));
            assert!(matches!(call(&socket, Command::Stop { target }).await, Reply::Stopped { .. }));
            return;
        }
        let commands = vec![
            Command::Describe { recipe: recipe.clone() },
            Command::Start { recipe, request_id: request_id.clone(), warm: false },
            Command::Status { target: Selector::Handle { handle: handle.clone() } },
            Command::Status { target: Selector::Request { request_id } },
            Command::Facts { handle: handle.clone(), cursor: 0 },
            Command::Stop { target: Selector::Handle { handle } },
        ];
        for command in commands {
            if authorized && !matches!(command, Command::Describe { .. }) {
                continue;
            }
            for path in [&socket, &std::env::var("LIFECYCLE_STOP_SOCKET").unwrap()] {
                if authorized && path != &socket {
                    continue;
                }
                let mut stream = UnixStream::connect(path).await.unwrap();
                assert_eq!(stream.peer_cred().unwrap().uid(), 0);
                let sent = frame::write_request(
                    &mut stream,
                    &Request { protocol: Version::V1, command: command.clone() },
                )
                .await;
                if authorized {
                    sent.unwrap();
                    assert!(matches!(
                        frame::read_response(&mut stream).await.unwrap().reply,
                        Reply::Described { .. }
                    ));
                } else {
                    if sent.is_ok() {
                        assert!(frame::read_response(&mut stream).await.is_err());
                    }
                }
            }
        }
    }

    /// Drive one handle through `facts` and return its final facts state and cancellation.
    async fn drive(
        config: Arc<Config>,
        warm: bool,
        facts: Vec<RootFact>,
    ) -> (FactsState, bool, Vec<RootFact>) {
        let factory =
            Arc::new(WarmFactory(TestFactory { machines: StdMutex::new(Vec::new()), wait: false }));
        let store = Arc::new(MemoryStore::default());
        let service = Service::new(config.clone(), factory.clone(), store).unwrap();
        let recipe = config.public(&config.recipes[0]).unwrap().recipe;
        let (entry, _) =
            service.register(recipe, RequestId::from_bytes([90; 16]), warm).await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while entry.status.lock().await.state != State::Running {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let machine = factory.0.machines.lock().unwrap()[0].clone();
        let sender = machine.events.lock().unwrap().as_ref().unwrap().clone();
        for fact in facts {
            let _ = sender.send(GuestEvent::Fact(fact)).await;
        }
        let _ = sender.send(GuestEvent::End(FactsState::Complete)).await;
        tokio::time::timeout(Duration::from_secs(2), async {
            while matches!(
                entry.status.lock().await.facts,
                FactsState::Pending | FactsState::Streaming
            ) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let state = entry.status.lock().await.facts;
        let kept = entry.facts.lock().await.clone();
        (state, machine.cancelled.load(Ordering::Acquire), kept)
    }

    fn bound(sample: char, realtime_s: i64) -> RootFact {
        RootFact::Bound {
            boot_id: "0123abcd-0000-4000-8000-0123456789ab".into(),
            random_sample: sample.to_string().repeat(64),
            realtime_s,
        }
    }

    #[tokio::test]
    async fn cold_handle_snapshot_fact_is_fatal_in_the_collector() {
        let config = config();
        let launches = config.recipes[0].launches_digest.as_str().to_string();
        for bad in [
            RootFact::Restored { generation: 1 },
            bound('a', 1_000),
            RootFact::Sealed {
                cohort_empty: true,
                no_workload_started: true,
                vmgenid_bound: true,
                vmfork_notifications: 0,
                facts_reset: true,
            },
        ] {
            let facts = vec![
                RootFact::Facts { v: 2 },
                RootFact::Launches { digest: launches.clone() },
                bad.clone(),
                RootFact::Ready {},
            ];
            let (state, cancelled, kept) = drive(config.clone(), false, facts).await;
            assert_eq!(state, FactsState::Failed, "{bad:?}");
            assert!(cancelled);
            assert!(!kept.contains(&bad), "never stored");
        }
    }

    #[tokio::test]
    async fn warm_handle_needs_restored_then_bound_before_launches_and_ready() {
        let config = Arc::new(templated(&config()));
        let launches =
            RootFact::Launches { digest: config.recipes[0].launches_digest.as_str().into() };
        let good = vec![
            RootFact::Facts { v: 2 },
            RootFact::Restored { generation: 1 },
            bound('a', 1_000),
            launches.clone(),
            RootFact::Ready {},
            RootFact::Survivors { n: 0 },
        ];
        let (state, cancelled, kept) = drive(config.clone(), true, good).await;
        assert_eq!(state, FactsState::Complete);
        assert!(!cancelled);
        assert_eq!(kept.len(), 6);
        for (why, facts) in [
            ("launches before restore", vec![RootFact::Facts { v: 2 }, launches.clone()]),
            ("bound before restored", vec![RootFact::Facts { v: 2 }, bound('b', 1_000)]),
            ("generation 0", vec![RootFact::Facts { v: 2 }, RootFact::Restored { generation: 0 }]),
            (
                "clock off by 2 s",
                vec![
                    RootFact::Facts { v: 2 },
                    RootFact::Restored { generation: 1 },
                    bound('c', 1_002),
                ],
            ),
            (
                "ready without bound",
                vec![
                    RootFact::Facts { v: 2 },
                    RootFact::Restored { generation: 1 },
                    RootFact::Ready {},
                ],
            ),
            (
                "second restored",
                vec![
                    RootFact::Facts { v: 2 },
                    RootFact::Restored { generation: 1 },
                    bound('d', 1_000),
                    launches.clone(),
                    RootFact::Restored { generation: 2 },
                ],
            ),
        ] {
            let (state, cancelled, _) = drive(config.clone(), true, facts).await;
            assert_eq!(state, FactsState::Failed, "{why}");
            assert!(cancelled, "{why}");
        }
    }

    #[tokio::test]
    async fn boot_samples_are_unique_across_clones() {
        let config = Arc::new(templated(&config()));
        let factory =
            Arc::new(WarmFactory(TestFactory { machines: StdMutex::new(Vec::new()), wait: false }));
        let service = Service::new(config, factory, Arc::new(MemoryStore::default())).unwrap();
        let entry = |warm| Entry {
            observation_identity: Identity::new(&Handle::from_bytes([1; 16]), Role::Agent, warm),
            status: Mutex::new(Status {
                handle: Handle::from_bytes([1; 16]),
                request_id: RequestId::from_bytes([1; 16]),
                recipe: RecipeDigest::from_bytes([1; 32]),
                role: Role::Agent,
                state: State::Running,
                failure: None,
                facts: FactsState::Pending,
                readback: None,
                startup: None,
            }),
            published: AtomicBool::new(true),
            machine: Some(Arc::new(WarmMachine(
                Arc::new(TestMachine {
                    started: AtomicUsize::new(0),
                    cleaned: AtomicUsize::new(0),
                    cancelled: AtomicBool::new(false),
                    wake: Notify::new(),
                    wait: false,
                    events: StdMutex::new(None),
                }),
                1_000,
            ))),
            start: Mutex::new(None),
            collector: Mutex::new(None),
            stop_lock: Mutex::new(()),
            cancelled: AtomicBool::new(false),
            changed: Notify::new(),
            facts: Mutex::new(Vec::new()),
            fact_bytes: AtomicUsize::new(0),
            warm,
            registered_at: std::time::Instant::now(),
        };
        let (a, b) = (entry(true), entry(true));
        let check = |e: &Entry, f: &RootFact| {
            let (mut r, mut bd, mut s) = (true, false, false);
            service.snapshot_fact_ok(e, f, false, false, &mut r, &mut bd, &mut s)
        };
        assert!(check(&a, &bound('e', 1_000)));
        assert!(!check(&b, &bound('e', 1_000)), "a repeated sample refuses the second clone");
        assert!(!check(&b, &bound('f', 1_000)), "a repeated boot_id refuses");
        let other = RootFact::Bound {
            boot_id: "0123abcd-0000-4000-8000-0123456789ac".into(),
            random_sample: "f".repeat(64),
            realtime_s: 1_000,
        };
        assert!(check(&b, &other));
    }

    #[tokio::test]
    async fn warm_start_refuses_without_a_template_or_a_restore_path() {
        let plain = config();
        let factory = Arc::new(TestFactory { machines: StdMutex::new(Vec::new()), wait: false });
        let service =
            Service::new(plain.clone(), factory.clone(), Arc::new(MemoryStore::default())).unwrap();
        let recipe = plain.public(&plain.recipes[0]).unwrap().recipe;
        assert!(matches!(
            service.register(recipe.clone(), RequestId::from_bytes([91; 16]), true).await,
            Err(Failure::Refused)
        ));
        let listed = Arc::new(templated(&plain));
        let service =
            Service::new(listed.clone(), factory.clone(), Arc::new(MemoryStore::default()))
                .unwrap();
        assert!(
            matches!(
                service.register(recipe, RequestId::from_bytes([92; 16]), true).await,
                Err(Failure::Refused)
            ),
            "a factory without a restore path never falls back to cold"
        );
        assert!(factory.machines.lock().unwrap().is_empty());
    }

    fn own_roots() -> crate::ownership::Roots {
        let base = std::env::temp_dir().join(format!(
            "os-srv-own-{}-{}",
            std::process::id(),
            rand::random::<u32>()
        ));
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

    /// A warm factory whose clones run under durable ownership records.
    struct RecordedFactory(WarmFactory, crate::ownership::Roots);
    impl Factory for RecordedFactory {
        fn machine(
            &self,
            h: &Handle,
            r: Arc<Recipe>,
            e: mpsc::Sender<GuestEvent>,
        ) -> Result<Arc<dyn Machine>> {
            self.0.machine(h, r, e)
        }
        fn warm_machine(
            &self,
            h: &Handle,
            r: Arc<Recipe>,
            e: mpsc::Sender<GuestEvent>,
            t: &crate::templates::TemplateEntry,
        ) -> Result<Arc<dyn Machine>> {
            let inner = self.0.warm_machine(h, r, e, t)?;
            Ok(Arc::new(crate::ownership::Recorded {
                inner,
                roots: self.1.clone(),
                record: crate::ownership::OwnershipRecord {
                    version: crate::ownership::RECORD_VERSION.into(),
                    id: format!("os-{}", h.as_str()),
                    kind: crate::ownership::OwnedKind::Clone,
                    template_id: Some("t".into()),
                    dirs: Vec::new(),
                },
            }))
        }
    }

    async fn records(roots: &crate::ownership::Roots) -> usize {
        crate::ownership::list(roots).unwrap().0.len()
    }

    /// Interrupted restore before bind (start still running) and after bind before ready: STOP
    /// cleans the clone and clears its record; nothing is left for recover.
    #[tokio::test]
    async fn interrupted_restores_are_stopped_and_their_records_cleared() {
        let config = Arc::new(templated(&config()));
        for (phase, wait, facts) in [
            ("restore before bind", true, vec![]),
            (
                "after bind before ready",
                false,
                vec![
                    RootFact::Facts { v: 2 },
                    RootFact::Restored { generation: 1 },
                    bound('a', 1_000),
                ],
            ),
        ] {
            let roots = own_roots();
            let factory = Arc::new(RecordedFactory(
                WarmFactory(TestFactory { machines: StdMutex::new(Vec::new()), wait }),
                roots.clone(),
            ));
            let service =
                Service::new(config.clone(), factory.clone(), Arc::new(MemoryStore::default()))
                    .unwrap();
            let recipe = config.public(&config.recipes[0]).unwrap().recipe;
            let (entry, _) =
                service.register(recipe, RequestId::from_bytes([95; 16]), true).await.unwrap();
            tokio::time::timeout(Duration::from_secs(2), async {
                while records(&roots).await == 0 ||
                    factory
                        .0
                         .0
                        .machines
                        .lock()
                        .unwrap()
                        .first()
                        .is_none_or(|m| m.started.load(Ordering::SeqCst) == 0)
                {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            assert_eq!(records(&roots).await, 1, "{phase}: record durable before dispatch");
            if !facts.is_empty() {
                tokio::time::timeout(Duration::from_secs(2), async {
                    while entry.status.lock().await.state != State::Running {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .unwrap();
                let machine = factory.0 .0.machines.lock().unwrap()[0].clone();
                let sender = machine.events.lock().unwrap().as_ref().unwrap().clone();
                for f in facts {
                    sender.send(GuestEvent::Fact(f)).await.unwrap();
                }
            }
            let stopped = service.stop(&entry).await.unwrap();
            assert_eq!(stopped.state, State::Stopped, "{phase}");
            assert!(stopped.readback.as_ref().is_some_and(HostReadback::complete), "{phase}");
            assert_eq!(records(&roots).await, 0, "{phase}: record cleared after attested STOP");
            let _ = std::fs::remove_dir_all(roots.records.parent().unwrap());
        }
    }

    #[test]
    fn a_templated_recipe_needs_an_admission_plan_that_charges_warm_disk() {
        let config = templated(&config());
        let e = config.check_template_charges(&config.recipes[0]).unwrap_err().to_string();
        assert!(e.contains("admission plan"), "{e}");
    }
    mod startup_tests;
}
