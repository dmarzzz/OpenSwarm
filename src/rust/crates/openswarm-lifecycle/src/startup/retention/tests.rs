use super::*;
use crate::{
    protocol::Role,
    startup::{Attempt, Identity, Outcome},
};
use std::sync::{Condvar, Mutex};

#[derive(Default)]
struct Files {
    values: Mutex<Vec<(String, Value)>>,
    changed: Condvar,
}

struct Memory {
    files: Arc<Files>,
    refuse: Option<&'static str>,
}

impl Sink for Memory {
    fn publish(&mut self, name: &str, bytes: &[u8]) -> Result<()> {
        if self.refuse.is_some_and(|refuse| name.contains(refuse)) {
            bail!("injected failure");
        }
        assert!(bytes.len() <= FILE_BYTES);
        self.files.values.lock().unwrap().push((name.into(), serde_json::from_slice(bytes)?));
        self.files.changed.notify_all();
        Ok(())
    }
}

fn fixture(capacity: usize) -> (Observer, Control, Writer<Memory>, Arc<Files>) {
    let (observer, observations) = Observer::channel(capacity).unwrap();
    let (sender, preparations) = mpsc::sync_channel(PREPARATIONS);
    let (factory, factories) = factory::channel();
    let origin = Instant::now();
    let state = Arc::new(State { stop: AtomicU8::new(0), preparation_lost: AtomicU64::new(0) });
    let control = Control { sender, factory, state: state.clone(), origin };
    let files = Arc::new(Files::default());
    let sink = Memory { files: files.clone(), refuse: None };
    let binding = Binding {
        run: "fixture".into(),
        config: "a".repeat(64),
        incarnation: "b".repeat(32),
        process: json!({"pid": 123, "boot_id": "fixture", "start_ticks": 456}),
    };
    let writer = Writer::new(binding, observations, preparations, factories, state, sink, origin);
    (observer, control, writer, files)
}

fn attempt(observer: &Observer, kind: Kind) -> Attempt {
    Attempt::new(
        Some(observer),
        Identity { handle: [17; 16], role: Role::Agent, warm: false },
        Instant::now(),
        kind,
    )
}

fn final_file(files: &Files) -> Value {
    files
        .values
        .lock()
        .unwrap()
        .iter()
        .find(|(_, value)| value["record"]["type"] == "final")
        .unwrap()
        .1
        .clone()
}

#[test]
fn ready_validation_and_partial_retention_keep_typed_identity_and_missing_stages() {
    let (observer, control, mut writer, files) = fixture(4);
    let mut ready = attempt(&observer, Kind::Ready);
    ready.begin(Stage::ReadyValidation);
    ready.end(Stage::ReadyValidation, true);
    ready.begin(Stage::ReadyRetention);
    drop(ready); // A dropped retention future cannot assert durability.
    drop(observer);
    control.state.stop.store(1, Ordering::Release);
    assert!(writer.run());
    let files = files.values.lock().unwrap();
    let record =
        &files.iter().find(|(_, v)| v["record"]["type"] == "observation").unwrap().1["record"];
    assert_eq!(record["kind"], "Ready");
    assert_eq!(record["handle"], "11".repeat(16));
    assert_eq!(record["role"], "agent");
    assert_eq!(record["outcome"], "Abandoned");
    assert_eq!(record["helper"]["ReadyValidation"]["complete"], true);
    assert_eq!(record["helper"]["ReadyRetention"]["complete"], false);
    assert!(record["helper"].get("MachineStart").is_none());
    assert!(record["provider"]["stages"].as_object().unwrap().is_empty());
    assert!(record.get("participant").is_none());
}

