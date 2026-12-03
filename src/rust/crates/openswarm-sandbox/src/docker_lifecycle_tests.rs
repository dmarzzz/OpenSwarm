//! Docker CLI contract tests: a private fake daemon records real subprocess requests. These
//! establish ownership/error handling, not container isolation or real Docker acceptance.

use super::*;
use serde_json::json;
use std::{
    os::unix::fs::PermissionsExt,
    process::{Command, Stdio},
    sync::atomic::{AtomicU64, Ordering},
    time::Instant,
};

const ID: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
static NEXT: AtomicU64 = AtomicU64::new(0);

#[test]
fn edge_mount_encoding_keeps_one_readonly_socket_and_rejects_desktop_separators() {
    let edge = Path::new("/private/tmp/owned socket/edge.sock");
    let target = edge_guest_path(edge).unwrap();
    assert_eq!(
        edge_mount_args(edge, &target, true).unwrap(),
        ["--volume", "/private/tmp/owned socket/edge.sock:/run/openswarm-edge/edge.sock:ro"]
    );
    assert_eq!(
        edge_mount_args(edge, &target, false).unwrap(),
        [
            "--mount",
            "type=bind,source=/private/tmp/owned socket/edge.sock,target=/run/openswarm-edge/edge.sock,readonly"
        ]
    );
    let ambiguous = Path::new("/private/tmp/owned:socket/edge.sock");
    assert!(edge_mount_args(ambiguous, &target, true)
        .unwrap_err()
        .to_string()
        .contains("must not contain ':'"));
    assert!(edge_mount_args(ambiguous, &target, false).is_ok());
}

#[test]
fn prototype_budget_admits_defaults_and_refuses_unexportable_recipes() {
    let mut settings = BTreeMap::new();
    prototype_budgets(&settings).unwrap();
    settings.insert("episodes".into(), "15".into());
    prototype_budgets(&settings).unwrap();
    settings.insert("episodes".into(), "16".into());
    assert!(prototype_budgets(&settings)
        .unwrap_err()
        .to_string()
        .contains("reduce episodes to at most 15 or lower output_cap_kib"));
    settings.insert("episodes".into(), "1000".into());
    settings.insert("output_cap_kib".into(), "1".into());
    prototype_budgets(&settings).unwrap();
    settings.insert("output_cap_kib".into(), "0".into());
    prototype_budgets(&settings).unwrap();
    for (key, value) in
        [("episodes", "1001"), ("episodes", "-1"), ("output_cap_kib", "18446744073709551615")]
    {
        let invalid = BTreeMap::from([(key.into(), value.into())]);
        assert!(prototype_budgets(&invalid).is_err(), "{key}={value}");
    }
}

#[test]
fn export_budget_covers_actual_worst_case_json_records() {
    // Exercise the actual wire schema with maximal three-digit bytes, numeric fields and
    // short final chunks. The admission's per-record reserve must cover encoding overhead.
    for bytes in [0, 1, 8191, 8192] {
        let chunk = json!({
            "episode": 1000, "stream": "stderr", "offset": 1u64 << 30,
            "data": vec![255u8; bytes],
        });
        let encoded = serde_json::to_vec(&chunk).unwrap().len() as u64 + 1;
        assert!(encoded <= 4 * bytes as u64 + 256);
    }
}

// A concurrent test's fork can inherit a writable descriptor before CLOEXEC takes effect.
// Writing this executable in the multithreaded test process therefore races another test's
// exec and can cause ETXTBSY after the parent's write has already returned. Only this joined,
// single-threaded shell opens the executable for writing. The parent never holds its writer.
fn write_executable(path: &Path, contents: &str) {
    let mut child = Command::new("/bin/sh")
        .args(["-c", "printf %s \"$2\" > \"$1\"", "fixture-writer"])
        .arg(path)
        .arg(contents)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("start isolated fixture writer");
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                assert!(status.success(), "fixture writer failed: {status}");
                return;
            }
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(1));
            }
            result => {
                let killed = child.kill();
                let reaped = child.wait();
                panic!(
                    "fixture writer did not finish: {result:?}; kill={killed:?}; wait={reaped:?}"
                );
            }
        }
    }
}

