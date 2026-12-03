//! Bounded real-filesystem journal profile. It preserves every production write/fsync and checks
//! each acknowledgement and sealed digest. This deliberately profiles RunJournal directly:
//! transport, Witness mutex/evidence checks, world execution and native isolation are excluded.
//! Run only the selected ignored release test, with no build/test/tracer overlap.
//! The operator supplies source and host receipt pins as in the gateway component profile, plus
//! an existing owned real-disk `OPENSWARM_PROFILE_ROOT`. No provider/model calls occur.

use std::{
    collections::BTreeMap,
    os::unix::fs::{MetadataExt as _, PermissionsExt as _},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use openswarm_proto::{canonical, Event, Input};
use openswarm_witness::{
    journal::RunJournal, sha256_hex, sha256_prefixed, Journal, PinnedConfig, TranscriptEntry,
};
use serde_json::{json, Value};

const SCORED: u64 = 128;
const WARMUP: u64 = 16;

struct OwnedDir(PathBuf);

impl OwnedDir {
    fn new(root: &Path, arm: usize) -> Self {
        let path = root.join(format!("witness-profile-{}-{arm}", std::process::id()));
        std::fs::create_dir(&path).expect("exclusive owned profile directory");
        let owned = Self(path);
        std::fs::set_permissions(&owned.0, std::fs::Permissions::from_mode(0o700)).unwrap();
        owned
    }
}

impl Drop for OwnedDir {
    fn drop(&mut self) {
        if let Err(error) = std::fs::remove_dir_all(&self.0) {
            eprintln!("owned Witness profile cleanup failed: {error}");
            if !std::thread::panicking() {
                panic!("owned profile cleanup failed");
            }
        }
    }
}

fn pin(name: &str, len: usize) -> String {
    let value = std::env::var(name).expect("explicit source/host receipt pin");
    assert!(value.len() == len && value.bytes().all(|b| b.is_ascii_hexdigit()));
    value
}

fn ns(d: Duration) -> u64 {
    d.as_nanos().try_into().expect("bounded profile duration")
}

// Linux process counters include every thread in this component test, including synthetic clients.
// Reads are outside the latency clocks but are not atomic with each other. Their bounded overhead
// and CPU tick quantization are retained rather than presented as sub-tick CPU precision.
struct ProcessCost {
    start_ticks: u64,
    user_ticks: u64,
    system_ticks: u64,
    io: BTreeMap<String, u64>,
    read_ns: u64,
}

impl ProcessCost {
    fn read() -> Self {
        let began = Instant::now();
        let stat = std::fs::read_to_string("/proc/self/stat").unwrap();
        let fields: Vec<_> = stat.rsplit_once(')').unwrap().1.split_whitespace().collect();
        let number = |i: usize| fields[i].parse::<u64>().expect("process stat counter");
        let values = std::fs::read_to_string("/proc/self/io").unwrap();
        let io = values
            .lines()
            .map(|line| {
                let (name, value) = line.split_once(':').unwrap();
                (name.to_owned(), value.trim().parse::<u64>().expect("process I/O counter"))
            })
            .collect::<BTreeMap<_, _>>();
        assert_eq!(
            io.keys().map(String::as_str).collect::<Vec<_>>(),
            [
                "cancelled_write_bytes",
                "rchar",
                "read_bytes",
                "syscr",
                "syscw",
                "wchar",
                "write_bytes"
            ]
        );
        Self {
            start_ticks: number(19),
            user_ticks: number(11),
            system_ticks: number(12),
            io,
            read_ns: ns(began.elapsed()),
        }
    }

    fn value(&self) -> Value {
        json!({"start_ticks": self.start_ticks, "user_ticks": self.user_ticks,
            "system_ticks": self.system_ticks, "io": self.io, "snapshot_read_ns": self.read_ns})
    }

    fn delta(&self, after: &Self, scope: &str) -> Value {
        assert_eq!(self.start_ticks, after.start_ticks, "same process incarnation");
        let subtract =
            |before: u64, after: u64| after.checked_sub(before).expect("monotonic process counter");
        let io: BTreeMap<_, _> = self
            .io
            .iter()
            .map(|(name, before)| (name, subtract(*before, after.io[name])))
            .collect();
        let ticks: u64 = std::env::var("OPENSWARM_PROFILE_CLK_TCK")
            .expect("host-receipt SC_CLK_TCK")
            .parse()
            .unwrap();
        assert!((1..=1_000_000).contains(&ticks));
        json!({"scope": scope, "before": self.value(), "after": after.value(),
            "user_ticks": subtract(self.user_ticks, after.user_ticks),
            "system_ticks": subtract(self.system_ticks, after.system_ticks),
            "clock_ticks_per_second": ticks, "counter_quantum_ns": 1_000_000_000_u64 / ticks,
            "io_delta": io,
            "measurement_caveat": "process-wide, non-atomic snapshots; CPU below one tick is unresolved; logical I/O includes bounded snapshot reads, not solely storage traffic"})
    }
}

fn process_context() -> Value {
    let cgroup = std::fs::read_to_string("/proc/self/cgroup").unwrap();
    let membership = cgroup
        .lines()
        .find_map(|line| line.strip_prefix("0::"))
        .expect("unified cgroup v2 membership");
    let relative = membership.strip_prefix('/').expect("absolute cgroup membership");
    assert!(Path::new(relative).components().all(|c| matches!(c, std::path::Component::Normal(_))));
    let root = Path::new("/sys/fs/cgroup");
    let mut current = root.join(relative);
    let mut limits = Vec::new();
    loop {
        let limit = match std::fs::read_to_string(current.join("cpu.max")) {
            Ok(value) => json!({"available": true, "value": value.trim()}),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                json!({"available": false, "reason": "absent"})
            }
            Err(error) => panic!("CPU controller read failed: {error}"),
        };
        limits.push(json!({"cgroup": current.strip_prefix(root).unwrap(), "cpu_max": limit}));
        if current == root {
            break;
        }
        assert!(limits.len() < 64 && current.pop(), "bounded cgroup ancestry");
    }
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    let allowed = status
        .lines()
        .find_map(|line| line.strip_prefix("Cpus_allowed_list:"))
        .expect("process CPU allowance")
        .trim();
    let floor_before = ProcessCost::read();
    let floor_after = ProcessCost::read();
    json!({
        "back_to_back_snapshot_floor": floor_before.delta(&floor_after, "no intervening workload; observed snapshot overhead floor"),
        "boot_id": std::fs::read_to_string("/proc/sys/kernel/random/boot_id").unwrap().trim(),
        "kernel": std::fs::read_to_string("/proc/sys/kernel/osrelease").unwrap().trim(),
        "cpuinfo_sha256": sha256_hex(&std::fs::read("/proc/cpuinfo").unwrap()),
        "cpus_allowed_list": allowed, "membership": membership, "cpu_max_ancestors": limits,
        "scope": "component test process; no native Witness service caps"
    })
}