#[test]
fn queue_overflow_and_record_cap_are_separate_from_publication_failure() {
    let (observer, control, mut writer, files) = fixture(3);
    for _ in 0..4 {
        drop(attempt(&observer, Kind::Start));
    }
    drop(attempt(&observer, Kind::Ready));
    drop(observer);
    writer.record_limit = 2;
    writer.sink.refuse = Some("observation-0002");
    control.state.stop.store(2, Ordering::Release);
    assert!(!writer.run());
    let final_file = final_file(&files);
    assert_eq!(
        final_file["queue"]["Start"],
        json!({"offered":4,"queued":3,"full":1,"disconnected":0})
    );
    assert_eq!(final_file["queue"]["Ready"]["full"], 1);
    assert_eq!(final_file["writer"]["received"], json!([3, 0]));
    assert_eq!(final_file["writer"]["retained"], json!([1, 0]));
    assert_eq!(final_file["writer"]["failed"], json!([1, 0]));
    assert_eq!(final_file["writer"]["capped"], json!([1, 0]));
    assert_eq!(final_file["writer"]["publication_failures"], 1);
    assert_eq!(final_file["record"]["producers_closed"], true);
    assert_eq!(final_file["record"]["daemon"], "failed");
    assert_eq!(files.values.lock().unwrap().len(), 2); // One retained observation and final.
}

#[test]
fn live_checkpoint_proves_cohort_before_producers_close() {
    let (observer, control, mut writer, files) = fixture(4);
    let worker = thread::spawn(move || writer.run());
    let session = Session { control, writer: Some(worker) };
    for kind in [Kind::Start, Kind::Ready] {
        let mut record = attempt(&observer, kind);
        record.outcome(if kind == Kind::Start { Outcome::Running } else { Outcome::ReadyRetained });
    }
    let values = files.values.lock().unwrap();
    let (values, timeout) = files
        .changed
        .wait_timeout_while(values, Duration::from_secs(5), |values| {
            !values.iter().any(|(_, value)| {
                value["record"]["type"] == "checkpoint" &&
                    value["writer"]["retained"] == json!([1, 1]) &&
                    value["queue"]["Ready"]["queued"] == 1
            })
        })
        .unwrap();
    let live = !timeout.timed_out();
    let final_absent = !values.iter().any(|(_, v)| v["record"]["type"] == "final");
    drop(values);
    drop(observer);
    session.finish(true); // Join even when a preceding condition failed.
    assert!(live, "cohort checkpoint never arrived while helper remained live");
    assert!(final_absent);
    assert_eq!(final_file(&files)["record"]["producers_closed"], true);
}

#[test]
fn preparation_cancellation_and_queue_loss_are_retained() {
    let (observer, control, mut writer, files) = fixture(1);
    control.configured(Duration::from_nanos(17));
    drop(control.begin(PreparationStage::NativeFactoryLoad));
    for _ in 0..PREPARATIONS {
        control.begin(PreparationStage::Templates).complete();
    }
    drop(observer);
    control.state.stop.store(3, Ordering::Release);
    assert!(!writer.run());
    let final_file = final_file(&files);
    assert_eq!(final_file["writer"]["preparations_queue_lost"], 2);
    assert_eq!(final_file["record"]["delivery_complete"], false);
    assert_eq!(final_file["writer"]["preparations_retained"], PREPARATIONS);
    let values = files.values.lock().unwrap();
    let configuration = &values[0].1["record"];
    assert_eq!(configuration["interval"]["elapsed_ns"], 17);
    let native = &values[1].1["record"];
    assert_eq!(native["origin"], "helper_entry");
    assert_eq!(native["stage"], "NativeFactoryLoad");
    assert_eq!(native["interval"]["complete"], false);
}

