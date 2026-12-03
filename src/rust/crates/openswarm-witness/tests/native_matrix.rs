//! The mandatory native peer-credential matrix for the Witness (Linux, root, registered UIDs).
//!
//! `native_matrix` is `#[ignore]` so the portable run skips it; invoked explicitly (`--ignored`) it
//! either runs the whole matrix or **fails** naming every missing prerequisite. It never passes
//! vacuously. The fixture is one JSON file named by `OPENSWARM_WITNESS_NATIVE_FIXTURE`:
//!
//! ```json
//! {"roles": {"coordinator": 1001, "edge": 1002, "world": 1003, "gateway": 1004, "witness": 1005,
//!            "observer": 1006},
//!  "scratch": "/run/openswarm-witness-native"}
//! ```
//!
//! The parent runs as root under `scratch` (root-owned, non-writable ancestors), creates a run,
//! evidence and socket directory owned by the Witness UID, starts this same test binary as the
//! Witness UID through util-linux `setpriv` (`native_child_witness`: binds the four sockets through
//! `openswarm_witness::serve::serve`), then for every socket connects as every forbidden role UID,
//! root and an unregistered UID (`native_child_probe`), sends a valid `status` frame first and
//! asserts zero reply bytes; the registered caller of each socket gets a reply. The replay slot
//! admits only the root helper; every service UID is refused there unread. Run:
//!
//! ```sh
//! sudo -E env OPENSWARM_WITNESS_NATIVE_FIXTURE=/etc/openswarm/witness-native.json \
//!   cargo test -p openswarm-witness --test native_matrix native_matrix -- --ignored --nocapture
//! ```

use std::{
    fs,
    io::{Read as _, Write as _},
    os::unix::fs::{DirBuilderExt as _, PermissionsExt as _},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};

use openswarm_lifecycle::protocol::RecipeDigest;
use openswarm_service_auth::{ExpectedPeer, NativeRoleUids, ServiceRole};
use openswarm_witness::{
    journal::RunJournal,
    proto::{decode_reply, encode_request, Reply},
    state::Witness,
    Evidence, EvidenceFacts, Peers, PinnedConfig, Registration, WitnessError, WitnessListeners,
};
use serde_json::{json, Value};

const FIXTURE_ENV: &str = "OPENSWARM_WITNESS_NATIVE_FIXTURE";
const CHILD_ENV: &str = "OPENSWARM_WITNESS_NATIVE_CHILD";
const OUT_ENV: &str = "OPENSWARM_WITNESS_NATIVE_CHILD_OUT";
const DIR_ENV: &str = "OPENSWARM_WITNESS_NATIVE_CHILD_DIR";
const SOCKET_ENV: &str = "OPENSWARM_WITNESS_NATIVE_PROBE_SOCKET";
const LIMIT: Duration = Duration::from_secs(20);

/// The provisioned fixture.
#[derive(Debug)]
struct Fixture {
    roles: NativeRoleUids,
    scratch: PathBuf,
}

impl Fixture {
    /// Parse the fixture document (pure, testable everywhere).
    fn parse(doc: &Value) -> Result<Self, Vec<String>> {
        let mut missing = Vec::new();
        let names = [
            ("coordinator", ServiceRole::Coordinator),
            ("edge", ServiceRole::Edge),
            ("world", ServiceRole::World),
            ("gateway", ServiceRole::Gateway),
            ("witness", ServiceRole::Witness),
            ("observer", ServiceRole::Observer),
        ];
        let mut entries = Vec::new();
        for (name, role) in names {
            match doc.get("roles").and_then(|r| r.get(name)).and_then(Value::as_u64) {
                Some(uid) if uid <= u32::MAX as u64 => entries.push((role, uid as u32)),
                _ => missing.push(format!("{FIXTURE_ENV}: roles.{name} is missing or not a UID")),
            }
        }
        let scratch = match doc.get("scratch").and_then(Value::as_str) {
            Some(s) if Path::new(s).is_absolute() => PathBuf::from(s),
            _ => {
                missing.push(format!("{FIXTURE_ENV}: scratch is missing or not absolute"));
                PathBuf::new()
            }
        };
        if !missing.is_empty() {
            return Err(missing);
        }
        let roles = NativeRoleUids::new([
            entries[0], entries[1], entries[2], entries[3], entries[4], entries[5],
        ])
        .map_err(|e| vec![format!("{FIXTURE_ENV}: {e}")])?;
        Ok(Self { roles, scratch })
    }

