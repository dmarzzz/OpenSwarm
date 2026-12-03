//! Private, bounded native guest-world startup diagnostics. This is not an A14 record.
//!
//! Native composition opts in with `OPENSWARM_WORLD_STARTUP_PROFILE=1`. By default there is
//! no capture queue or retained file; development composition never activates this record.
//!
//! Startup only mutates fixed markers and the existing bounded RPC queue. One owned blocking
//! task publishes after the API accept tasks are spawned, before the ordinary export. Failed
//! startup retains its partial record outside the runtime; a killed process can leave no final
//! record. Diagnostics never replace the service result. RPC capture stops between calls
//! immediately after engine build.

use std::{
    ffi::OsStr,
    fs::{File, OpenOptions},
    io::{self, Read as _, Write as _},
    os::unix::fs::OpenOptionsExt as _,
    path::Path,
    time::{Duration, Instant},
};

use openswarm_world_transport::observe::{Counters, Observation, Observations, RpcObserver, Stage};
use serde_json::{json, Map, Value};

const RPC_CAPACITY: usize = 32;
const MAX_BYTES: usize = 32 * 1024;
const FILE: &str = "startup-profile.json";

/// One native service incarnation. Paths, payloads and arbitrary errors never enter its record.
pub(crate) struct Profile {
    origin: Instant,
    incarnation: Option<String>,
    markers: [Option<Duration>; 7],
    observer: Option<RpcObserver>,
    observations: Observations,
    rpc: Vec<Observation>,
    counters: Option<Counters>,
    build_finished: bool,
}

impl Profile {
    pub(crate) fn when_enabled(native_guest: bool, setting: Option<&OsStr>) -> Option<Self> {
        (native_guest && setting == Some(OsStr::new("1"))).then(Self::new)
    }

    pub(crate) fn new() -> Self {
        // This is a fixed, in-range capacity, not caller-controlled allocation.
        let (observer, observations) = RpcObserver::channel(RPC_CAPACITY).expect("fixed capacity");
        Self {
            origin: Instant::now(),
            incarnation: incarnation(),
            markers: [Some(Duration::ZERO), None, None, None, None, None, None],
            observer: Some(observer),
            observations,
            rpc: Vec::with_capacity(RPC_CAPACITY),
            counters: None,
            build_finished: false,
        }
    }

    pub(crate) fn take_observer(&mut self) -> Option<RpcObserver> {
        self.observer.take()
    }

    pub(crate) fn mark(&mut self, mark: Mark) {
        self.mark_at(mark, Instant::now());
    }

    pub(crate) fn mark_at(&mut self, mark: Mark, at: Instant) {
        self.markers[mark as usize] = at.checked_duration_since(self.origin);
    }

    /// The blocking engine constructor has returned: its synchronous RPC producer is idle and
    /// the engine thread has not started. Stop before ordinary API work can make another call.
    pub(crate) fn finish_build(&mut self) {
        self.build_finished = true;
        self.stop_rpc();
    }

    fn stop_rpc(&mut self) {
        if self.counters.is_some() {
            return;
        }
        self.observations.disable();
        while let Ok(record) = self.observations.try_recv() {
            self.rpc.push(record);
        }
        self.counters = Some(self.observations.counters());
    }

    fn record(&mut self, startup_failed: bool) -> Value {
        self.stop_rpc();
        let counters = self.counters.expect("capture stopped");
        let rpc_complete = counters.full == 0 &&
            counters.disconnected == 0 &&
            counters.offered == counters.queued &&
            counters.queued == self.rpc.len() as u64;
        let markers: Map<_, _> = MARKS
            .iter()
            .map(|(mark, name)| ((*name).into(), duration(self.markers[*mark as usize])))
            .collect();
        json!({
            "schema": "openswarm.world-startup-profile.v1",
            "clock": "process-local std::time::Instant offsets; not aligned with host or guest clocks",
            "scope": "native live guest world startup; RPC capture ends after engine construction",
            "process": {"pid": std::process::id(), "incarnation": self.incarnation},
            "identity_complete": self.incarnation.is_some(),
            "startup_failed": startup_failed,
            "startup_complete": self.markers[Mark::ApiAcceptTasksSpawned as usize].is_some(),
            "engine_build_returned": self.build_finished,
            "markers_ns": markers,
            "rpc": self.rpc.iter().map(rpc_record).collect::<Vec<_>>(),
            "rpc_counts": {"offered": counters.offered, "queued": counters.queued,
                "full": counters.full, "disconnected": counters.disconnected,
                "retained": self.rpc.len()},
            "rpc_capture_complete": rpc_complete,
            "bounds": {"rpc_records": RPC_CAPACITY, "file_bytes": MAX_BYTES},
        })
    }