fn distribution(values: &[u64]) -> Value {
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    let at = |percent: usize| sorted[((sorted.len() - 1) * percent + 50) / 100];
    json!({"n": sorted.len(), "p50_ns": at(50), "p95_ns": at(95), "p99_ns": at(99),
        "max_ns": sorted.last(), "sum_ns": sorted.iter().sum::<u64>()})
}

fn line(value: Value) -> Vec<u8> {
    let mut bytes = canonical(&value).into_bytes();
    bytes.push(b'\n');
    bytes
}

fn one(root: &Path, arm: usize, event_count: u64, mode: &str, source: &str, host: &str) {
    let owned = OwnedDir::new(root, arm);
    let cfg = PinnedConfig::new(
        "1".repeat(64),
        json!({
            "agents": 1, "task": "component-journal-profile", "seed": 1
        }),
    )
    .unwrap();
    let mut journal = RunJournal::create(&owned.0, &cfg).expect("real durable journal");
    let mut input_samples = Vec::new();
    let mut complete_samples = Vec::new();
    let mut event_samples = Vec::new();
    let mut expected_inputs = Vec::new();
    let mut expected_transcripts = Vec::new();
    let mut expected_events = Vec::new();
    let mut scored_started = None;
    let mut cpu_before = None;
    let mut fixtures = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(120);
    for seq in 1..=WARMUP + SCORED {
        assert!(Instant::now() < deadline, "bounded journal arm");
        let input = Input {
            seq,
            t: seq as i64,
            k: "act".into(),
            agent: Some("agent-1".into()),
            body: Some(json!({"a": "echo", "payload": "x".repeat(128)})),
            why: None,
            req: Some(format!("profile-{seq}")),
        };
        let events: Vec<_> = (0..event_count)
            .map(|i| Event {
                n: (seq - 1) * event_count + i + 1,
                seq,
                t: seq as i64,
                actor: "agent-1".into(),
                kind: "echo".into(),
                data: json!({"payload": "y".repeat(128)}),
                reason: None,
            })
            .collect();
        let input_line = line(serde_json::to_value(&input).unwrap());
        let event_lines: Vec<_> =
            events.iter().flat_map(|event| line(serde_json::to_value(event).unwrap())).collect();
        let transcript = TranscriptEntry {
            call: seq,
            seq,
            op: "act".into(),
            request_sha256: sha256_hex(canonical(&json!({"op": "act", "seq": seq})).as_bytes()),
            answer_sha256: sha256_hex(b"deterministic component answer"),
            effects_sha256: sha256_hex(
                canonical(&serde_json::to_value(&events).unwrap()).as_bytes(),
            ),
            effects: event_count,
        };
        let transcript_line = line(serde_json::to_value(&transcript).unwrap());
        let input_sha256 = sha256_prefixed(&input_line);
        let event_sha256 = sha256_prefixed(&event_lines);
        expected_inputs.extend(input_line);
        expected_transcripts.extend(transcript_line);
        expected_events.extend(event_lines);
        fixtures.push((input, events, transcript, input_sha256, event_sha256));
    }
    let final_document = json!({"state": "closed", "closeReason": "component-done",
        "inputs": WARMUP + SCORED, "events": (WARMUP + SCORED) * event_count});
    for (input, events, transcript, input_sha256, event_sha256) in &fixtures {
        assert!(Instant::now() < deadline, "bounded journal arm");
        if input.seq == WARMUP + 1 {
            cpu_before = Some(ProcessCost::read());
            scored_started = Some(Instant::now());
        }
        let started = Instant::now();
        let ack = journal.append_input(input).expect("durable input");
        let input_ns = ns(started.elapsed());
        assert_eq!(ack.seq, input.seq);
        assert_eq!(&ack.digest, input_sha256);
        let started = Instant::now();
        journal.append_transcript(transcript).expect("durable completed-call transcript");
        let complete_ns = ns(started.elapsed());
        let started = Instant::now();
        let ack = journal.append_events(events).expect("durable event batch");
        let event_ns = ns(started.elapsed());
        assert_eq!(ack.n, input.seq * event_count);
        assert_eq!(&ack.event_sha256, event_sha256);
        if input.seq > WARMUP {
            input_samples.push(input_ns);
            complete_samples.push(complete_ns);
            event_samples.push(event_ns);
        }
    }
    let scored_workflow_ns = ns(scored_started.unwrap().elapsed());
    let started = Instant::now();
    let sealed = journal.seal(&final_document, "component-done").expect("durable seal");
    let seal_ns = ns(started.elapsed());
    let cpu_after = ProcessCost::read();
    assert_eq!(
        (sealed.inputs, sealed.events, sealed.calls),
        (WARMUP + SCORED, (WARMUP + SCORED) * event_count, WARMUP + SCORED)
    );
    let inputs = std::fs::read(owned.0.join("inputs.jsonl")).unwrap();
    let events = std::fs::read(owned.0.join("events.jsonl")).unwrap();
    let transcripts = std::fs::read(owned.0.join("world-transcript.jsonl")).unwrap();
    let final_bytes = std::fs::read(owned.0.join("final.json")).unwrap();
    assert_eq!(inputs, expected_inputs);
    assert_eq!(events, expected_events);
    assert_eq!(transcripts, expected_transcripts);
    assert_eq!(final_bytes, line(final_document));
    assert_eq!(sealed.inputs_sha256, sha256_prefixed(&inputs));
    assert_eq!(sealed.events_sha256, sha256_prefixed(&events));
    assert_eq!(sealed.final_sha256, sha256_prefixed(&final_bytes));
    println!(
        "{}",
        json!({
            "schema": "openswarm.component.witness-journal-profile.v1", "source": source,
            "host_receipt_sha256": host, "pid": std::process::id(), "mode": mode, "arm": arm,
            "scope": "direct RunJournal; no socket, Witness lock, world, or native evidence validation",
            "scored_sets": SCORED, "warmup_sets": WARMUP, "events_per_set": event_count,
            "input": distribution(&input_samples), "complete_transcript": distribution(&complete_samples),
            "events": distribution(&event_samples), "raw_input_ns": input_samples,
            "raw_complete_transcript_ns": complete_samples, "raw_event_batch_ns": event_samples,
            "scored_workflow_ns": scored_workflow_ns, "seal_ns": seal_ns,
            "process_cost": cpu_before.unwrap().delta(&cpu_after, "scored journal appends through seal; fixture construction and warmup excluded; includes acknowledgement comparisons; sealed file/hash verification excluded"),
            "expected_append_fsyncs": (WARMUP + SCORED) * 3,
            "expected_scored_append_fsyncs": SCORED * 3,
            "expected_seal_log_fsyncs": 3,
            "inputs": {"bytes": inputs.len(), "sha256": sha256_hex(&inputs)},
            "transcripts": {"bytes": transcripts.len(), "sha256": sha256_hex(&transcripts)},
            "events_file": {"bytes": events.len(), "sha256": sha256_hex(&events)},
            "all_bytes_verified": true, "security_acceptance": false
        })
    );
    drop(journal);
}