    /// From the environment, naming every missing prerequisite.
    fn from_env() -> Result<Self, Vec<String>> {
        let mut missing = Vec::new();
        if !cfg!(target_os = "linux") {
            missing.push(format!("the native matrix needs Linux, not {}", std::env::consts::OS));
        }
        if current_uid() != 0 {
            missing.push(format!("the native matrix runs as root, not UID {}", current_uid()));
        }
        let Some(path) = std::env::var_os(FIXTURE_ENV) else {
            missing.push(format!("{FIXTURE_ENV} is unset"));
            return Err(missing);
        };
        let doc: Value = match fs::read(&path)
            .map_err(|e| e.to_string())
            .and_then(|b| serde_json::from_slice(&b).map_err(|e| e.to_string()))
        {
            Ok(v) => v,
            Err(e) => {
                missing.push(format!("{FIXTURE_ENV}: {}: {e}", Path::new(&path).display()));
                return Err(missing);
            }
        };
        match Self::parse(&doc) {
            Ok(f) if missing.is_empty() => Ok(f),
            Ok(_) => Err(missing),
            Err(more) => {
                missing.extend(more);
                Err(missing)
            }
        }
    }

    fn require() -> Self {
        Self::from_env().unwrap_or_else(|missing| {
            panic!(
                "native prerequisites missing ({}):\n  - {}",
                missing.len(),
                missing.join("\n  - ")
            )
        })
    }
}

fn current_uid() -> u32 {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    rt.block_on(async { ExpectedPeer::development_current().unwrap().uid() })
}

#[test]
fn the_fixture_parser_names_every_missing_item() {
    let ok = Fixture::parse(&json!({
        "roles": {"coordinator": 1001, "edge": 1002, "world": 1003, "gateway": 1004, "witness": 1005, "observer": 1006},
        "scratch": "/run/x"
    }))
    .unwrap();
    assert_eq!(ok.roles.uid(ServiceRole::Witness), 1005);
    let e = Fixture::parse(&json!({"roles": {"coordinator": 1001}, "scratch": "relative"}))
        .unwrap_err();
    assert_eq!(e.len(), 6, "{e:?}");
    assert!(e.iter().any(|m| m.contains("roles.witness")), "{e:?}");
    assert!(e.iter().any(|m| m.contains("scratch")), "{e:?}");
    let e = Fixture::parse(&json!({
        "roles": {"coordinator": 1, "edge": 1, "world": 3, "gateway": 4, "witness": 5, "observer": 6},
        "scratch": "/run/x"
    }))
    .unwrap_err();
    assert!(e[0].contains("share UID 1"), "{e:?}");
    // explicitly invoked without the fixture (or off Linux, or not as root) the matrix fails
    if std::env::var_os(FIXTURE_ENV).is_none() {
        let e = Fixture::from_env().unwrap_err();
        assert!(e.iter().any(|m| m.contains(FIXTURE_ENV)), "{e:?}");
    }
}

fn write_report(path: &Path, v: &Value) {
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, serde_json::to_vec(v).unwrap()).unwrap();
    fs::rename(tmp, path).unwrap();
}