#[test]
fn runtime_cancellation_precedes_writer_join() {
    let (observer, control, mut writer, files) = fixture(4);
    let worker = thread::spawn(move || writer.run());
    let session = Session { control, writer: Some(worker) };
    {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let (started, ready) = tokio::sync::oneshot::channel();
        // The runtime owns this pending producer. Its shutdown drops the Attempt and Observer.
        let _task = runtime.spawn(async move {
            let mut record = attempt(&observer, Kind::Ready);
            record.begin(Stage::ReadyRetention);
            started.send(()).unwrap();
            std::future::pending::<()>().await;
        });
        runtime.block_on(ready).unwrap();
    }
    drop(session); // Cancellation path still joins and retains the abandoned observation.
    let final_file = final_file(&files);
    assert_eq!(final_file["writer"]["retained"], json!([0, 1]));
    assert_eq!(final_file["record"]["daemon"], "abandoned");
    assert_eq!(final_file["record"]["producers_closed"], true);
}

#[test]
fn failed_sink_is_bounded_and_never_retries_observations() {
    let (observer, control, mut writer, files) = fixture(2);
    drop(attempt(&observer, Kind::Start));
    drop(attempt(&observer, Kind::Ready));
    drop(observer);
    writer.sink.refuse = Some("startup-v1");
    control.state.stop.store(1, Ordering::Release);
    assert!(!writer.run());
    assert_eq!(writer.retention.failed, [1, 1]);
    assert_eq!(writer.retention.publication_failures, 3); // Two records plus final, no retry.
    assert!(files.values.lock().unwrap().is_empty());
}

fn completed_factory(control: &Control) {
    let mut profile = control.factory();
    profile.enter();
    {
        let mut artifact = factory::Artifact::new(
            Some(&mut profile),
            factory::Class::Rootfs,
            factory::Mode::Fresh,
        );
        for operation in factory::OPERATIONS {
            artifact.operation(operation).unwrap().complete();
        }
        artifact.bytes(23);
        artifact.complete();
    }
    profile.finish(true);
    profile.returned();
}

#[test]
fn factory_summary_and_publication_checkpoint_leave_v1_accounting_unchanged() {
    let (observer, control, mut writer, files) = fixture(1);
    completed_factory(&control);
    writer.drain(); // Both files are available before the live daemon closes its producers.
    {
        let files = files.values.lock().unwrap();
        assert_eq!(files.len(), 2);
        for (name, value) in files.iter() {
            assert!(name.starts_with("factory-v1-"));
            assert_eq!(value["schema"], "openswarm.lifecycle.factory-profile.v1");
            assert_eq!(value["run"], "fixture");
            assert_eq!(value["config"], "a".repeat(64));
            assert_eq!(value["incarnation"], "b".repeat(32));
            assert_eq!(value["process"]["pid"], 123);
            assert_eq!(
                value["limits"],
                json!({
                    "queue": 1, "summaries": 1, "checkpoints": 1, "file_bytes": FILE_BYTES,
                })
            );
            assert_eq!(value["queue"], json!({"offered":1,"queued":1,"full":0,"disconnected":0}));
        }
        let summary = &files[0].1;
        assert_eq!(summary["record"]["worker_success"], true);
        assert_eq!(summary["record"]["returned"], true);
        assert_eq!(summary["record"]["overflow"], false);
        let classes = &summary["record"]["classes"];
        assert_eq!(classes.as_object().unwrap().len(), 4);
        assert_eq!(classes["Rootfs"]["Fresh"]["bytes"], 23);
        assert_eq!(classes["Rootfs"]["Fresh"]["completed"], 1);
        assert_eq!(classes["Rootfs"]["Reused"]["attempted"], 0);
        assert_eq!(classes["Tool"]["Fresh"]["attempted"], 0);
        assert_eq!(files[1].1["writer"]["summaries_retained"], 1);
        assert_eq!(files[1].1["record"]["producers_closed"], false);
        assert_eq!(files[1].1["writer"]["checkpoint_retained_before_this_file"], false);
    }
    drop(observer);
    control.state.stop.store(1, Ordering::Release);
    assert!(writer.run());
    let final_file = final_file(&files);
    assert_eq!(final_file["writer"]["preparations_received"], 0);
    assert_eq!(final_file["writer"]["received"], json!([0, 0]));
    assert_eq!(final_file["writer"]["publication_failures"], 0);
    assert_eq!(final_file["record"]["delivery_complete"], true);
    assert_eq!(final_file["limits"]["preparations"], PREPARATIONS);
}

