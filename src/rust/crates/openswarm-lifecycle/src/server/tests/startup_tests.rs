// Handler-level diagnostics tests reuse the existing owned lifecycle fixtures.
use super::*;
use crate::startup::{Observation, Observations};
use openswarm_sandbox::startup::Cleanup;
use std::time::Instant;

fn observed(
    wait: bool,
    capacity: usize,
) -> (Arc<Service>, Arc<TestFactory>, Arc<MemoryStore>, Observations) {
    let factory = Arc::new(TestFactory { machines: StdMutex::new(Vec::new()), wait });
    let store = Arc::new(MemoryStore::default());
    let (observer, records) = Observer::channel(capacity).unwrap();
    let service =
        Service::new_observed(config(), factory.clone(), store.clone(), Some(observer)).unwrap();
    (service, factory, store, records)
}

async fn register(service: &Arc<Service>) -> Arc<Entry> {
    let recipe = service.config.public(&service.config.recipes[0]).unwrap().recipe;
    service.register(recipe, RequestId::from_bytes([180; 16]), false).await.unwrap().0
}

async fn joined_start(entry: &Entry) {
    if let Some(task) = entry.start.lock().await.take() {
        task.await.unwrap();
    }
}

fn one(records: &Observations, kind: Kind) -> Observation {
    let mut found = None;
    while let Ok(record) = records.try_recv() {
        if record.kind == kind {
            assert!(found.replace(record).is_none());
        }
    }
    found.expect("requested observation missing")
}

// Even a failed assertion joins/aborts every owned fixture task before propagating the panic.
async fn checked(service: Arc<Service>, body: impl Future<Output = ()> + Send + 'static) {
    let result = tokio::spawn(body).await;
    let _shutdown = service.shutdown().await;
    let entries: Vec<_> = service.entries.lock().await.handles.values().cloned().collect();
    for entry in entries {
        for slot in [&entry.start, &entry.collector] {
            if let Some(task) = slot.lock().await.take() {
                task.abort();
                let _joined = task.await;
            }
        }
    }
    if let Err(error) = result {
        if error.is_panic() {
            std::panic::resume_unwind(error.into_panic());
        }
        panic!("fixture task cancelled");
    }
}

async fn prefix(service: &Service, machine: &TestMachine) -> mpsc::Sender<GuestEvent> {
    let sender = machine.events.lock().unwrap().as_ref().unwrap().clone();
    sender.send(GuestEvent::Fact(RootFact::Facts { v: 2 })).await.unwrap();
    sender
        .send(GuestEvent::Fact(RootFact::Launches {
            digest: service.config.recipes[0].launches_digest.as_str().into(),
        }))
        .await
        .unwrap();
    sender
}

#[tokio::test]
async fn startup_success_retry_and_first_ready_are_separate() {
    let (service, factory, _, records) = observed(false, 8);
    let owned = service.clone();
    checked(service, async move {
        let entry = register(&owned).await;
        joined_start(&entry).await;
        let recipe = entry.status.lock().await.recipe.clone();
        let (same, new) =
            owned.register(recipe, RequestId::from_bytes([180; 16]), false).await.unwrap();
        assert!(!new);
        assert!(Arc::ptr_eq(&entry, &same));
        let start = one(&records, Kind::Start);
        assert_eq!(start.outcome, Outcome::Running);
        assert_eq!(hex::encode(start.identity.handle), entry.status.lock().await.handle.as_str());
        assert_eq!(start.provider.coverage, None); // Default Machine adapter is honest.
        assert_eq!(start.cleanup, Cleanup::NotEntered);
        let stages = [
            Stage::Ownership,
            Stage::PermitWait,
            Stage::Starting,
            Stage::MachineStart,
            Stage::Running,
            Stage::TimingWrite,
        ];
        let mut end = Duration::ZERO;
        for stage in stages {
            let interval = start.interval(stage).unwrap();
            assert!(interval.complete, "{stage:?}");
            assert!(interval.offset >= end);
            end = interval.offset + interval.elapsed;
        }
        assert!(start.end_offset >= end);
        let machine = factory.machines.lock().unwrap()[0].clone();
        let sender = prefix(&owned, &machine).await;
        sender.send(GuestEvent::Fact(RootFact::Ready {})).await.unwrap();
        sender.send(GuestEvent::Fact(RootFact::Ready {})).await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while entry.facts.lock().await.len() != 4 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let ready = one(&records, Kind::Ready);
        assert_eq!(ready.identity, start.identity);
        assert_eq!(ready.outcome, Outcome::ReadyRetained);
        assert!(ready.interval(Stage::ReadyRetention).unwrap().complete);
        assert!(ready.interval(Stage::Running).is_none());
        assert_eq!(records.counters(Kind::Start).offered, 1);
        assert_eq!(records.counters(Kind::Ready).offered, 1);
        drop(sender);
        assert!(owned.stop(&entry).await.unwrap().readback.unwrap().complete());
    })
    .await;
}