struct Fixture {
    dir: PathBuf,
}

impl Fixture {
    fn new(scenario: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "os-docker-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&dir).unwrap();
        let fixture = Self { dir };
        let script = fixture.dir.join("docker");
        write_executable(
            &script,
            r#"#!/bin/sh
set -eu
cd "$(dirname "$0")"
[ "$1" = --host ] && [ "$2" = unix:///fake-pinned.sock ]
[ -z "${DOCKER_CONTEXT-}" ] && [ -z "${DOCKER_TLS_VERIFY-}" ]
shift 2
printf '%s\n' "$*" >> calls
scenario=$(cat scenario)
id=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
case "$1" in
info)
  cat daemon-id
  ;;
create)
  if [ "$scenario" = conflict ]; then echo 'name already in use' >&2; exit 1; fi
  for arg do
    case "$arg" in openswarm.owner=*) printf '%s' "${arg#openswarm.owner=}" > owner ;; esac
  done
  if [ "$scenario" = create-late-failure ]; then echo 'reply lost before create became visible' >&2; exit 23; fi
  touch exists
  if [ "$scenario" = create-timeout ]; then exec sleep 30; fi
  if [ "$scenario" = create-failure ]; then echo 'reply lost' >&2; exit 23; fi
  printf '%s\n' "$id"
  ;;
container)
  if [ "$2" = ls ]; then
    if [ -f exists ]; then
      for arg do
        case "$arg" in label=openswarm.owner=*) [ "${arg#label=openswarm.owner=}" != "$(cat owner)" ] || printf '%s\n' "$id" ;; esac
      done
    fi
    exit 0
  fi
  [ "$2" = inspect ]
  if [ "$scenario" = switch-on-inspect ]; then
    printf daemon-b > daemon-id
    echo 'No such container' >&2
    exit 1
  fi
  if [ ! -f exists ]; then echo 'No such container' >&2; exit 1; fi
  printf '{"Id":"%s","Config":{"Labels":{"openswarm.owner":"%s"}}}\n' "$id" "$(cat owner)"
  ;;
start)
  [ "$2" = "$id" ]
  touch running
  if [ "$scenario" = start-timeout ]; then exec sleep 30; fi
  printf '%s\n' "$id"
  ;;
stop)
  [ "$4" = "$id" ]
  if [ "$scenario" = stop-timeout ]; then exec sleep 30; fi
  rm -f running
  ;;
rm)
  [ "$3" = "$id" ]
  rm -f exists running
  if [ "$scenario" = remove-timeout ]; then exec sleep 30; fi
  ;;
exec)
  [ "$2" = --user ] && [ "$3" = 0 ] && [ "$4" = "$id" ]
  [ "$5" = /usr/local/bin/swarm-init ] && [ "$6" = export-logs ]
  cat export
  if [ "$scenario" = export-failure ]; then exit 23; fi
  ;;
logs)
  [ "$2" = "$id" ]
  printf 'fixture init stdout\n'
  printf 'fixture init stderr\n' >&2
  ;;