fn wait_report(path: &Path, limit: Duration) -> Value {
    let until = std::time::Instant::now() + limit;
    while std::time::Instant::now() < until {
        if let Ok(bytes) = fs::read(path) {
            return serde_json::from_slice(&bytes).unwrap();
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!("no report at {} within {limit:?}", path.display());
}

struct NoEvidence;

impl Evidence for NoEvidence {
    fn verify_receipts(&mut self, _: &Registration) -> Result<EvidenceFacts, WitnessError> {
        Err(WitnessError::evidence("the native matrix carries no receipts"))
    }
}

/// Child mode: as the Witness UID, bind the four sockets in `DIR_ENV/sockets`, serve, report ready,
/// run until stdin closes, shut down bounded.
#[test]
#[ignore = "native child: invoked by native_matrix only"]
fn native_child_witness() {
    assert_eq!(
        std::env::var(CHILD_ENV).as_deref(),
        Ok("witness"),
        "native prerequisite missing: {CHILD_ENV} must be `witness`"
    );
    let out = PathBuf::from(std::env::var(OUT_ENV).expect(OUT_ENV));
    let dir = PathBuf::from(std::env::var(DIR_ENV).expect(DIR_ENV));
    let fixture = Fixture::from_env().unwrap_or_else(|m| panic!("{m:?}"));
    let config =
        PinnedConfig::new("1".repeat(64), json!({"agents": 2, "durationS": 10, "task": "echo"}))
            .unwrap();
    let registration = Registration {
        run: "native-matrix".into(),
        helper_config: RecipeDigest::from_bytes([9; 32]),
        live_recipe: RecipeDigest::from_bytes([1; 32]),
        replay_recipe: RecipeDigest::from_bytes([2; 32]),
        agent_recipes: Vec::new(),
        world_sha256: "a".repeat(64),
        bundle_sha256: None,
        sdk_sha256: "b".repeat(64),
        python_sha256: "c".repeat(64),
        witness_gid: fixture.roles.uid(ServiceRole::Witness),
    };
    let journal = RunJournal::create(&dir.join("run"), &config).unwrap();
    let witness = Witness::new(config, registration, Box::new(journal), Box::new(NoEvidence));
    let listeners = WitnessListeners::in_dir(&dir.join("sockets"));
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    rt.block_on(async move {
        let peers = Peers::native(&fixture.roles).unwrap();
        let tasks = match openswarm_witness::serve::serve(witness, &listeners, peers).await {
            Ok(t) => t,
            Err(e) => {
                write_report(&out, &json!({"error": e.to_string()}));
                panic!("serve refused: {e}");
            }
        };
        write_report(
            &out,
            &json!({
                "ready": true,
                "world": listeners.world.socket,
                "coordinator": listeners.coordinator.socket,
                "observer": listeners.observer.socket,
                "replay_slot": listeners.replay_slot.socket,
            }),
        );
        tokio::task::spawn_blocking(|| {
            let mut sink = Vec::new();
            let _ = std::io::stdin().read_to_end(&mut sink);
        })
        .await
        .unwrap();
        let report = tasks.shutdown(LIMIT).await;
        write_report(
            &out.with_extension("done"),
            &json!({"listeners": report.listeners, "finished": report.finished, "aborted": report.aborted}),
        );
    });
}

/// Child mode: connect to one socket as whatever UID the parent gave this process, send a valid
/// `status` frame first, read to EOF (bounded), report the bytes that came back.
#[test]
#[ignore = "native child: invoked by native_matrix only"]
fn native_child_probe() {
    assert_eq!(
        std::env::var(CHILD_ENV).as_deref(),
        Ok("probe"),
        "native prerequisite missing: {CHILD_ENV} must be `probe`"
    );
    let out = PathBuf::from(std::env::var(OUT_ENV).expect(OUT_ENV));
    let socket = PathBuf::from(std::env::var(SOCKET_ENV).expect(SOCKET_ENV));
    let body = encode_request(&openswarm_witness::proto::Request::Status {}).unwrap();
    let report = match std::os::unix::net::UnixStream::connect(&socket) {
        Err(e) => json!({"connect": e.to_string(), "bytes": 0}),
        Ok(mut s) => {
            s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            let mut frame = (body.len() as u32).to_be_bytes().to_vec();
            frame.extend_from_slice(&body);
            let written = s.write_all(&frame).is_ok();
            let mut bytes = Vec::new();
            let _ = s.read_to_end(&mut bytes);
            let reply = (bytes.len() > 4)
                .then(|| decode_reply(&bytes[4..], openswarm_witness::proto::MAX_REPLY).ok())
                .flatten()
                .map(|r| format!("{r:?}"));
            json!({"written": written, "bytes": bytes.len(), "reply": reply})
        }
    };
    write_report(&out, &report);
}

fn child(mode: &str, uid: u32, gid: u32, envs: &[(&str, String)]) -> std::process::Child {
    let exe = std::env::current_exe().unwrap();
    let mut cmd = Command::new("setpriv");
    cmd.arg(format!("--reuid={uid}"))
        .arg(format!("--regid={gid}"))
        .arg("--clear-groups")
        .arg("--")
        .arg(exe)
        .args([
            "--exact",
            &format!("native_child_{mode}"),
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(CHILD_ENV, mode)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit());
    for (k, v) in envs {
        cmd.env(k, v);
    }
    cmd.spawn().unwrap_or_else(|e| {
        panic!("native prerequisite missing: cannot spawn util-linux setpriv: {e}")
    })
}

fn probe(socket: &Path, uid: u32, out: &Path) -> Value {
    let _ = fs::remove_file(out);
    let mut c = child(
        "probe",
        uid,
        uid,
        &[(OUT_ENV, out.display().to_string()), (SOCKET_ENV, socket.display().to_string())],
    );
    let status = c.wait().unwrap();
    assert!(status.success(), "probe as UID {uid} failed: {status}");
    wait_report(out, LIMIT)
}

/// The matrix: skipped by the portable run; invoked, it runs on the fixture or fails naming what is
/// missing.
#[test]
#[ignore = "native: needs the Linux root fixture (OPENSWARM_WITNESS_NATIVE_FIXTURE, setpriv); fails, never passes, without it"]
fn native_matrix() {
    let fixture = Fixture::require();
    let witness_uid = fixture.roles.uid(ServiceRole::Witness);
    let base = fixture.scratch.join(format!("witness-native-{}", std::process::id()));
    fs::DirBuilder::new().mode(0o755).create(&base).unwrap();
    let dir = base.join("witness");
    fs::DirBuilder::new().mode(0o750).create(&dir).unwrap();
    for sub in ["run", "sockets"] {
        fs::DirBuilder::new().mode(0o750).create(dir.join(sub)).unwrap();
        std::os::unix::fs::lchown(dir.join(sub), Some(witness_uid), Some(witness_uid)).unwrap();
    }
    std::os::unix::fs::lchown(&dir, Some(witness_uid), Some(witness_uid)).unwrap();
    // every registered caller must traverse and connect: the socket directory is world-traversable
    // for the matrix only; provisioning narrows it with endpoint groups
    fs::set_permissions(dir.join("sockets"), fs::Permissions::from_mode(0o755)).unwrap();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
    let reports = base.join("reports");
    fs::DirBuilder::new().mode(0o777).create(&reports).unwrap();
    fs::set_permissions(&reports, fs::Permissions::from_mode(0o777)).unwrap();
    let result = std::panic::catch_unwind(|| run_matrix(&fixture, &dir, &reports));
    let _ = fs::remove_dir_all(&base);
    if let Err(e) = result {
        std::panic::resume_unwind(e);
    }
}

fn run_matrix(fixture: &Fixture, dir: &Path, reports: &Path) {
    let roles = &fixture.roles;
    let witness_uid = roles.uid(ServiceRole::Witness);
    let fixture_path = std::env::var(FIXTURE_ENV).unwrap();
    let envs = |out: &Path| {
        vec![
            (OUT_ENV, out.display().to_string()),
            (DIR_ENV, dir.display().to_string()),
            (FIXTURE_ENV, fixture_path.clone()),
        ]
    };
    // 1. the Witness binds as the Witness UID
    let out = reports.join("witness.json");
    let mut witness = child("witness", witness_uid, witness_uid, &envs(&out));
    let ready = wait_report(&out, LIMIT);
    assert_eq!(ready["ready"], true, "{ready}");
    let socket = |k: &str| PathBuf::from(ready[k].as_str().unwrap());
    let unregistered =
        (1..u32::MAX).find(|u| ServiceRole::ALL.iter().all(|r| roles.uid(*r) != *u)).unwrap() +
            60_000;

    // 2. every socket: the registered caller is answered; every other UID gets zero bytes
    let matrix = [
        ("world", Some(ServiceRole::World)),
        ("coordinator", Some(ServiceRole::Coordinator)),
        ("observer", Some(ServiceRole::Observer)),
        ("replay_slot", None),
    ];
    let mut probes = 0;
    for (name, allowed) in matrix {
        let path = socket(name);
        for role in ServiceRole::ALL {
            let uid = roles.uid(role);
            let r = probe(&path, uid, &reports.join(format!("{name}-{uid}.json")));
            probes += 1;
            if Some(role) == allowed {
                assert!(
                    r["bytes"].as_u64().unwrap() > 4,
                    "{name}: the registered {role:?} got no reply: {r}"
                );
                let reply = r["reply"].as_str().unwrap_or_default();
                // the coordinator gets its status; others hit the route ACL (a reply, so a byte)
                if role == ServiceRole::Coordinator {
                    assert!(reply.starts_with("Status"), "{name}: {r}");
                } else {
                    assert!(reply.starts_with("Refused"), "{name}: {r}");
                }
            } else {
                assert_eq!(r["bytes"], 0, "{name}: {role:?} (UID {uid}) received bytes: {r}");
            }
        }
        // an unregistered UID
        let r = probe(&path, unregistered, &reports.join(format!("{name}-unregistered.json")));
        assert_eq!(r["bytes"], 0, "{name}: unregistered UID {unregistered} received bytes: {r}");
        probes += 1;
    }
    assert!(probes >= 28, "the matrix ran {probes} probes");

    // 3. the Witness shuts down bounded with every task joined
    drop(witness.stdin.take());
    let status = witness.wait().unwrap();
    assert!(status.success(), "the Witness child failed: {status}");
    let done = wait_report(&out.with_extension("done"), LIMIT);
    assert_eq!(done["listeners"], 4, "{done}");
    assert_eq!(done["aborted"], 0, "{done}");
    assert_eq!(
        fs::read_dir(dir.join("sockets"))
            .unwrap()
            .filter(|e| { e.as_ref().unwrap().file_name().to_string_lossy().ends_with(".sock") })
            .count(),
        0,
        "sockets unlinked at shutdown"
    );
    let _ = Reply::refused("unused");
}