#[tokio::test]
async fn startup_queued_stop_has_no_machine_or_running_interval() {
    let (service, factory, _, records) = observed(false, 8);
    let owned = service.clone();
    checked(service, async move {
        let held = owned.starts.acquire().await.unwrap();
        let entry = register(&owned).await;
        tokio::task::yield_now().await;
        let stopped = owned.stop(&entry).await.unwrap();
        assert!(stopped.readback.unwrap().complete());
        drop(held);
        let record = one(&records, Kind::Start);
        assert_eq!(record.outcome, Outcome::InterruptedBeforeStart);
        assert!(record.cancellation_requested);
        assert!(!record.interval(Stage::PermitWait).unwrap().complete);
        assert!(record.interval(Stage::Starting).is_none());
        assert!(record.interval(Stage::MachineStart).is_none());
        assert_eq!(factory.machines.lock().unwrap()[0].started.load(Ordering::Acquire), 0);
    })
    .await;
}

#[tokio::test]
async fn startup_storage_failures_preserve_the_failed_boundary() {
    for (write, stage) in [(1, Stage::Ownership), (2, Stage::Starting), (3, Stage::Running)] {
        let (service, factory, store, records) = observed(false, 8);
        store.fail_at.store(write, Ordering::Release);
        let owned = service.clone();
        checked(service, async move {
            let recipe = owned.config.public(&owned.config.recipes[0]).unwrap().recipe;
            let result = owned.register(recipe, RequestId::from_bytes([180; 16]), false).await;
            if write == 1 {
                assert!(matches!(result, Err(Failure::StorageFailed)));
            } else {
                joined_start(&result.unwrap().0).await;
            }
            let record = one(&records, Kind::Start);
            assert_eq!(record.outcome, Outcome::Failed(stage));
            assert!(!record.interval(stage).unwrap().complete);
            if write == 3 {
                assert_eq!(record.cleanup, Cleanup::ReturnedComplete);
                assert_eq!(record.cleanup_retained, Some(true));
            } else {
                assert_eq!(factory.machines.lock().unwrap()[0].started.load(Ordering::Acquire), 0);
            }
        })
        .await;
    }
}

#[tokio::test]
async fn startup_aborted_start_is_partial_not_cleanup() {
    let (service, factory, _, records) = observed(true, 8);
    let owned = service.clone();
    checked(service, async move {
        let entry = register(&owned).await;
        until(|| factory.machines.lock().unwrap()[0].started.load(Ordering::Acquire) == 1).await;
        let task = entry.start.lock().await.take().unwrap();
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        let record = one(&records, Kind::Start);
        assert_eq!(record.outcome, Outcome::Abandoned);
        assert!(!record.interval(Stage::MachineStart).unwrap().complete);
        assert!(record.interval(Stage::Running).is_none());
        assert_eq!(record.cleanup, Cleanup::NotEntered);
        assert!(owned.stop(&entry).await.unwrap().readback.unwrap().complete());
    })
    .await;
}