*) exit 97 ;;
esac
"#,
        );
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::write(fixture.dir.join("scenario"), scenario).unwrap();
        std::fs::write(fixture.dir.join("daemon-id"), "daemon-a").unwrap();
        fixture
    }

    fn sandbox(&self) -> DockerSandbox {
        DockerSandbox {
            name: "os-reused-name".into(),
            id: None,
            owner: "ours".into(),
            claim: None,
            create_resolved: false,
            cli: Arc::new(DockerCli {
                program: self.dir.join("docker").to_string_lossy().into_owned(),
                endpoint: "unix:///fake-pinned.sock".into(),
                version: "fake".into(),
                daemon_id: "daemon-a".into(),
                // Process launch on a concurrently compiling Mac can exceed a few hundred ms.
                // Fault scenarios exec a 30 s sleeper, so this remains an actual timeout test.
                limit: Duration::from_secs(3),
            }),
            stop: watch::channel(false).0,
            taken: false,
        }
    }

    fn calls(&self) -> String {
        std::fs::read_to_string(self.dir.join("calls")).unwrap()
    }

    async fn recover(&self, cli: Arc<DockerCli>, state: &Path) -> Result<Vec<StopProof>> {
        // Concurrent subprocess creation can inherit a CLOEXEC descriptor until the child
        // execs, briefly retaining its flock after the controller drops it. The verified
        // fork/exec receipt is .runs/docker-prototype/recovery-lock-inheritance.txt.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let proofs = reconcile_on(cli.clone(), state).await?;
            if !proofs.is_empty() {
                return Ok(proofs);
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "claim did not become recoverable: state={state:?}, entries={:?}, container_exists={}, calls={}",
                std::fs::read_dir(state).map(|entries| {
                    entries.map(|e| e.map(|e| e.file_name())).collect::<Vec<_>>()
                }),
                self.dir.join("exists").exists(),
                self.calls(),
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn create_args() -> Vec<String> {
    ["create", "--name", "os-reused-name", "--label", "openswarm.owner=ours"]
        .map(String::from)
        .to_vec()
}

#[tokio::test]
async fn name_conflict_never_stops_or_removes_the_foreign_container() {
    let f = Fixture::new("conflict");
    std::fs::write(f.dir.join("owner"), "foreign").unwrap();
    std::fs::write(f.dir.join("exists"), "").unwrap();
    let error = f.sandbox().create(&create_args()).await.unwrap_err();
    assert!(format!("{error:#}").contains("name already in use"));
    assert!(f.dir.join("exists").exists());
    assert!(!f.calls().lines().any(|l| l.starts_with("stop ") || l.starts_with("rm ")));
}

#[tokio::test]
async fn ambiguous_create_is_reconciled_by_owner_and_removed_by_immutable_id() {
    for scenario in ["create-timeout", "create-failure"] {
        let f = Fixture::new(scenario);
        let error = f.sandbox().create(&create_args()).await.unwrap_err();
        assert!(format!("{error:#}").contains(if scenario == "create-timeout" {
            "outcome is unknown"
        } else {
            "reply lost"
        }));
        assert!(!f.dir.join("exists").exists());
        assert!(f.calls().contains(&format!("rm --force {ID}")));
        assert!(!f.calls().lines().any(|l| l.starts_with("start ")));
    }
}

#[tokio::test]
async fn ambiguous_start_cleans_the_owned_container() {
    let f = Fixture::new("start-timeout");
    let mut sb = f.sandbox();
    sb.create(&create_args()).await.unwrap();
    assert_eq!(sb.id(), ID);
    let error = sb.start_container().await.unwrap_err();
    assert!(format!("{error:#}").contains("docker start outcome is unknown"));
    assert!(!f.dir.join("exists").exists());
    assert!(!f.dir.join("running").exists());
    assert!(f.calls().contains(&format!("start {ID}")));
}

#[tokio::test]
async fn stop_timeout_still_forces_removal_and_remove_timeout_checks_absence() {
    for scenario in ["stop-timeout", "remove-timeout"] {
        let f = Fixture::new(scenario);
        let mut sb = f.sandbox();
        sb.create(&create_args()).await.unwrap();
        sb.start_container().await.unwrap();
        let proof = sb.teardown(Duration::ZERO).await.unwrap();
        assert_eq!(proof.sandbox, ID);
        assert!(!f.dir.join("exists").exists());
        assert!(f.calls().contains(&format!("rm --force {ID}")));
        assert!(proof
            .checks
            .iter()
            .any(|c| c == &format!("docker inspect {ID}: No such container")));
    }
}

#[tokio::test]
async fn replacing_the_name_after_create_cannot_redirect_removal() {
    let f = Fixture::new("ok");
    let mut sb = f.sandbox();
    sb.create(&create_args()).await.unwrap();
    sb.name = "foreign-replacement".into();
    sb.teardown(Duration::ZERO).await.unwrap();
    assert!(!f.calls().contains("foreign-replacement"));
}

#[test]
fn readback_rejects_missing_or_relaxed_limits_and_security_options() {
    let a = AgentSandbox {
        run: "r".into(),
        agent: "local/a".into(),
        edge: EdgeAddr::Unix("/edge/edge.sock".into()),
        facts: "/facts/facts.sock".into(),
        cpus: 1,
        memory_mib: 512,
        settings: Default::default(),
        image: PreparedImage {
            reference: "sha256:image".into(),
            digest: "sha256:image".into(),
            digest_of: "image-id",
            index_digest: None,
            runtime: "fake".into(),
        },
    };
    let tmpfs: serde_json::Map<String, Value> =
        tmpfs_mounts(&a).unwrap().into_iter().map(|(p, v)| (p.into(), json!(v))).collect();
    let good = json!({
        "Image": "sha256:image",
        "Config": {"User":"0", "Entrypoint":["/usr/local/bin/swarm-init"]},
        "HostConfig": {
            "NetworkMode":"none", "ReadonlyRootfs":true, "Privileged":false,
            "CapDrop":["ALL"], "CapAdd":CAPS, "SecurityOpt":["no-new-privileges"],
            "LogConfig":{"Type":"local","Config":{"max-size":"1m","max-file":"1","compress":"false"}},
            "Memory":536870912, "MemorySwap":536870912, "PidsLimit":320, "NanoCpus":1000000000u64,
            "CgroupnsMode":"private", "PidMode":"", "IpcMode":"private", "UTSMode":"", "Tmpfs":tmpfs
        },
        "Mounts":[
            {"Type":"bind", "Source":"/edge/edge.sock", "Destination":"/run/openswarm-edge/edge.sock", "RW":false}
        ]
    });
    let verify = |v: &Value| verify_config(v, &a, Path::new("/edge/edge.sock"));
    verify(&good).unwrap();
    for key in ["Memory", "MemorySwap", "PidsLimit", "NanoCpus"] {
        for wrong in [Value::Null, json!(0), json!(-1), json!(999999999999u64)] {
            let mut v = good.clone();
            v["HostConfig"][key] = wrong;
            assert!(verify(&v).is_err(), "{key}");
        }
    }
    for (key, wrong) in [
        ("SecurityOpt", json!(["no-new-privileges", "seccomp=unconfined"])),
        ("CgroupnsMode", json!("host")),
        ("PidMode", json!("host")),
        ("IpcMode", json!("host")),
        ("UTSMode", json!("host")),
        ("Tmpfs", json!({})),
    ] {
        let mut v = good.clone();
        v["HostConfig"][key] = wrong;
        assert!(verify(&v).is_err(), "{key}");
    }
    for options in [
        Value::Null,
        json!("rw,size=64m,mode=0777"),
        json!("rw,nosuid,nodev,noexec,size=64m,mode=0700,uid=1000,gid=1000"),
        json!("rw,nosuid,nodev,noexec,size=128m,mode=0700,uid=0,gid=0"),
    ] {
        let mut v = good.clone();
        v["HostConfig"]["Tmpfs"][openswarm_proto::GUEST_RUN_DIR] = options;
        assert!(verify(&v).is_err(), "private facts tmpfs changed");
    }
    for log in [
        Value::Null,
        json!({"Type":"none","Config":{}}),
        json!({"Type":"json-file","Config":{"max-size":"1m","max-file":"1","compress":"false"}}),
        json!({"Type":"local","Config":{}}),
        json!({"Type":"local","Config":{"max-size":"10m","max-file":"1","compress":"false"}}),
        json!({"Type":"local","Config":{"max-size":"1m","max-file":"2","compress":"false"}}),
        // Absent compress defaults to true, which Docker refuses with a single retained file.
        json!({"Type":"local","Config":{"max-size":"1m","max-file":"1"}}),
        json!({"Type":"local","Config":{"max-size":"1m","max-file":"1","compress":"true"}}),
    ] {
        let mut v = good.clone();
        v["HostConfig"]["LogConfig"] = log;
        assert!(verify(&v).is_err(), "diagnostic logging configuration changed");
    }
}

#[tokio::test]
async fn recovery_skips_active_claims_then_reclaims_abandoned_immutable_id() {
    let f = Fixture::new("ok");
    let state = f.dir.join("state");
    let mut sb = f.sandbox();
    sb.owner = "b".repeat(64);
    sb.claim = Some(
        PendingClaim::create(&state, &sb.owner, &sb.name, &sb.cli.endpoint, &sb.cli.daemon_id)
            .unwrap(),
    );
    let mut args = create_args();
    *args.last_mut().unwrap() = format!("openswarm.owner={}", sb.owner);
    sb.create(&args).await.unwrap();
    let cli = sb.cli.clone();
    assert!(reconcile_on(cli.clone(), &state).await.unwrap().is_empty());
    assert!(f.dir.join("exists").exists(), "a live controller retains its container");
    drop(sb);
    let proofs = f.recover(cli, &state).await.unwrap();
    assert_eq!(proofs.len(), 1);
    assert_eq!(proofs[0].sandbox, ID);
    assert!(!f.dir.join("exists").exists());
    assert_eq!(std::fs::read_dir(state).unwrap().count(), 0);
}

#[tokio::test]
async fn daemon_replacement_cannot_turn_an_owned_container_into_an_absence_proof() {
    for during_inspect in [false, true] {
        let f = Fixture::new("ok");
        let state = f.dir.join("state");
        let mut sb = f.sandbox();
        sb.owner = "d".repeat(64);
        sb.claim = Some(
            PendingClaim::create(&state, &sb.owner, &sb.name, &sb.cli.endpoint, &sb.cli.daemon_id)
                .unwrap(),
        );
        let mut args = create_args();
        *args.last_mut().unwrap() = format!("openswarm.owner={}", sb.owner);
        sb.create(&args).await.unwrap();
        if during_inspect {
            std::fs::write(f.dir.join("scenario"), "switch-on-inspect").unwrap();
        } else {
            std::fs::write(f.dir.join("daemon-id"), "daemon-b").unwrap();
        }
        let error = sb.teardown(Duration::ZERO).await.unwrap_err();
        assert!(format!("{error:#}").contains("daemon identity changed"));
        assert!(state.join(format!("{}.json", sb.owner)).exists());
        assert!(f.dir.join("exists").exists());
        assert!(!f.calls().lines().any(|l| l.starts_with("stop ") || l.starts_with("rm ")));
        std::fs::write(f.dir.join("scenario"), "ok").unwrap();
        std::fs::write(f.dir.join("daemon-id"), "daemon-a").unwrap();
        sb.teardown(Duration::ZERO).await.unwrap();
    }
}

#[tokio::test]
async fn daemon_replacement_before_create_discards_only_the_unissued_claim() {
    let f = Fixture::new("ok");
    let state = f.dir.join("state");
    let mut sb = f.sandbox();
    sb.owner = "f".repeat(64);
    sb.claim = Some(
        PendingClaim::create(&state, &sb.owner, &sb.name, &sb.cli.endpoint, &sb.cli.daemon_id)
            .unwrap(),
    );
    std::fs::write(f.dir.join("daemon-id"), "daemon-b").unwrap();
    assert!(sb
        .create(&create_args())
        .await
        .unwrap_err()
        .to_string()
        .contains("daemon identity changed"));
    assert_eq!(std::fs::read_dir(state).unwrap().count(), 0);
    assert!(!f
        .calls()
        .lines()
        .any(|l| l.starts_with("create ") || l.starts_with("stop ") || l.starts_with("rm ")));
}

#[tokio::test]
async fn recovery_binds_the_recorded_daemon_even_at_the_same_endpoint() {
    let f = Fixture::new("ok");
    let state = f.dir.join("state");
    let mut sb = f.sandbox();
    sb.owner = "e".repeat(64);
    let record_path = state.join(format!("{}.json", sb.owner));
    sb.claim = Some(
        PendingClaim::create(&state, &sb.owner, &sb.name, &sb.cli.endpoint, &sb.cli.daemon_id)
            .unwrap(),
    );
    let mut args = create_args();
    *args.last_mut().unwrap() = format!("openswarm.owner={}", sb.owner);
    sb.create(&args).await.unwrap();
    drop(sb);
    let mut replacement = f.sandbox().cli;
    Arc::get_mut(&mut replacement).unwrap().daemon_id = "daemon-b".into();
    std::fs::write(f.dir.join("daemon-id"), "daemon-b").unwrap();
    let error = f.recover(replacement, &state).await.unwrap_err();
    assert!(format!("{error:#}").contains("different daemon"));
    assert!(record_path.exists());
    assert!(f.dir.join("exists").exists());
    assert!(!f.calls().lines().any(|l| l.starts_with("stop ") || l.starts_with("rm ")));
    std::fs::write(f.dir.join("daemon-id"), "daemon-a").unwrap();
    assert_eq!(f.recover(f.sandbox().cli, &state).await.unwrap().len(), 1);
    assert!(!record_path.exists());
}

#[tokio::test]
async fn unknown_create_stays_recorded_until_owned_container_appears() {
    let f = Fixture::new("ok");
    let state = f.dir.join("state");
    let sb = f.sandbox();
    let owner = "c".repeat(64);
    drop(
        PendingClaim::create(&state, &owner, &sb.name, &sb.cli.endpoint, &sb.cli.daemon_id)
            .unwrap(),
    );
    let error = f.recover(sb.cli.clone(), &state).await.unwrap_err();
    assert!(format!("{error:#}").contains("create completion is unconfirmed"), "{error:#}");
    assert!(state.join(format!("{owner}.json")).exists());
    std::fs::write(f.dir.join("owner"), owner).unwrap();
    std::fs::write(f.dir.join("exists"), "").unwrap();
    let proofs = f.recover(sb.cli.clone(), &state).await.unwrap();
    assert_eq!(proofs.len(), 1);
    assert!(!f.dir.join("exists").exists());
    assert_eq!(std::fs::read_dir(state).unwrap().count(), 0);
}

#[tokio::test]
async fn nonzero_create_exit_retains_claim_until_late_container_is_reclaimed() {
    let f = Fixture::new("create-late-failure");
    let state = f.dir.join("state");
    let mut sb = f.sandbox();
    sb.owner = "d".repeat(64);
    sb.claim = Some(
        PendingClaim::create(&state, &sb.owner, &sb.name, &sb.cli.endpoint, &sb.cli.daemon_id)
            .unwrap(),
    );
    let record = state.join(format!("{}.json", sb.owner));
    let mut args = create_args();
    *args.last_mut().unwrap() = format!("openswarm.owner={}", sb.owner);
    let error = sb.create(&args).await.unwrap_err();
    assert!(format!("{error:#}").contains("reply lost before create became visible"));
    assert!(format!("{error:#}").contains("create completion is unconfirmed"));
    assert!(record.exists(), "a failed CLI response cannot erase an ambiguous request");
    assert!(!f.dir.join("exists").exists());
    let cli = sb.cli.clone();
    drop(sb);
    assert!(f.recover(cli.clone(), &state).await.is_err());
    assert!(record.exists());
    // The daemon completes its already submitted request after the CLI and controller ended.
    std::fs::write(f.dir.join("exists"), "").unwrap();
    let proof = f.recover(cli, &state).await.unwrap();
    assert_eq!(proof.len(), 1);
    assert_eq!(proof[0].sandbox, ID);
    assert!(!record.exists());
    assert!(!f.dir.join("exists").exists());
    assert!(!f.calls().lines().any(|line| line.starts_with("start ")));
}

#[test]
fn log_export_preserves_bytes_and_refuses_gaps_missing_streams_and_links() {
    let f = Fixture::new("ok");
    let dir = f.dir.join("logs");
    let mut sink = LogSink::new(&dir).unwrap();
    sink.chunk(LogChunk {
        episode: 1,
        stream: "stdout".into(),
        offset: 0,
        data: vec![0, 255, b'\n'],
    })
    .unwrap();
    assert!(sink
        .chunk(LogChunk { episode: 1, stream: "stdout".into(), offset: 9, data: vec![1] })
        .is_err());
    sink.chunk(LogChunk { episode: 1, stream: "stderr".into(), offset: 0, data: vec![] }).unwrap();
    sink.finish().unwrap();
    assert_eq!(std::fs::read(dir.join("1/stdout")).unwrap(), [0, 255, b'\n']);
    let mut missing = LogSink::new(&f.dir.join("missing")).unwrap();
    missing
        .chunk(LogChunk { episode: 1, stream: "stdout".into(), offset: 0, data: vec![] })
        .unwrap();
    assert!(missing.finish().is_err());
    let dir = f.dir.join("links");
    let mut links = LogSink::new(&dir).unwrap();
    std::os::unix::fs::symlink(&f.dir, dir.join("1")).unwrap();
    assert!(links
        .chunk(LogChunk { episode: 1, stream: "stdout".into(), offset: 0, data: vec![1] })
        .is_err());
}

#[tokio::test]
async fn log_export_requires_a_successful_trusted_helper() {
    for scenario in ["ok", "export-failure"] {
        let f = Fixture::new(scenario);
        std::fs::write(
            f.dir.join("export"),
            concat!(
                "{\"episode\":1,\"stream\":\"stdout\",\"offset\":0,\"data\":[0,255]}\n",
                "{\"episode\":1,\"stream\":\"stderr\",\"offset\":0,\"data\":[]}\n"
            ),
        )
        .unwrap();
        let mut sb = f.sandbox();
        sb.create(&create_args()).await.unwrap();
        let result = sb.collect_logs(&f.dir.join("exported")).await;
        assert_eq!(result.is_ok(), scenario == "ok", "{result:?}");
        let init_log = std::fs::read_to_string(f.dir.join("exported.init.log")).unwrap();
        assert!(init_log.contains("fixture init stderr"));
        assert!(init_log.contains("fixture init stdout"));
        let calls = f.calls();
        assert!(calls.find("logs ").unwrap() < calls.find("exec ").unwrap());
        if scenario == "ok" {
            assert_eq!(std::fs::read(f.dir.join("exported/1/stdout")).unwrap(), [0, 255]);
        }
        sb.teardown(Duration::ZERO).await.unwrap();
    }
}

#[test]
fn init_diagnostics_are_bounded_private_and_never_follow_links() {
    let f = Fixture::new("ok");
    // Real run roots are private; the fixture's default mkdir respects the test process umask.
    std::fs::set_permissions(&f.dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    let destination = f.dir.join("agent");
    save_init_log(&destination, &"o".repeat(2 * 1024 * 1024), "startup refused").unwrap();
    let p = f.dir.join("agent.init.log");
    let bytes = std::fs::read(&p).unwrap();
    assert_eq!(bytes.len(), 1024 * 1024);
    assert!(bytes.starts_with(b"[stderr]\nstartup refused"));
    assert!(bytes.ends_with(b"bound]\n"));
    assert_eq!(std::fs::metadata(&p).unwrap().permissions().mode() & 0o777, 0o600);
    let target = f.dir.join("target");
    std::fs::write(&target, b"keep").unwrap();
    std::os::unix::fs::symlink(&target, f.dir.join("other.init.log")).unwrap();
    assert!(save_init_log(&f.dir.join("other"), "x", "y").is_err());
    assert_eq!(std::fs::read(&target).unwrap(), b"keep");
}