    /// Called on the service owner's blocking task, or outside its runtime after startup fails.
    /// Exclusive creation and atomic no-overwrite publication preserve the first attempt. A
    /// failed write can leave `.pending`, which is incomplete evidence, not a timing record.
    pub(crate) fn retain(&mut self, out: &Path, startup_failed: bool) -> io::Result<()> {
        let mut bytes = serde_json::to_vec(&self.record(startup_failed))?;
        bytes.push(b'\n');
        if bytes.len() > MAX_BYTES {
            return Err(io::Error::other("startup profile exceeds fixed bound"));
        }
        let pending = out.join(format!("{FILE}.pending"));
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(&pending)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        // Both names are beneath the private, service-owned world directory. link() publishes
        // the already-fsynced new file atomically and refuses any existing destination name.
        std::fs::hard_link(&pending, out.join(FILE))?;
        std::fs::remove_file(pending)?;
        crate::log::sync_dir(out).map_err(io::Error::other)
    }
}

/// An incarnation independent of PID reuse, sampled before entering the service runtime. The
/// native deployment/run and host binding comes from the separately pinned export. A failed
/// randomness read is explicit unavailable identity and never falls back to a timestamp.
fn incarnation() -> Option<String> {
    let mut bytes = [0u8; 16];
    File::open("/dev/urandom").ok()?.read_exact(&mut bytes).ok()?;
    Some(hex::encode(bytes))
}

#[derive(Clone, Copy)]
pub(crate) enum Mark {
    ServiceEntered,
    ListenersBound,
    GuestSlotBound,
    GuestStreamAccepted,
    EngineBuildStart,
    EngineBuildEnd,
    ApiAcceptTasksSpawned,
}

const MARKS: [(Mark, &str); 7] = [
    (Mark::ServiceEntered, "service_entered"),
    (Mark::ListenersBound, "listeners_bound"),
    (Mark::GuestSlotBound, "guest_slot_bound"),
    (Mark::GuestStreamAccepted, "guest_stream_accepted"),
    (Mark::EngineBuildStart, "engine_build_start"),
    (Mark::EngineBuildEnd, "engine_build_end"),
    (Mark::ApiAcceptTasksSpawned, "api_accept_tasks_spawned"),
];

fn duration(value: Option<Duration>) -> Value {
    // Durations beyond u64 nanoseconds are unavailable, never silently wrapped or clamped.
    value.and_then(|d| u64::try_from(d.as_nanos()).ok()).map_or(Value::Null, Value::from)
}

fn rpc_record(record: &Observation) -> Value {
    let stages: Map<_, _> = [
        (Stage::Prepare, "prepare"),
        (Stage::Begin, "begin"),
        (Stage::Encode, "encode"),
        (Stage::Send, "send"),
        (Stage::Receive, "receive"),
        (Stage::Validate, "validate"),
        (Stage::Complete, "complete"),
        (Stage::Return, "return"),
        (Stage::Cleanup, "cleanup"),
    ]
    .iter()
    .map(|(stage, name)| ((*name).into(), duration(record.duration(*stage))))
    .collect();
    // These Debug representations contain fixed enums only, never request or error strings.
    json!({"call": record.call, "operation": format!("{:?}", record.operation),
        "outcome": format!("{:?}", record.outcome),
        "elapsed_ns": duration(Some(record.elapsed)), "stages_ns": stages})
}

#[cfg(test)]
mod tests {
    use super::*;
    use openswarm_engine::World as _;
    use openswarm_world_transport::LineWorld;
    use std::{
        fs,
        io::{BufRead as _, BufReader},
        os::unix::{
            fs::{symlink, PermissionsExt as _},
            net::UnixStream,
        },
        path::PathBuf,
        sync::atomic::{AtomicU64, Ordering},
        thread,
    };