#[tokio::test]
async fn startup_first_ready_rejection_and_storage_failure_are_visible() {
    for case in 0..5 {
        let factory = Arc::new(TestFactory { machines: StdMutex::new(Vec::new()), wait: false });
        let store = Arc::new(MemoryStore::default());
        let mut config = (*config()).clone();
        if case == 2 {
            config.recipes[0] = crate::config::tests::world_recipe();
        }
        if case == 3 {
            config.limits.facts_per_guest = 2;
        }
        let (observer, records) = Observer::channel(8).unwrap();
        let service =
            Service::new_observed(Arc::new(config), factory.clone(), store.clone(), Some(observer))
                .unwrap();
        let owned = service.clone();
        checked(service, async move {
            let entry = register(&owned).await;
            joined_start(&entry).await;
            let machine = factory.machines.lock().unwrap()[0].clone();
            let sender = machine.events.lock().unwrap().as_ref().unwrap().clone();
            if case != 0 {
                sender.send(GuestEvent::Fact(RootFact::Facts { v: 2 })).await.unwrap();
            }
            if case >= 2 {
                sender
                    .send(GuestEvent::Fact(RootFact::Launches {
                        digest: owned.config.recipes[0].launches_digest.as_str().into(),
                    }))
                    .await
                    .unwrap();
            }
            if case == 4 {
                tokio::time::timeout(Duration::from_secs(2), async {
                    while entry.facts.lock().await.len() != 2 {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .unwrap();
                store.fail_at.store(store.writes.load(Ordering::Acquire) + 1, Ordering::Release);
            }
            sender.send(GuestEvent::Fact(RootFact::Ready {})).await.unwrap();
            let accounting = owned.startup.as_ref().unwrap().accounting();
            until(|| accounting.counters(Kind::Ready).offered == 1).await;
            let record = one(&records, Kind::Ready);
            if case == 4 {
                assert_eq!(record.outcome, Outcome::Failed(Stage::ReadyRetention));
                assert!(!record.interval(Stage::ReadyRetention).unwrap().complete);
            } else {
                assert_eq!(record.outcome, Outcome::ReadyRejected);
                assert!(!record.interval(Stage::ReadyValidation).unwrap().complete);
                assert!(record.interval(Stage::ReadyRetention).is_none());
            }
            drop(sender);
        })
        .await;
    }
}

#[tokio::test]
async fn startup_full_or_disconnected_queue_keeps_start_and_ready_behavior() {
    for disconnected in [false, true] {
        let (service, factory, _, records) = observed(false, 1);
        let accounting = service.startup.as_ref().unwrap().accounting();
        let receiver = if disconnected {
            drop(records);
            None
        } else {
            Some(records)
        };
        let owned = service.clone();
        checked(service, async move {
            let entry = register(&owned).await;
            joined_start(&entry).await;
            let machine = factory.machines.lock().unwrap()[0].clone();
            let sender = prefix(&owned, &machine).await;
            for _ in 0..2 {
                sender.send(GuestEvent::Fact(RootFact::Ready {})).await.unwrap();
            }
            tokio::time::timeout(Duration::from_secs(2), async {
                while entry.facts.lock().await.len() != 4 {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            let start = accounting.counters(Kind::Start);
            let ready = accounting.counters(Kind::Ready);
            assert_eq!(start.offered, 1);
            assert_eq!(ready.offered, 1);
            assert_eq!(ready.full, u64::from(!disconnected));
            assert_eq!(ready.disconnected, u64::from(disconnected));
            assert_eq!(entry.status.lock().await.state, State::Running);
            drop(sender);
            assert!(owned.stop(&entry).await.unwrap().readback.unwrap().complete());
            drop(receiver);
        })
        .await;
    }
}

struct FaultMachine {
    inner: Arc<TestMachine>,
    cleanup: u8,
}
impl Machine for FaultMachine {
    fn start(&self) -> Task<'_, Result<openswarm_sandbox::firecracker::StartupReadback>> {
        Box::pin(async { bail!("first start fault, never an observation string") })
    }
    fn start_observed<'a>(
        &'a self,
        observed: Option<&'a mut Attempt>,
    ) -> Task<'a, Result<openswarm_sandbox::firecracker::StartupReadback>> {
        Box::pin(async move {
            if let Some(observed) = observed {
                let stage = [Stage::NativeSetup, Stage::NativeReadback, Stage::NativeFacts]
                    [self.cleanup as usize % 3];
                observed.begin(stage);
            }
            self.start().await
        })
    }
    fn interrupt(&self) -> Result<()> {
        self.inner.interrupt()
    }
    fn cleanup(&self) -> Task<'_, Result<HostReadback>> {
        Box::pin(async {
            let mut proof = self.inner.cleanup().await?;
            if self.cleanup == 4 && self.inner.cleaned.load(Ordering::Acquire) == 1 {
                panic!("cleanup panicked after the first start failure");
            }
            if self.cleanup == 1 {
                proof.vmm_gone = false;
            }
            if self.cleanup == 2 {
                bail!("cleanup fault")
            }
            Ok(proof)
        })
    }
}
struct FaultFactory {
    inner: TestFactory,
    cleanup: u8,
}
impl Factory for FaultFactory {
    fn machine(
        &self,
        h: &Handle,
        r: Arc<Recipe>,
        e: mpsc::Sender<GuestEvent>,
    ) -> Result<Arc<dyn Machine>> {
        self.inner.machine(h, r, e)?;
        Ok(Arc::new(FaultMachine {
            inner: self.inner.machines.lock().unwrap()[0].clone(),
            cleanup: self.cleanup,
        }))
    }
}

#[tokio::test]
async fn startup_first_fault_survives_partial_cleanup_error_and_failed_retention() {
    for cleanup in 0..4 {
        let factory = Arc::new(FaultFactory {
            inner: TestFactory { machines: StdMutex::new(Vec::new()), wait: false },
            cleanup,
        });
        // Match the actual cleanup status, not a racy append number shared with the collector.
        let store = Arc::new(DelayStore {
            memory: MemoryStore::default(),
            stage: Stage::ReadyRetention,
            entered: AtomicBool::new(false),
            release: Arc::new((StdMutex::new(true), std::sync::Condvar::new())),
            fail_timing: false,
            fail_cleanup: cleanup == 3,
        });
        let (observer, records) = Observer::channel(8).unwrap();
        let service = Service::new_observed(config(), factory, store, Some(observer)).unwrap();
        let owned = service.clone();
        checked(service, async move {
            let entry = register(&owned).await;
            joined_start(&entry).await;
            let record = one(&records, Kind::Start);
            assert_eq!(record.outcome, Outcome::Failed(Stage::MachineStart));
            let parent = record.interval(Stage::MachineStart).unwrap();
            let stage = [Stage::NativeSetup, Stage::NativeReadback, Stage::NativeFacts]
                [cleanup as usize % 3];
            let child = record.interval(stage).unwrap();
            assert!(!child.complete);
            assert!(child.offset >= parent.offset);
            assert!(child.offset + child.elapsed <= parent.offset + parent.elapsed);
            assert_eq!(
                record.cleanup,
                if matches!(cleanup, 1 | 2) { Cleanup::Failed } else { Cleanup::ReturnedComplete }
            );
            assert_eq!(record.cleanup_retained, Some(cleanup != 3));
            assert_eq!(record.interval(Stage::Cleanup).unwrap().complete, cleanup == 0);
            assert!(record.interval(Stage::Running).is_none());
        })
        .await;
    }
}

struct GatedMachine {
    inner: Arc<TestMachine>,
    gate: Arc<Semaphore>,
}
impl Machine for GatedMachine {
    fn start(&self) -> Task<'_, Result<openswarm_sandbox::firecracker::StartupReadback>> {
        Box::pin(async {
            let result = self.inner.start().await?;
            let _permit = self.gate.acquire().await?;
            Ok(result)
        })
    }
    fn interrupt(&self) -> Result<()> {
        self.gate.close();
        self.inner.interrupt()
    }
    fn cleanup(&self) -> Task<'_, Result<HostReadback>> {
        self.inner.cleanup()
    }
}
struct GatedFactory {
    inner: TestFactory,
    gate: Arc<Semaphore>,
}
impl Factory for GatedFactory {
    fn machine(
        &self,
        h: &Handle,
        r: Arc<Recipe>,
        e: mpsc::Sender<GuestEvent>,
    ) -> Result<Arc<dyn Machine>> {
        self.inner.machine(h, r, e)?;
        Ok(Arc::new(GatedMachine {
            inner: self.inner.machines.lock().unwrap()[0].clone(),
            gate: self.gate.clone(),
        }))
    }
}