fn profile(selected: Option<usize>, mode: &str) {
    let source = pin("OPENSWARM_PROFILE_SOURCE", 40);
    let host = pin("OPENSWARM_PROFILE_HOST_RECEIPT_SHA256", 64);
    let context = process_context();
    let root =
        PathBuf::from(std::env::var_os("OPENSWARM_PROFILE_ROOT").expect("owned profile root"));
    assert!(root.is_absolute());
    let metadata = std::fs::symlink_metadata(&root).unwrap();
    assert!(metadata.is_dir() && !metadata.file_type().is_symlink());
    assert_eq!(metadata.uid(), rustix::process::geteuid().as_raw());
    assert_eq!(metadata.mode() & 0o077, 0, "private owned evidence root");
    let root = root.canonicalize().unwrap();
    for (arm, count) in [1, 20, 20, 1].into_iter().enumerate() {
        if selected.is_some_and(|n| n != arm) {
            continue;
        }
        println!(
            "{}",
            json!({"schema": "openswarm.component.witness-profile-start.v1",
            "arm": arm, "mode": mode, "source": source, "host_receipt_sha256": host,
            "pid": std::process::id(), "process": context})
        );
        one(&root, arm, count, mode, &source, &host);
    }
}

#[test]
#[ignore = "release component profile: 4 arms, 576 real durable input/transcript/event sets"]
fn witness_journal_matrix() {
    profile(None, "untraced");
}

#[test]
#[ignore = "separate syscall attribution; never pool its timings with the matrix"]
fn witness_journal_trace_arm() {
    let order: usize = std::env::var("OPENSWARM_PROFILE_ARM")
        .expect("one explicit arm")
        .parse()
        .expect("arm index");
    assert!(order < 4);
    profile(Some(order), "syscall-summary");
}