    struct Dir(PathBuf);
    impl Dir {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "osw-startup-profile-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&path).expect("unique profile directory");
            Self(path)
        }
    }
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// Exercise the real stream observer and its capture cutoff. The peer is owned and bounded;
    /// these calls prove recording behavior, never native world isolation or performance.
    fn calls(profile: &mut Profile, observed: usize) {
        let (ours, theirs) = UnixStream::pair().expect("pair");
        theirs.set_read_timeout(Some(Duration::from_secs(2))).expect("read bound");
        theirs.set_write_timeout(Some(Duration::from_secs(2))).expect("write bound");
        thread::scope(|scope| {
            let peer = scope.spawn(move || {
                let mut writer = theirs.try_clone().expect("writer");
                for line in BufReader::new(theirs).lines() {
                    let Ok(line) = line else { break };
                    let request: Value = serde_json::from_str(&line).expect("request");
                    let result = if request["op"] == "hello" {
                        json!({"name": "fixture"})
                    } else {
                        Value::Null
                    };
                    let answer =
                        json!({"id": request["id"], "ok": true, "result": result, "effects": []});
                    writeln!(writer, "{answer}").expect("answer");
                }
            });
            let mut world =
                LineWorld::over_stream(ours, Duration::from_secs(2), Duration::from_secs(2))
                    .expect("world")
                    .with_rpc_observer(profile.take_observer().expect("observer"));
            profile.mark(Mark::EngineBuildStart);
            world.hello(&Map::new()).expect("hello");
            for _ in 1..observed {
                world.setup().expect("setup");
            }
            profile.mark(Mark::EngineBuildEnd);
            profile.finish_build();
            world.setup().expect("workload still works after diagnostics stop");
            drop(world);
            peer.join().expect("owned peer joined");
        });
    }

    #[test]
    fn detailed_capture_requires_native_guest_and_explicit_opt_in() {
        assert!(Profile::when_enabled(true, None).is_none());
        assert!(Profile::when_enabled(true, Some(OsStr::new("0"))).is_none());
        assert!(Profile::when_enabled(true, Some(OsStr::new("true"))).is_none());
        assert!(Profile::when_enabled(false, Some(OsStr::new("1"))).is_none());
        assert!(Profile::when_enabled(true, Some(OsStr::new("1"))).is_some());
    }

    #[test]
    fn real_rpc_stages_survive_retention_without_recording_later_calls() {
        let dir = Dir::new();
        let mut profile = Profile::new();
        profile.mark(Mark::ListenersBound);
        profile.mark(Mark::GuestSlotBound);
        profile.mark(Mark::GuestStreamAccepted);
        calls(&mut profile, 2);
        profile.mark(Mark::ApiAcceptTasksSpawned);
        profile.retain(&dir.0, false).expect("profile");
        let bytes = fs::read(dir.0.join(FILE)).expect("retained");
        let record: Value = serde_json::from_slice(&bytes).expect("JSON");
        assert_eq!(record["startup_complete"], true);
        assert_eq!(record["rpc_capture_complete"], true);
        assert_eq!(record["rpc_counts"]["offered"], 2);
        assert_eq!(record["rpc_counts"]["retained"], 2);
        assert_eq!(record["rpc"][0]["operation"], "Hello");
        assert_eq!(record["rpc"][1]["operation"], "Setup");
        assert!(record["rpc"][0]["stages_ns"]["receive"].is_u64());
        assert!(
            record["rpc"][0]["stages_ns"]["begin"].is_null(),
            "no Witness hook in this fixture"
        );
        let offsets: Vec<_> = MARKS
            .iter()
            .map(|(_, name)| record["markers_ns"][name].as_u64().expect("marker"))
            .collect();
        assert!(offsets.windows(2).all(|p| p[0] <= p[1]));
        assert!(!dir.0.join(format!("{FILE}.pending")).exists());
    }

    #[test]
    fn overflowing_startup_queue_keeps_loss_and_file_bounds_explicit() {
        let dir = Dir::new();
        let mut profile = Profile::new();
        calls(&mut profile, RPC_CAPACITY + 3);
        profile.retain(&dir.0, false).expect("bounded profile");
        let bytes = fs::read(dir.0.join(FILE)).expect("retained");
        assert!(bytes.len() <= MAX_BYTES);
        let record: Value = serde_json::from_slice(&bytes).expect("JSON");
        assert_eq!(record["rpc_capture_complete"], false);
        assert_eq!(record["rpc_counts"]["retained"], RPC_CAPACITY);
        assert_eq!(record["rpc_counts"]["full"], 3);
        assert_eq!(record["rpc_counts"]["offered"], RPC_CAPACITY + 3);
    }

    #[test]
    fn partial_failure_is_private_bounded_and_never_overwritten() {
        let dir = Dir::new();
        let mut profile = Profile::new();
        profile.mark(Mark::ListenersBound);
        profile.retain(&dir.0, true).expect("partial failure retained");
        let path = dir.0.join(FILE);
        let original = fs::read(&path).expect("profile");
        let record: Value = serde_json::from_slice(&original).expect("JSON");
        assert_eq!(record["startup_failed"], true);
        assert_eq!(record["identity_complete"], true);
        assert_eq!(record["process"]["pid"], std::process::id());
        assert_eq!(record["process"]["incarnation"].as_str().expect("incarnation").len(), 32);
        assert_eq!(record["startup_complete"], false);
        assert_eq!(record["engine_build_returned"], false);
        assert!(record["markers_ns"]["listeners_bound"].is_u64());
        assert!(record["markers_ns"]["guest_stream_accepted"].is_null());
        assert!(original.len() <= MAX_BYTES);
        assert_eq!(fs::metadata(&path).expect("metadata").permissions().mode() & 0o777, 0o600);
        assert_eq!(
            profile.retain(&dir.0, false).expect_err("no overwrite").kind(),
            io::ErrorKind::AlreadyExists
        );
        assert_eq!(fs::read(&path).expect("preserved"), original);
    }

    #[test]
    fn profile_refuses_symlink_and_missing_parent() {
        let dir = Dir::new();
        let target = dir.0.join("target");
        fs::write(&target, b"preserve").expect("target");
        symlink(&target, dir.0.join(FILE)).expect("symlink");
        let mut profile = Profile::new();
        assert_eq!(
            profile.retain(&dir.0, true).expect_err("symlink").kind(),
            io::ErrorKind::AlreadyExists
        );
        assert_eq!(fs::read(target).expect("target unchanged"), b"preserve");
        assert_eq!(
            profile.retain(&dir.0.join("absent"), true).expect_err("missing parent").kind(),
            io::ErrorKind::NotFound
        );
    }
}