#[tokio::test]
async fn startup_ready_can_be_retained_before_machine_returns_or_running_exists() {
    let gate = Arc::new(Semaphore::new(0));
    let factory = Arc::new(GatedFactory {
        inner: TestFactory { machines: StdMutex::new(Vec::new()), wait: false },
        gate: gate.clone(),
    });
    let (observer, records) = Observer::channel(8).unwrap();
    let service = Service::new_observed(
        config(),
        factory.clone(),
        Arc::new(MemoryStore::default()),
        Some(observer),
    )
    .unwrap();
    let owned = service.clone();
    checked(service, async move {
        let entry = register(&owned).await;
        until(|| factory.inner.machines.lock().unwrap()[0].started.load(Ordering::Acquire) == 1)
            .await;
        let machine = factory.inner.machines.lock().unwrap()[0].clone();
        let sender = prefix(&owned, &machine).await;
        sender.send(GuestEvent::Fact(RootFact::Ready {})).await.unwrap();
        let accounting = owned.startup.as_ref().unwrap().accounting();
        until(|| accounting.counters(Kind::Ready).offered == 1).await;
        let ready = one(&records, Kind::Ready);
        assert_eq!(ready.outcome, Outcome::ReadyRetained);
        assert_eq!(entry.status.lock().await.state, State::Starting);
        let released = Instant::now();
        gate.add_permits(1);
        joined_start(&entry).await;
        let start = one(&records, Kind::Start);
        assert_eq!(start.outcome, Outcome::Running);
        assert!(start.interval(Stage::Running).unwrap().offset >= ready.end_offset);
        assert!(entry.registered_at + start.interval(Stage::Running).unwrap().offset >= released);
        drop(sender);
    })
    .await;
}