#[test]
fn factory_publication_failures_are_diagnostic_only_and_never_retried() {
    for failed in ["-summary.json", "-checkpoint.json"] {
        let (observer, control, mut writer, files) = fixture(1);
        completed_factory(&control);
        writer.sink.refuse = Some(failed);
        drop(observer);
        control.state.stop.store(1, Ordering::Release);
        assert!(!writer.run()); // Diagnostic writer reports its own failure.
        assert_eq!(writer.factory_retention.failed, u64::from(failed == "-summary.json"));
        assert_eq!(writer.factory_retention.checkpoint_retained, failed == "-summary.json");
        let final_file = final_file(&files);
        assert_eq!(final_file["record"]["daemon"], "returned"); // Lifecycle result unchanged.
        assert_eq!(final_file["record"]["delivery_complete"], true);
        assert_eq!(final_file["writer"]["publication_failures"], 0);
        let files = files.values.lock().unwrap();
        assert_eq!(files.iter().filter(|(name, _)| name.starts_with("factory-v1-")).count(), 1);
        if failed == "-summary.json" {
            let checkpoint =
                &files.iter().find(|(name, _)| name.ends_with("-checkpoint.json")).unwrap().1;
            assert_eq!(checkpoint["writer"]["summaries_retained"], 0);
            assert_eq!(checkpoint["writer"]["summaries_failed"], 1);
        }
    }
}

#[test]
fn factory_queue_loss_and_one_summary_cap_do_not_consume_v1_budget() {
    let (observer, control, mut writer, files) = fixture(1);
    completed_factory(&control);
    completed_factory(&control); // One-slot queue is full.
    writer.drain();
    completed_factory(&control); // Accepted by queue after drain, refused by publication cap.
    writer.drain();
    assert_eq!(
        writer.factories.counters(),
        Counters { offered: 3, queued: 2, full: 1, disconnected: 0 }
    );
    assert_eq!((writer.factory_retention.received, writer.factory_retention.capped), (2, 1));
    drop(observer);
    control.state.stop.store(1, Ordering::Release);
    assert!(!writer.run());
    let final_file = final_file(&files);
    assert_eq!(final_file["writer"]["preparations_queue_lost"], 0);
    assert_eq!(final_file["writer"]["publication_failures"], 0);
    let files = files.values.lock().unwrap();
    let factory: Vec<_> =
        files.iter().filter(|(name, _)| name.starts_with("factory-v1-")).collect();
    assert_eq!(factory.len(), 2);
    assert_eq!(factory[1].1["queue"]["full"], 1);
}

#[test]
fn fully_populated_factory_summary_fits_the_immutable_file_limit() {
    let (_observer, _control, mut writer, files) = fixture(1);
    let total = factory::Total { calls: u64::MAX, completed: u64::MAX, elapsed_ns: u64::MAX };
    let aggregate = factory::Aggregate {
        attempted: u64::MAX,
        completed: u64::MAX,
        bytes: u64::MAX,
        elapsed_ns: u64::MAX,
        operations: [total; 6],
    };
    let summary =
        factory::Summary { classes: [[aggregate; 2]; 4], overflow: true, ..Default::default() };
    assert!(writer.publish_factory("summary", factory_summary(summary)));
    let files = files.values.lock().unwrap();
    assert_eq!(files.len(), 1);
    assert!(serde_json::to_vec(&files[0].1).unwrap().len() <= FILE_BYTES);
}