struct DelayStore {
    memory: MemoryStore,
    stage: Stage,
    entered: AtomicBool,
    release: Arc<(StdMutex<bool>, std::sync::Condvar)>,
    fail_timing: bool,
    fail_cleanup: bool,
}
impl Store for DelayStore {
    fn append(
        &self,
        status: &Status,
        fact: Option<RootFact>,
        startup: Option<openswarm_sandbox::firecracker::StartupReadback>,
    ) -> Result<()> {
        if self.fail_cleanup && status.state == State::Failed && status.readback.is_some() {
            bail!("cleanup status retention failed");
        }
        let stage = if matches!(&fact, Some(RootFact::Ready {})) {
            Some(Stage::ReadyRetention)
        } else {
            match status.state {
                State::Starting => Some(Stage::Starting),
                State::Running => Some(Stage::Running),
                _ => None,
            }
        };
        if stage == Some(self.stage) && !self.entered.swap(true, Ordering::AcqRel) {
            let (lock, wake) = &*self.release;
            let held = lock.lock().unwrap();
            let (released, _) = wake
                .wait_timeout_while(held, Duration::from_secs(3), |released| !*released)
                .unwrap();
            if !*released {
                bail!("test storage gate deadline");
            }
        }
        self.memory.append(status, fact, startup)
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
    fn timing(&self, _: &str, _: &[u8]) -> Result<()> {
        if self.fail_timing {
            bail!("diagnostic file write failed")
        }
        Ok(())
    }
}
struct Release(Arc<(StdMutex<bool>, std::sync::Condvar)>);
impl Release {
    fn open(&self) {
        *self.0 .0.lock().unwrap() = true;
        self.0 .1.notify_all();
    }
}
impl Drop for Release {
    fn drop(&mut self) {
        self.open();
    }
}

#[tokio::test]
async fn startup_storage_delay_is_measured_in_its_own_stage() {
    for stage in [Stage::Starting, Stage::Running, Stage::ReadyRetention] {
        let factory = Arc::new(TestFactory { machines: StdMutex::new(Vec::new()), wait: false });
        let release = Arc::new((StdMutex::new(false), std::sync::Condvar::new()));
        let store = Arc::new(DelayStore {
            memory: MemoryStore::default(),
            stage,
            entered: AtomicBool::new(false),
            release: release.clone(),
            fail_timing: false,
            fail_cleanup: false,
        });
        let (observer, records) = Observer::channel(8).unwrap();
        let service =
            Service::new_observed(config(), factory.clone(), store.clone(), Some(observer))
                .unwrap();
        let owned = service.clone();
        checked(service, async move {
            let release = Release(release); // Opens even if an assertion panics.
            let entry = register(&owned).await;
            let mut sender = None;
            if stage == Stage::ReadyRetention {
                joined_start(&entry).await;
                let machine = factory.machines.lock().unwrap()[0].clone();
                let facts = prefix(&owned, &machine).await;
                facts.send(GuestEvent::Fact(RootFact::Ready {})).await.unwrap();
                sender = Some(facts);
            }
            until(|| store.entered.load(Ordering::Acquire)).await;
            let held = Instant::now();
            // Controlled work inside the durable append, not a polling sleep.
            tokio::time::sleep(Duration::from_millis(10)).await;
            let delayed = held.elapsed();
            release.open();
            let kind = if stage == Stage::ReadyRetention { Kind::Ready } else { Kind::Start };
            let accounting = owned.startup.as_ref().unwrap().accounting();
            until(|| accounting.counters(kind).offered == 1).await;
            let record = one(&records, kind);
            let interval = record.interval(stage).unwrap();
            assert!(interval.complete);
            assert!(interval.elapsed >= delayed);
            if kind == Kind::Start {
                let queued = record.interval(Stage::PermitWait).unwrap();
                let starting = record.interval(Stage::Starting).unwrap();
                assert!(queued.offset + queued.elapsed <= starting.offset);
            }
            drop(sender);
        })
        .await;
    }
}

#[tokio::test]
async fn startup_diagnostic_file_failure_does_not_change_running() {
    let factory = Arc::new(TestFactory { machines: StdMutex::new(Vec::new()), wait: false });
    let store = Arc::new(DelayStore {
        memory: MemoryStore::default(),
        stage: Stage::ReadyRetention,
        entered: AtomicBool::new(false),
        release: Arc::new((StdMutex::new(true), std::sync::Condvar::new())),
        fail_timing: true,
        fail_cleanup: false,
    });
    let (observer, records) = Observer::channel(8).unwrap();
    let service = Service::new_observed(config(), factory, store, Some(observer)).unwrap();
    let owned = service.clone();
    checked(service, async move {
        let entry = register(&owned).await;
        joined_start(&entry).await;
        assert_eq!(entry.status.lock().await.state, State::Running);
        let record = one(&records, Kind::Start);
        assert_eq!(record.outcome, Outcome::Running);
        assert!(!record.interval(Stage::TimingWrite).unwrap().complete);
        assert!(record.interval(Stage::Running).unwrap().complete);
    })
    .await;
}

#[tokio::test]
async fn startup_observation_runs_through_authenticated_socket_handler() {
    let (service, _, _, records) = observed(false, 8);
    let owned = service.clone();
    checked(service, async move {
        let recipe = owned.config.public(&owned.config.recipes[0]).unwrap().recipe;
        let (mut client, server) = UnixStream::pair().unwrap();
        let handler = tokio::spawn(owned.clone().connection(server, false));
        let exchange = async {
            frame::write_request(
                &mut client,
                &Request {
                    protocol: Version::V1,
                    command: Command::Start {
                        recipe,
                        request_id: RequestId::from_bytes([181; 16]),
                        warm: false,
                    },
                },
            )
            .await?;
            frame::read_response(&mut client).await
        }
        .await;
        // Join the connection before assertions; the existing handler owns its cleanup path.
        drop(client);
        handler.await.unwrap();
        let Reply::Started { status } = exchange.unwrap().reply else { panic!("START refused") };
        assert_eq!(status.state, State::Running);
        let entry = owned.entry(&Selector::Handle { handle: status.handle }).await.unwrap();
        joined_start(&entry).await;
        let record = one(&records, Kind::Start);
        assert_eq!(record.outcome, Outcome::Running);
        assert!(owned.stop(&entry).await.unwrap().readback.unwrap().complete());
    })
    .await;
}

#[tokio::test]
async fn startup_aborted_ready_retention_does_not_claim_durability() {
    let factory = Arc::new(TestFactory { machines: StdMutex::new(Vec::new()), wait: false });
    let release = Arc::new((StdMutex::new(false), std::sync::Condvar::new()));
    let store = Arc::new(DelayStore {
        memory: MemoryStore::default(),
        stage: Stage::ReadyRetention,
        entered: AtomicBool::new(false),
        release: release.clone(),
        fail_timing: false,
        fail_cleanup: false,
    });
    let (observer, records) = Observer::channel(8).unwrap();
    let service =
        Service::new_observed(config(), factory.clone(), store.clone(), Some(observer)).unwrap();
    let owned = service.clone();
    checked(service, async move {
        let release = Release(release);
        let entry = register(&owned).await;
        joined_start(&entry).await;
        let machine = factory.machines.lock().unwrap()[0].clone();
        let sender = prefix(&owned, &machine).await;
        sender.send(GuestEvent::Fact(RootFact::Ready {})).await.unwrap();
        until(|| store.entered.load(Ordering::Acquire)).await;
        let task = entry.collector.lock().await.take().unwrap();
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        let record = one(&records, Kind::Ready);
        assert_eq!(record.outcome, Outcome::Abandoned);
        assert!(record.interval(Stage::ReadyValidation).unwrap().complete);
        assert!(!record.interval(Stage::ReadyRetention).unwrap().complete);
        // The existing spawn_blocking append can still finish after collector cancellation.
        // This observation deliberately records no successful await/readback.
        release.open();
        until(|| {
            store
                .memory
                .history
                .lock()
                .unwrap()
                .iter()
                .filter(|s| s.facts == FactsState::Streaming)
                .count() >=
                3
        })
        .await;
        drop(sender);
    })
    .await;
}

#[tokio::test]
async fn startup_cleanup_panic_preserves_first_failure_and_partial_cleanup() {
    let factory = Arc::new(FaultFactory {
        inner: TestFactory { machines: StdMutex::new(Vec::new()), wait: false },
        cleanup: 4,
    });
    let (observer, records) = Observer::channel(8).unwrap();
    let service =
        Service::new_observed(config(), factory, Arc::new(MemoryStore::default()), Some(observer))
            .unwrap();
    let owned = service.clone();
    checked(service, async move {
        let entry = register(&owned).await;
        let task = entry.start.lock().await.take().unwrap();
        assert!(task.await.unwrap_err().is_panic());
        let record = one(&records, Kind::Start);
        assert_eq!(record.outcome, Outcome::Failed(Stage::MachineStart));
        assert_eq!(record.cleanup, Cleanup::Incomplete);
        assert_eq!(record.cleanup_retained, None);
        assert!(!record.interval(Stage::Cleanup).unwrap().complete);
        assert!(record.interval(Stage::Running).is_none());
        // The test machine only panics once; existing STOP still reclaims and joins it.
        assert!(owned.stop(&entry).await.unwrap().readback.unwrap().complete());
    })
    .await;
}