#[test]
fn live_checkpoint_cap_is_explicit_and_never_replaces_a_prefix() {
    let (_observer, _control, mut writer, files) = fixture(1);
    writer.checkpoint_limit = 2;
    for _ in 0..5 {
        writer.checkpoint();
    }
    let files = files.values.lock().unwrap();
    assert_eq!(files.len(), 2);
    assert_ne!(files[0].0, files[1].0);
    assert_eq!(files[0].1["writer"]["checkpoint_limit_reached"], false);
    assert_eq!(files[1].1["writer"]["checkpoint_limit_reached"], true);
    assert_eq!(files[1].1["writer"]["checkpoints_attempted"], 2);
}

#[test]
fn missing_destination_fails_closed_without_creating_parent_directories() {
    let path = std::path::PathBuf::from(format!(
        "/openswarm-startup-missing-{}",
        hex::encode(rand::random::<[u8; 16]>())
    ));
    assert!(!path.exists());
    let mut sink = DiskSink::open(&path, 0);
    assert!(sink.is_err());
    assert!(sink.publish("startup-v1-missing.json", b"{}").is_err());
    assert!(!path.exists());
}

#[test]
#[ignore = "Linux root only, dedicated worker; native diagnostic publication and identity"]
fn native_retention_is_immutable_bounded_and_witness_readable() {
    use std::os::unix::fs::MetadataExt;
    assert_eq!(crate::fs::root_uid(), 0);
    let base = std::env::var_os("OPENSWARM_NATIVE_TEST_ROOT").expect("dedicated root");
    let root = Directory::root(std::path::Path::new(&base)).unwrap();
    let owned = root
        .child(&format!("startup-retention-{}", hex::encode(rand::random::<[u8; 16]>())), 0o700, 0)
        .unwrap();
    struct Remove(std::path::PathBuf);
    impl Drop for Remove {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).unwrap();
        }
    }
    let _remove = Remove(owned.path().into());
    let mut config = (*crate::server::tests::config()).clone();
    config.evidence_dir = owned.path().into();
    config.state_dir = owned.child("state", 0o700, 0).unwrap().path().into();
    let (session, observer) = Session::start(&config, Instant::now());
    session.control.configured(Duration::ZERO);
    drop(attempt(&observer, Kind::Start));
    drop(attempt(&observer, Kind::Ready));
    drop(observer);
    session.finish(true);
    let entries: Vec<_> =
        std::fs::read_dir(owned.path().join("timings")).unwrap().map(Result::unwrap).collect();
    assert!((4..=4 + CHECKPOINTS as usize).contains(&entries.len()));
    let mut observed = 0;
    let mut finals = 0;
    for entry in entries {
        let meta = entry.metadata().unwrap();
        assert_eq!(
            (meta.uid(), meta.gid(), meta.mode() & 0o777, meta.nlink()),
            (0, config.witness_gid, 0o440, 1)
        );
        assert!(meta.len() <= FILE_BYTES as u64);
        let value: Value = serde_json::from_slice(&std::fs::read(entry.path()).unwrap()).unwrap();
        observed += usize::from(value["record"]["type"] == "observation");
        finals += usize::from(value["record"]["type"] == "final");
        assert_eq!(value["identity_available"], true);
        assert_eq!(value["process"]["pid"], std::process::id());
        let mut sink = DiskSink::open(owned.path(), config.witness_gid);
        assert!(sink.publish(entry.file_name().to_str().unwrap(), b"replacement").is_err());
    }
    assert_eq!((observed, finals), (2, 1));
    let staging = owned.path().join("startup-staging");
    assert_eq!(std::fs::read_dir(&staging).unwrap().count(), 0);
    // A diagnostic publication interrupted before rename must not look like an interrupted
    // receipt commit or block the next helper's existing recovery rules.
    std::fs::write(staging.join(".tmp-interrupted-diagnostic"), b"partial diagnostic").unwrap();
    let store = crate::store::DiskStore::open(&config).unwrap();
    drop(store);
    assert!(staging.join(".tmp-interrupted-diagnostic").exists());
}
