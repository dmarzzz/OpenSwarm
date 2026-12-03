//! The collector on a native host's layout (LIVE_API N1 to N5): `live/` and the coverage document
//! are built from the approved projections under `public/` alone, nothing private beside them is
//! opened, and the outputs are group-readable for a provider running as another user.
//!
//! **The fixture** `tests/fixtures/native-echo-1/public` is the `public/` directory of one native
//! run (`native1`: one nanocodex agent on echo, a mock gateway, recorded on a DigitalOcean host on
//! 2026-10-13 before the producers published anything), derived from the viewer's mirror of its
//! record by `tests/fixtures/native_public.py`, which also says what each file holds and that the
//! receipts' wall clock is synthesized. The mirror carried no `edge/access.jsonl` and no
//! `world/stats.jsonl`, so the fixture has no `public/access.jsonl` and no
//! `public/world/stats.jsonl`: the coverage document must list both as missing. **The golden
//! counts** in `tests/fixtures/native-echo-1.counts.json` are what this implementation builds;
//! `OSW_BLESS=1` rewrites them.

use std::{
    collections::BTreeMap,
    fs,
    os::unix::fs::PermissionsExt as _,
    path::{Path, PathBuf},
    time::Duration,
};

use openswarm_collector::{
    collector::{set_group_readable, COVERAGE, LIVE_DIR, ROW, SNAPSHOT, STREAM},
    event::Event,
    Archive, End,
};
use serde_json::Value;

mod common;

const FIXTURE: &str = "native-echo-1";
/// The fixture's run digest: `files_digest` over its seal's file table, computed independently
/// with `hashlib` over the sorted `<name>\t<sha256>\n` lines (#8 A8).
const ECHO_DIGEST: &str = "sha256:b9dab0fa52240bf1e08e9db002eac75bc5ffd2f5d03c77dd4c95d146c591fce2";
/// Its rid: no plan rid, so `imp-` and the digest's hex (LIVE_API §3).
const ECHO_RID: &str = "imp-b9dab0fa52240bf1e08e9db002eac75bc5ffd2f5d03c77dd4c95d146c591fce2";
/// What a private record beside `public/` holds: bytes that must never reach an output.
const SENTINEL: &str = "PRIVATE-SENTINEL local/agent-9 /var/lib/openswarm/native1/secrets/tag.edge";
/// The private records a native run keeps beside `public/`, as the viewer's mirror shows them
/// (`run-record.md`), plus the development layout's root files, which a native run never has.
const PRIVATE: [&str; 11] = [
    "witness/inputs.jsonl",
    "witness/events.jsonl",
    "witness/final.json",
    "witness/replay.json",
    "evidence/receipts/event-000000000000.json",
    "gateway/spend.jsonl",
    "edge/access.jsonl",
    "manifest.json",
    "inputs.jsonl",
    "events.jsonl",
    "facts.jsonl",
];

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

fn scratch(test: &str) -> (PathBuf, PathBuf) {
    let root = std::env::temp_dir().join(format!("osw-native-{test}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let run = root.join(FIXTURE);
    fs::create_dir_all(&run).unwrap();
    (root, run)
}

fn copy_tree(src: &Path, dst: &Path) {
    fs::create_dir_all(dst).unwrap();
    for e in fs::read_dir(src).unwrap() {
        let e = e.unwrap();
        let to = dst.join(e.file_name());
        if e.file_type().unwrap().is_dir() {
            copy_tree(&e.path(), &to);
        } else {
            fs::copy(e.path(), &to).unwrap();
        }
    }
}

/// Plant the private records a native run keeps beside `public/`, each unreadable (mode 0): a
/// collector that opened one would fail its step, and one that copied one would leak the sentinel.
fn plant_private(run: &Path) {
    for rel in PRIVATE {
        let p = run.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, format!("{{\"k\":\"act\",\"seq\":1,\"t\":1,\"agent\":\"{SENTINEL}\"}}\n"))
            .unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o000)).unwrap();
    }
}

fn read_stream(run: &Path) -> Vec<Event> {
    fs::read_to_string(run.join(LIVE_DIR).join(STREAM))
        .unwrap()
        .lines()
        .map(|l| Event::from_json(&serde_json::from_str(l).unwrap()).unwrap())
        .collect()
}

fn kinds(events: &[Event]) -> BTreeMap<String, u64> {
    let mut c = BTreeMap::new();
    for e in events {
        *c.entry(e.kind.clone()).or_default() += 1;
    }
    c
}

fn read_json(p: &Path) -> Value {
    serde_json::from_slice(&fs::read(p).unwrap()).unwrap()
}

#[test]
fn live_and_coverage_are_built_from_public_alone() {
    set_group_readable(true);
    let (root, run) = scratch("public");
    copy_tree(&fixtures().join(FIXTURE).join("public"), &run.join("public"));
    plant_private(&run);
    let ran =
        openswarm_collector::run(&run, None, true, Duration::from_secs(5), Archive::Plan).unwrap();
    assert_eq!(ran.end, Some(End::Sealed), "a sealed native run is built in one `--once` pass");

    // the golden kind counts
    let events = read_stream(&run);
    let got = kinds(&events);
    let golden = fixtures().join(format!("{FIXTURE}.counts.json"));
    if std::env::var_os("OSW_BLESS").is_some() {
        fs::write(&golden, serde_json::to_string_pretty(&got).unwrap() + "\n").unwrap();
    }
    let want: BTreeMap<String, u64> = serde_json::from_slice(&fs::read(&golden).unwrap()).unwrap();
    assert_eq!(got, want, "kind counts differ from {}", golden.display());

    // nothing private reached any output. The sentinels are mode 0: a JSONL tail that opened one
    // would have failed the step above; a document read (`read_json`) swallows EACCES, so for the
    // documents the proof is the outputs below plus `Source::path`, the one table of what the
    // collector opens per layout (no private file has a native path)
    for f in [STREAM, ROW, SNAPSHOT, COVERAGE] {
        let text = fs::read_to_string(run.join(LIVE_DIR).join(f)).unwrap();
        for bad in ["PRIVATE-SENTINEL", "local/", "/var/lib", "agent-9", "secrets"] {
            assert!(!text.contains(bad), "{f} contains {bad}");
        }
    }

    // the coverage matrix: every expected source present or listed as missing
    let cov = read_json(&run.join(LIVE_DIR).join(COVERAGE));
    assert_eq!(cov["schema"], "openswarm.coverage/1");
    assert_eq!((cov["layout"].as_str(), cov["sealed"].as_bool()), (Some("native"), Some(true)));
    assert_eq!(cov["plan"]["present"], true);
    assert_eq!(
        cov["missing"],
        serde_json::json!(["public/world/stats.jsonl", "public/access.jsonl", "live/perf/"]),
        "{cov}"
    );
    let lines: BTreeMap<&str, (bool, u64)> = cov["sources"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| {
            (
                s["source"].as_str().unwrap(),
                (s["present"].as_bool().unwrap(), s["lines"].as_u64().unwrap()),
            )
        })
        .collect();
    assert_eq!(lines["lifecycle"], (true, 124));
    assert_eq!(lines["inputs"], (true, 4));
    assert_eq!(lines["events"], (true, 6));
    assert_eq!(lines["calls"], (true, 6));
    assert_eq!(lines["final"], (true, 1));
    assert_eq!(lines["manifest"], (true, 1));
    assert_eq!(lines["access"], (false, 0));
    assert_eq!(lines["stats"], (false, 0));
    assert!(
        !lines.contains_key("spend") && !lines.contains_key("facts"),
        "no private source is expected: {lines:?}"
    );

    // what the native projections say
    let by_kind = |k: &str| events.iter().filter(|e| e.kind == k).collect::<Vec<_>>();
    let sealed = by_kind("run.sealed");
    assert_eq!(sealed.len(), 1);
    assert_eq!(sealed[0].data["verdict"], serde_json::json!({"match": true, "by": "witness"}));
    assert_eq!(sealed[0].data["ok"], true);
    let acts = by_kind("world.act");
    assert_eq!(acts.len(), 2);
    assert!(
        acts.iter().all(|a| a.data.get("preview").is_none() && a.data["verb"] == "ping"),
        "{acts:?}"
    );
    assert!(acts.iter().all(|a| a.agent.as_deref() == Some("agent-1") && a.slot == Some(1)));
    let calls = by_kind("model.call");
    assert_eq!(calls.len(), 6);
    assert!(calls.iter().all(|c| c.data["phase"] == "settled"), "{calls:?}");
    assert_eq!(calls[0].src["req"], "agent-1-9");
    assert_eq!(calls[0].src["call"], 2);
    let vm: Vec<&str> =
        by_kind("vm.state").iter().map(|e| e.data["state"].as_str().unwrap()).collect();
    assert_eq!(vm, ["starting", "booted", "running", "ready", "stopped"], "{vm:?}");
    let svc: Vec<(String, String)> = by_kind("svc.state")
        .iter()
        .map(|e| (e.data["svc"].as_str().unwrap().into(), e.data["state"].as_str().unwrap().into()))
        .collect();
    // the receipts' order: the replay guest starts before the live world's VM is stopped
    assert_eq!(
        svc,
        [("world", "up"), ("replay", "up"), ("world", "exited"), ("replay", "exited")]
            .map(|(a, b)| (a.to_string(), b.to_string()))
    );
    let probes = by_kind("probe");
    assert!(probes.len() > 20 && probes.iter().all(|p| p.agent.as_deref() == Some("agent-1")));
    assert!(by_kind("agent.log").is_empty(), "no guest text on native");
    let row = read_json(&run.join(LIVE_DIR).join(ROW));
    // no plan rid: the seal's file table names the run, by the development rule (#8 A8)
    assert_eq!(
        (row["rid"].as_str(), row["state"].as_str()),
        (Some(ECHO_RID), Some("sealed")),
        "{row}"
    );
    assert_eq!(row["digest"], ECHO_DIGEST);
    assert_eq!(sealed[0].data["digest"], ECHO_DIGEST);
    // the sealed row's raw token totals are the sum over `public/calls.jsonl` (LIVE_API §3.2)
    let (tin, tout) = fs::read_to_string(run.join("public/calls.jsonl")).unwrap().lines().fold(
        (0, 0),
        |(i, o), l| {
            let v: Value = serde_json::from_str(l).unwrap();
            (i + v["input_tokens"].as_i64().unwrap(), o + v["output_tokens"].as_i64().unwrap())
        },
    );
    assert!(tin > 0 && tout > 0);
    assert_eq!(
        (row["calls"].as_i64(), row["tokensIn"].as_i64(), row["tokensOut"].as_i64()),
        (Some(6), Some(tin), Some(tout))
    );

    // group-readable for the provider (LIVE_API N5)
    let mode = |p: PathBuf| fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(run.join(LIVE_DIR)), 0o750);
    for f in [STREAM, ROW, SNAPSHOT, COVERAGE] {
        assert_eq!(mode(run.join(LIVE_DIR).join(f)), 0o640, "{f}");
    }
    for rel in PRIVATE {
        fs::set_permissions(run.join(rel), fs::Permissions::from_mode(0o600)).unwrap();
    }
    fs::remove_dir_all(&root).unwrap();
}

/// A native run that has not sealed yet: `--once` builds what the projections hold so far and the
/// coverage says it is not sealed; nothing about the missing seal is an error.
#[test]
fn an_unsealed_native_run_is_polled_once_with_partial_coverage() {
    let (root, run) = scratch("unsealed");
    copy_tree(&fixtures().join(FIXTURE).join("public"), &run.join("public"));
    fs::remove_file(run.join("public/seal.json")).unwrap();
    let ran =
        openswarm_collector::run(&run, None, true, Duration::from_secs(5), Archive::Plan).unwrap();
    assert_eq!(ran.end, None);
    let cov = read_json(&run.join(LIVE_DIR).join(COVERAGE));
    assert_eq!(cov["sealed"], false);
    assert!(cov["missing"].as_array().unwrap().iter().any(|m| m == "public/seal.json"), "{cov}");
    assert!(ran.seq > 0, "the plan and the lines held before the hold window are streamed");
    fs::remove_dir_all(&root).unwrap();
}

/// ADR-0006, #8 A2 and A3 on the native layout: with archiving on, the bundle's `record/` holds
/// the `public/` projections and nothing planted beside them, its verifier copy is
/// `verify/seal.json`, `coverage.json` is a member, `bundle.json` says `layout: native`, and the
/// file and its directory are group-readable (0640, 0750) for the provider's user.
#[test]
fn the_native_bundle_holds_public_only_and_is_group_readable() {
    use openswarm_collector::{bundle, tar};
    set_group_readable(true);
    let (root, run) = scratch("bundle");
    copy_tree(&fixtures().join(FIXTURE).join("public"), &run.join("public"));
    plant_private(&run);
    // a reserved member lives under public/ on a native run; one planted at the root is private
    fs::write(run.join("benchmark.json"), format!("{{\"trial\":\"{SENTINEL}\"}}\n")).unwrap();
    fs::write(
        run.join("public/benchmark.json"),
        "{\"schema\":\"openswarm.benchmark/1\",\"trial\":\"t-1\"}\n",
    )
    .unwrap();
    // the world state record (#8 A12): the world server writes it beside the other projections
    let state = serde_json::json!({"counts": {"agent-1": 0}});
    let state_line = serde_json::json!({
        "n": 0, "kind": "snapshot", "t": 1_760_000_000_000_i64, "g": 0, "state": state,
        "digest": openswarm_proto::state_digest(&state), "point": "open",
    });
    fs::write(run.join("public/world/state.jsonl"), format!("{state_line}\n")).unwrap();
    let ran = openswarm_collector::run(
        &run,
        None,
        true,
        Duration::from_secs(5),
        Archive::On(bundle::Options::default()),
    )
    .unwrap();
    let path = ran.bundle.expect("a bundle");
    assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o640);
    assert_eq!(fs::metadata(path.parent().unwrap()).unwrap().permissions().mode() & 0o777, 0o750);
    let tar_bytes = bundle::read_tar(&path).unwrap();
    let text = String::from_utf8_lossy(&tar_bytes);
    for bad in ["PRIVATE-SENTINEL", "agent-9", "/var/lib/openswarm/native1/secrets"] {
        assert!(!text.contains(bad), "{bad} reached the bundle");
    }
    let members = tar::untar(&tar_bytes).unwrap();
    let names: Vec<&str> = members.iter().map(|(n, _)| n.as_str()).collect();
    for want in [
        "record/public/plan.json",
        "record/public/lifecycle.jsonl",
        "record/public/seal.json",
        "record/public/world/events.jsonl",
        "record/public/world/final.json",
        "record/public/world/state.jsonl",
        "state.jsonl",
        "verify/seal.json",
        "coverage.json",
    ] {
        assert!(names.contains(&want), "{want} in {names:?}");
    }
    assert!(
        !names.iter().any(|n| n.starts_with("record/") && !n.starts_with("record/public/")),
        "a dev-root record on a native run: {names:?}"
    );
    assert!(!names.contains(&"verify/replay.json") && !names.contains(&"calls/bodies.jsonl"));
    assert_eq!(
        members.iter().find(|(n, _)| n == "benchmark.json").map(|(_, b)| b.clone()),
        Some(fs::read(run.join("public/benchmark.json")).unwrap()),
        "the reserved member comes from public/, never from the root"
    );
    assert_eq!(
        members.iter().find(|(n, _)| n == "state.jsonl").map(|(_, b)| b.clone()),
        Some(fs::read(run.join("public/world/state.jsonl")).unwrap()),
        "the state record's reserved member is public/world/state.jsonl"
    );
    let table: Value = serde_json::from_slice(&members.last().unwrap().1).unwrap();
    assert_eq!(
        (table["schema"].as_str(), table["layout"].as_str()),
        (Some("openswarm.bundle/2"), Some("native"))
    );
    assert_eq!(table["members"][0]["schema"], "openswarm.plan/1");
    // the receipts are held once, as the helper's projection, and the table says where (#8 A6)
    assert_eq!(table["receipts"], bundle::RECEIPTS_MEMBER);
    assert_eq!(
        names.iter().filter(|n| n.contains("lifecycle") || n.contains("receipts")).count(),
        1,
        "{names:?}"
    );
    let seal_entry = table["members"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["name"] == "verify/seal.json")
        .unwrap();
    assert_eq!(seal_entry["schema"], "openswarm.seal/1");
    let seal: Value = read_json(&run.join("public/seal.json"));
    assert_eq!(table["records"], seal["files"], "the seal's file table is the record table");
    assert_eq!(table["digest"], ECHO_DIGEST);
    assert_eq!(
        members.iter().find(|(n, _)| n == "verify/seal.json").unwrap().1,
        fs::read(run.join("public/seal.json")).unwrap()
    );
    fs::remove_dir_all(&root).unwrap();
}

/// E2E-1's defect: on a native host the collector unit's root is read-only and only `live/` and
/// `archive/` are writable, both pre-created by registration; the plan's `archive.enabled` alone
/// (no `--archive` flag, `Archive::Plan`) must produce the bundle there, group-readable, and
/// `coverage.json` must say so. Without a writable `archive/` the failure is written down in
/// `coverage.json` and the run stays sealed.
#[test]
fn the_native_bundle_lands_in_a_pre_created_archive_dir_under_a_read_only_root() {
    use openswarm_collector::{bundle, source};
    set_group_readable(true);
    let (root, run) = scratch("readonly");
    copy_tree(&fixtures().join(FIXTURE).join("public"), &run.join("public"));
    let mut plan = read_json(&run.join("public/plan.json"));
    plan["archive"] =
        serde_json::json!({"enabled": true, "bodies": true, "url": "https://a.example/v1"});
    fs::write(run.join("public/plan.json"), plan.to_string()).unwrap();
    // registration's directories, then a root nothing may write to (ProtectSystem=strict)
    fs::create_dir(run.join("live")).unwrap();
    fs::set_permissions(run.join("live"), fs::Permissions::from_mode(0o750)).unwrap();
    fs::create_dir(run.join("archive")).unwrap();
    fs::set_permissions(run.join("archive"), fs::Permissions::from_mode(0o750)).unwrap();
    fs::set_permissions(&run, fs::Permissions::from_mode(0o555)).unwrap();
    let ran =
        openswarm_collector::run(&run, None, true, Duration::from_secs(5), Archive::Plan).unwrap();
    assert_eq!(ran.end, Some(End::Sealed));
    let path = ran.bundle.expect("the plan's archive block alone produces the bundle");
    assert_eq!(path, bundle::path(&run));
    assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o640);
    let coverage = read_json(&run.join(LIVE_DIR).join(COVERAGE));
    assert_eq!(coverage["archive"]["state"], "written");
    assert_eq!(
        coverage["archive"]["sha256"].as_str().map(|s| s.starts_with("sha256:")),
        Some(true)
    );
    assert!(coverage["archive"]["size"].as_u64().unwrap() > 0);
    // what the writer touched: nothing outside live/ and archive/ (the root is read-only, so a
    // stray write would have failed the step above); no temporary file remains
    let leftovers: Vec<_> =
        fs::read_dir(run.join("archive")).unwrap().map(|e| e.unwrap().file_name()).collect();
    assert_eq!(leftovers, vec![std::ffi::OsString::from("bundle.tar.zst")]);
    assert_eq!(source::Layout::of(&run), source::Layout::Native);
    fs::set_permissions(&run, fs::Permissions::from_mode(0o755)).unwrap();
    fs::remove_dir_all(&root).unwrap();

    // no archive/ to write into: the failure is in coverage.json and printed, never silent
    let (root, run) = scratch("readonly-noarchive");
    copy_tree(&fixtures().join(FIXTURE).join("public"), &run.join("public"));
    fs::write(run.join("public/plan.json"), plan.to_string()).unwrap();
    fs::create_dir(run.join("live")).unwrap();
    fs::set_permissions(&run, fs::Permissions::from_mode(0o555)).unwrap();
    let ran =
        openswarm_collector::run(&run, None, true, Duration::from_secs(5), Archive::Plan).unwrap();
    assert_eq!((ran.end, ran.bundle.is_none()), (Some(End::Sealed), true));
    let coverage = read_json(&run.join(LIVE_DIR).join(COVERAGE));
    assert_eq!(coverage["archive"]["state"], "failed");
    let why = coverage["archive"]["error"].as_str().unwrap();
    assert!(
        why.to_lowercase().contains("permission") || why.to_lowercase().contains("read-only"),
        "{why}"
    );
    fs::set_permissions(&run, fs::Permissions::from_mode(0o755)).unwrap();
    fs::remove_dir_all(&root).unwrap();
}

/// #8 6229154631, "private native root perf data copied into the archive": a readable
/// development-root record beside `public/` (`spend.jsonl`, `bodies.jsonl`, as a native host's
/// root may hold) never feeds `live/perf/` or `live/calls/`, so it never reaches the bundle's
/// `perf/` or `calls/`; `coverage.json` lists `perf/` as missing, and a run whose plan records
/// bodies but whose gateway published no `public/bodies.jsonl` has no `live/calls/`, as a
/// development run without `bodies.jsonl` has none.
#[test]
fn private_native_root_perf_data_is_never_copied_into_the_archive() {
    use openswarm_collector::{bundle, tar};
    set_group_readable(true);
    let (root, run) = scratch("root-perf");
    copy_tree(&fixtures().join(FIXTURE).join("public"), &run.join("public"));
    let mut plan = read_json(&run.join("public/plan.json"));
    plan["gateway"]["recordBodies"] = true.into();
    fs::write(run.join("public/plan.json"), plan.to_string()).unwrap();
    let private = "PRIVATE-ROOT-REQ";
    fs::write(
        run.join("spend.jsonl"),
        format!(
            "{{\"at_ms\":1791949195871,\"agent\":\"local/agent-1\",\"request\":\"{private}\",\
             \"route\":\"/v1/responses\",\"status\":200,\"input_tokens\":7,\"output_tokens\":2,\
             \"cached_tokens\":0,\"basis\":\"usage\",\"ms\":40}}\n"
        ),
    )
    .unwrap();
    fs::write(
        run.join("bodies.jsonl"),
        format!(
            "{{\"call\":2,\"request\":\"{private}\",\"agent\":\"local/agent-1\",\"t\":1,\
             \"requestBody\":{{\"input\":\"{private}\"}},\"responseBody\":\"x\",\"status\":200}}\n"
        ),
    )
    .unwrap();
    let ran = openswarm_collector::run(
        &run,
        None,
        true,
        Duration::from_secs(5),
        Archive::On(bundle::Options::default()),
    )
    .unwrap();
    assert!(!run.join(LIVE_DIR).join("perf").exists(), "no perf/ from development-root records");
    assert!(!run.join(LIVE_DIR).join("calls").exists(), "no calls/ from development-root records");
    let tar_bytes = bundle::read_tar(&ran.bundle.expect("a bundle")).unwrap();
    assert!(
        !String::from_utf8_lossy(&tar_bytes).contains(private),
        "a root record reached the bundle"
    );
    let members = tar::untar(&tar_bytes).unwrap();
    assert!(
        !members.iter().any(|(n, _)| n.starts_with("perf/") || n.starts_with("calls/")),
        "{:?}",
        members.iter().map(|(n, _)| n).collect::<Vec<_>>()
    );
    let cov = read_json(&run.join(LIVE_DIR).join(COVERAGE));
    let missing = cov["missing"].as_array().unwrap();
    for off in openswarm_collector::collector::NATIVE_OFF {
        assert!(missing.iter().any(|m| m == off), "{off} not listed missing: {cov}");
    }
    fs::remove_dir_all(&root).unwrap();
}

/// `sha256:<hex>` of `bytes`, as a seal's or manifest's file table names it.
fn sha256(bytes: &[u8]) -> String {
    use sha2::{Digest as _, Sha256};
    format!("sha256:{}", hex::encode(Sha256::digest(bytes)))
}

/// Every file of `dir` (dotfiles aside, `.state.json` holds an inode) with its bytes.
fn files_of(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap())
        .filter(|e| !e.file_name().to_string_lossy().starts_with('.'))
        .map(|e| (e.file_name().to_string_lossy().into_owned(), fs::read(e.path()).unwrap()))
        .collect()
}

/// RM-0006 R2 A9-BODIES (E2E-3, r1017-101024): a native gateway that records bodies publishes a
/// byte copy as `public/bodies.jsonl`, and the collector reads it there (never the private
/// record), so `live/calls/<call>.json`, `live/calls/stopped.json` and the bundle's `calls/`
/// members are byte for byte what a development run with the same `bodies.jsonl` at its root gets.
#[test]
fn native_public_bodies_build_the_calls_a_dev_root_does() {
    use openswarm_collector::{bundle, tar};
    set_group_readable(true);
    let mut bodies = String::new();
    for call in 1..=3 {
        bodies += &format!(
            "{{\"call\":{call},\"request\":\"r-{call}\",\"agent\":\"local/agent-1\",\"model\":\"m\",\
             \"route\":\"/v1/responses\",\"t\":179194697{call}000,\"requestBody\":{{\"input\":\"q{call}\"}},\
             \"responseBody\":{{\"output\":\"a{call}\"}},\"status\":200,\
             \"truncated\":{{\"request\":false,\"response\":false}}}}\n"
        );
    }
    bodies += "{\"call\":null,\"stopped\":\"cap\",\"t\":1791946980000}\n";
    let archive =
        serde_json::json!({"enabled": true, "bodies": true, "url": "https://a.example/v1"});

    // native: the copy under public/, its digest in the seal's table; a readable private record
    // at the root says something else and must never be read
    let (root, run) = scratch("bodies");
    copy_tree(&fixtures().join(FIXTURE).join("public"), &run.join("public"));
    plant_private(&run);
    fs::write(run.join("bodies.jsonl"), format!("{{\"call\":1,\"agent\":\"{SENTINEL}\"}}\n"))
        .unwrap();
    let mut plan = read_json(&run.join("public/plan.json"));
    plan["gateway"] = serde_json::json!({"mode": "mock", "recordBodies": true});
    plan["archive"] = archive.clone();
    fs::write(run.join("public/plan.json"), plan.to_string()).unwrap();
    fs::write(run.join("public/bodies.jsonl"), &bodies).unwrap();
    let mut seal = read_json(&run.join("public/seal.json"));
    seal["files"]["public/plan.json"] = sha256(plan.to_string().as_bytes()).into();
    seal["files"]["public/bodies.jsonl"] = sha256(bodies.as_bytes()).into();
    fs::write(run.join("public/seal.json"), seal.to_string()).unwrap();
    let ran =
        openswarm_collector::run(&run, None, true, Duration::from_secs(5), Archive::Plan).unwrap();
    assert_eq!(ran.end, Some(End::Sealed));
    let calls = files_of(&run.join(LIVE_DIR).join("calls"));
    assert_eq!(
        calls.keys().map(String::as_str).collect::<Vec<_>>(),
        ["1.json", "2.json", "3.json", "stopped.json"]
    );
    assert_eq!(
        calls["2.json"],
        bodies.lines().nth(1).unwrap().as_bytes().iter().chain(b"\n").copied().collect::<Vec<u8>>()
    );
    let mode = fs::metadata(run.join(LIVE_DIR).join("calls/1.json")).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o640, "group-readable for the provider");
    let cov = read_json(&run.join(LIVE_DIR).join(COVERAGE));
    assert!(!cov["missing"].as_array().unwrap().iter().any(|m| m == "live/calls/"), "{cov}");
    let native = tar::untar(&bundle::read_tar(&ran.bundle.expect("a bundle")).unwrap()).unwrap();
    let native_calls: Vec<_> = native.iter().filter(|(n, _)| n.starts_with("calls/")).collect();
    assert_eq!(
        native_calls.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>(),
        ["calls/bodies.jsonl", "calls/stopped.json"]
    );
    let text =
        String::from_utf8_lossy(&bundle::read_tar(&bundle::path(&run)).unwrap()).into_owned();
    assert!(!text.contains("PRIVATE-SENTINEL"), "a private record reached the bundle");
    // the copy is a body member, never a screened `record/` one; its digest is in `records`
    assert!(!native.iter().any(|(n, _)| n == "record/public/bodies.jsonl"));
    let table: Value = serde_json::from_slice(&native.last().unwrap().1).unwrap();
    assert_eq!(table["records"]["public/bodies.jsonl"], sha256(bodies.as_bytes()));
    assert_eq!(table["missing"], serde_json::json!([]), "{table}");

    // development: the same bodies at the root of a development record
    let dev_root =
        std::env::temp_dir().join(format!("osw-native-bodies-dev-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dev_root);
    let dev = dev_root.join("nanocodex-5-60s");
    copy_tree(&fixtures().join("nanocodex-5-60s"), &dev);
    let mut plan =
        openswarm_collector::plan::read(&dev, openswarm_collector::source::Layout::Dev).unwrap().v;
    plan["gateway"]["recordBodies"] = true.into();
    plan["archive"] = archive;
    fs::write(dev.join("plan.json"), plan.to_string()).unwrap();
    fs::write(dev.join("bodies.jsonl"), &bodies).unwrap();
    let mut manifest = read_json(&dev.join("manifest.json"));
    manifest["files"]["bodies.jsonl"] = sha256(bodies.as_bytes()).into();
    fs::write(dev.join("manifest.json"), manifest.to_string()).unwrap();
    let ran =
        openswarm_collector::run(&dev, None, true, Duration::from_secs(5), Archive::Plan).unwrap();
    assert_eq!(ran.end, Some(End::Sealed));
    assert_eq!(files_of(&dev.join(LIVE_DIR).join("calls")), calls, "live/calls/ byte for byte");
    let dev_members =
        tar::untar(&bundle::read_tar(&ran.bundle.expect("a bundle")).unwrap()).unwrap();
    let dev_calls: Vec<_> = dev_members.iter().filter(|(n, _)| n.starts_with("calls/")).collect();
    assert_eq!(dev_calls, native_calls, "the bundle's calls/ members byte for byte");
    fs::remove_dir_all(&root).unwrap();
    fs::remove_dir_all(&dev_root).unwrap();
}

#[test]
fn every_native_event_points_at_its_public_line() {
    let (root, run) = scratch("src");
    copy_tree(&fixtures().join(FIXTURE).join("public"), &run.join("public"));
    let ran =
        openswarm_collector::run(&run, None, true, Duration::from_secs(5), Archive::Plan).unwrap();
    assert_eq!(ran.end, Some(End::Sealed));
    let events = read_stream(&run);
    let mut files = BTreeMap::<String, u64>::new();
    for e in &events {
        let (file, _) = common::resolve(&run, e);
        assert!(file.starts_with("public/"), "{} points outside public/: {file}", e.kind);
        *files.entry(file).or_default() += 1;
    }
    for f in [
        "public/plan.json",
        "public/lifecycle.jsonl",
        "public/calls.jsonl",
        "public/world/actions.jsonl",
        "public/world/events.jsonl",
        "public/world/final.json",
        "public/seal.json",
    ] {
        assert!(files.contains_key(f), "no event points at {f}: {files:?}");
    }
    // a receipt's own number is its pointer
    let vm = events.iter().find(|e| e.kind == "vm.state").unwrap();
    assert_eq!(vm.src["file"], "public/lifecycle.jsonl");
    assert!(vm.src.contains_key("sequence") && !vm.src.contains_key("line"), "{:?}", vm.src);
    let _ = fs::remove_dir_all(root);
}

/// #8 A8: one native run, two collections. The copy collected on the host and the copy brought
/// back and collected elsewhere under another directory name yield one run digest, one
/// `imp-<digest>` rid and one `bundle.json` digest, all from the seal's file table by the
/// development rule; the table the controller's code builds over `public/` equals the fixture's
/// (which `native_public.py` wrote), so the producer and the fixture script agree byte for byte.
#[test]
fn one_native_run_gets_one_digest_wherever_it_is_collected() {
    use openswarm_collector::{bundle, normalize, source, tar};
    let public = fixtures().join(FIXTURE).join("public");
    let seal = read_json(&public.join(source::SEAL));
    let table = source::seal_files(&public).unwrap();
    assert_eq!(Value::Object(table.clone()), seal["files"]);
    assert!(!table.contains_key("public/seal.json"), "the seal never digests itself");
    assert_eq!(
        normalize::files_digest(&serde_json::json!({"files": table})).as_deref(),
        Some(ECHO_DIGEST)
    );

    let mut seen = Vec::new();
    for (test, name) in [("host", FIXTURE), ("mac", "r1-copy-on-mac")] {
        let root =
            std::env::temp_dir().join(format!("osw-native-a8-{test}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let run = root.join(name);
        copy_tree(&public, &run.join("public"));
        let ran = openswarm_collector::run(
            &run,
            None,
            true,
            Duration::from_secs(5),
            Archive::On(bundle::Options::default()),
        )
        .unwrap();
        assert_eq!(ran.end, Some(End::Sealed));
        let row = read_json(&run.join(LIVE_DIR).join(ROW));
        let sealed: Vec<Event> =
            read_stream(&run).into_iter().filter(|e| e.kind == "run.sealed").collect();
        let members = tar::untar(&bundle::read_tar(&ran.bundle.unwrap()).unwrap()).unwrap();
        let head: Value = serde_json::from_slice(&members.last().unwrap().1).unwrap();
        assert_eq!(row["name"], name, "the directory's name stays the row's name");
        seen.push((
            row["rid"].clone(),
            row["digest"].clone(),
            sealed[0].data["digest"].clone(),
            head["digest"].clone(),
            head["rid"].clone(),
        ));
        fs::remove_dir_all(&root).unwrap();
    }
    let one = (
        Value::from(ECHO_RID),
        Value::from(ECHO_DIGEST),
        Value::from(ECHO_DIGEST),
        Value::from(ECHO_DIGEST),
        Value::from(ECHO_RID),
    );
    assert_eq!(seen, vec![one.clone(), one]);
}

/// A native seal written before the table existed, or with a table the strict parser refuses (a
/// duplicate name), gives a null digest and keeps the directory's name as the rid: never a wrong
/// digest.
#[test]
fn a_native_seal_without_a_trusted_table_keeps_a_null_digest() {
    let mut seal = read_json(&fixtures().join(FIXTURE).join("public/seal.json"));
    let files = seal.as_object_mut().unwrap().remove("files").unwrap();
    let first = files.as_object().unwrap().iter().next().map(|(k, v)| (k.clone(), v.clone()));
    let (name, sha) = first.unwrap();
    let duplicate = {
        let mut s = seal.to_string();
        s.pop();
        format!(
            "{s},\"files\":{{\"{name}\":{sha},\"{name}\":{sha}}}}}",
            sha = Value::from(sha.as_str().unwrap())
        )
    };
    for (test, text) in [("no-table", seal.to_string()), ("duplicate", duplicate)] {
        let (root, run) = scratch(&format!("a8-{test}"));
        copy_tree(&fixtures().join(FIXTURE).join("public"), &run.join("public"));
        fs::write(run.join("public/seal.json"), text + "\n").unwrap();
        let ran = openswarm_collector::run(&run, None, true, Duration::from_secs(5), Archive::Plan)
            .unwrap();
        assert_eq!(ran.end, Some(End::Sealed), "{test}");
        let row = read_json(&run.join(LIVE_DIR).join(ROW));
        assert_eq!((row["rid"].as_str(), &row["digest"]), (Some(FIXTURE), &Value::Null), "{test}");
        fs::remove_dir_all(&root).unwrap();
    }
}

/// The pinned digest of the `native-100-agents` fixture source (#8 A8): the 100-agent pixels run
/// `r1015-234829` (DigitalOcean, firecracker, 2026-10-15; the source of openswarm-viewer's
/// `native-100-agents.tar.zst`), its export projected to `public/` by `native_public.py` with the
/// export's `deployment.json`, `witness/`, `evidence/`, `gateway/`, `controller/` and `edge/` as
/// the record. `native-100-agents.seal.json` is that projection's seal; the projection itself
/// (13 MB) is not checked in. The digest was computed independently with `hashlib`; a change to
/// the rule, the names or the table moves it.
#[test]
fn the_native_100_agents_source_digest_is_pinned() {
    use openswarm_collector::source::{self, Layout};
    let (root, run) = scratch("a8-native-100");
    fs::create_dir_all(run.join("public")).unwrap();
    fs::copy(fixtures().join("native-100-agents.seal.json"), run.join("public/seal.json")).unwrap();
    let seal = source::read_seal(&run, Layout::Native).unwrap();
    assert_eq!(seal["strict"], true);
    let names: Vec<&str> =
        seal["manifest"]["files"].as_object().unwrap().keys().map(String::as_str).collect();
    assert_eq!(
        names,
        [
            "public/access.jsonl",
            "public/calls.jsonl",
            "public/lifecycle.jsonl",
            "public/plan.json",
            "public/world/actions.jsonl",
            "public/world/events.jsonl",
            "public/world/final.json",
        ]
    );
    assert_eq!(
        openswarm_collector::normalize::files_digest(&seal["manifest"]).as_deref(),
        Some("sha256:8ad18389bfc451386e87014a4427fce2fe6c3d3c0a307601c29661a227de99de")
    );
    fs::remove_dir_all(&root).unwrap();
}

/// #8 A5 on the native layout: the bundle's `provenance.json` comes from `public/` alone: the
/// controller's `public/seal.json` `provenance` (the registered artifacts, the firecracker
/// version, the world bundle, SDK and spec digests, the image's launch-manifest digest, the
/// machine and the operator's kit and lock claims), the plan's image (a rootfs) and agents, and
/// the gateway's settled calls; a provenance planted outside `public/` is never read.
#[test]
fn the_native_bundle_carries_provenance_from_public_alone() {
    use openswarm_collector::{bundle, tar};
    let (root, run) = scratch("provenance");
    copy_tree(&fixtures().join(FIXTURE).join("public"), &run.join("public"));
    plant_private(&run);
    let h = |c: char| format!("sha256:{}", c.to_string().repeat(64));
    let mut seal = read_json(&run.join("public/seal.json"));
    seal["provenance"] = serde_json::json!({
        "openswarm": {"version": "0.1.0", "commit": "abc123", "sha256": h('a')},
        "artifacts": {"openswarm": h('a'), "kernel": h('b'), "firecracker": h('c'),
                      "jailer": h('d'), "guest-image": h('e'), "world-image": h('f'), "nanocodex": h('9')},
        "firecracker": {"version": "1.10.1"},
        "world": {"name": "echo", "seed": 7, "entry": "task:Echo", "api": 2,
                  "bundleSha256": h('1'), "specSha256": h('2'), "params": {"rounds": 3}},
        "sdk": {"sha256": h('3')},
        "python": {"sha256": h('4')},
        "image": {"launchesDigest": h('5')},
        "host": {"os": "linux", "kernel": "6.8.0-45-generic", "arch": "x86_64",
                 "cpu": "AMD EPYC 7543 32-Core Processor", "cpus": 32},
        "controller": {"lockSha256": h('6'), "kit": {"digest": h('7'), "source": h('8'),
                       "commit": "0".repeat(40)}},
    });
    fs::write(run.join("public/seal.json"), serde_json::to_vec(&seal).unwrap()).unwrap();
    let mut plan = read_json(&run.join("public/plan.json"));
    plan["agents"][0]["client"] = "nanocodex".into();
    plan["agents"][0]["model"] = "gpt-6-luna".into();
    fs::write(run.join("public/plan.json"), serde_json::to_vec(&plan).unwrap()).unwrap();
    // a document beside public/ that a collector must never read
    fs::write(run.join("provenance.json"), format!("{{\"kit\":\"{SENTINEL}\"}}")).unwrap();
    let ran = openswarm_collector::run(
        &run,
        None,
        true,
        Duration::from_secs(5),
        Archive::On(bundle::Options::default()),
    )
    .unwrap();
    let members = tar::untar(&bundle::read_tar(&ran.bundle.expect("a bundle")).unwrap()).unwrap();
    let p: Value = serde_json::from_slice(
        &members.iter().find(|(n, _)| n == "provenance.json").expect("a provenance member").1,
    )
    .unwrap();
    assert!(!p.to_string().contains("PRIVATE-SENTINEL"), "{p}");
    assert_eq!(
        (p["schema"].as_str(), p["layout"].as_str()),
        (Some("openswarm.provenance/1"), Some("native"))
    );
    assert_eq!(p["rid"], ECHO_RID, "the seal's file table names the run (#8 A8)");
    assert_eq!(
        p["openswarm"],
        serde_json::json!({"version": "0.1.0", "commit": "abc123", "sha256": h('a')})
    );
    assert_eq!(
        p["kit"],
        serde_json::json!({"digest": h('7'), "source": h('8'), "commit": "0".repeat(40)})
    );
    assert_eq!(p["lock"]["sha256"], h('6'));
    assert_eq!(p["world"]["bundleSha256"], h('1'));
    assert_eq!(p["world"]["entry"], "task:Echo");
    assert_eq!(p["world"]["api"], 2);
    assert_eq!(p["world"]["specSha256"], h('2'));
    assert_eq!(p["sdk"]["sha256"], h('3'));
    assert_eq!(p["image"]["digestOf"], "rootfs");
    assert_eq!(p["image"]["digest"], plan["image"]["digest"]);
    assert_eq!(p["image"]["launchesDigest"], h('5'));
    assert_eq!(p["vmm"]["firecracker"], serde_json::json!({"sha256": h('c'), "version": "1.10.1"}));
    assert_eq!(p["vmm"]["kernel"]["sha256"], h('b'));
    assert_eq!(p["vmm"]["jailer"]["sha256"], h('d'));
    assert_eq!(p["host"]["kernel"], "6.8.0-45-generic");
    let a = &p["agents"][0];
    assert_eq!(a["client"], serde_json::json!({"name": "nanocodex", "sha256": h('9')}));
    assert_eq!(
        a["model"],
        serde_json::json!({"requested": "gpt-6-luna", "served": ["gpt-6-luna"]})
    );
    let rows = p["components"].as_array().unwrap();
    let kinds: Vec<&str> = rows.iter().filter_map(|c| c["kind"].as_str()).collect();
    for k in [
        "openswarm",
        "kit",
        "lock",
        "world",
        "spec",
        "sdk",
        "image",
        "image-launches",
        "kernel",
        "firecracker",
        "jailer",
        "client",
    ] {
        assert!(kinds.contains(&k), "{k} in {kinds:?}");
    }
    assert!(rows.iter().any(|r| r["kind"] == "client" && r["role"] == "agent-1"), "{rows:?}");
    // a native run without the controller's provenance (an older controller): only what public/
    // holds
    fs::remove_dir_all(&root).unwrap();
}

/// #8 A13 on the native layout: a run whose controller ended without `public/seal.json` (killed,
/// or refused after its plan) is packed by `finish` (`collector --final`) as `partial`
/// (`unsealed`) from its `public/` projections alone: no planted private record, no
/// `verify/seal.json`, and a key-shaped token planted in a projection screened out.
#[test]
fn a_native_run_without_a_seal_gets_a_public_only_partial_bundle() {
    use openswarm_collector::{bundle, tar};
    let (root, run) = scratch("unsealed-final");
    copy_tree(&fixtures().join(FIXTURE).join("public"), &run.join("public"));
    fs::remove_file(run.join("public/seal.json")).unwrap();
    plant_private(&run);
    // built at run time so no key-shaped literal sits in the source
    let token = format!("{}-test-0123-4567", "sk");
    let plan_path = run.join("public/plan.json");
    let mut plan: Value = serde_json::from_slice(&fs::read(&plan_path).unwrap()).unwrap();
    plan["note"] = format!("operator pasted {token}").into();
    fs::write(&plan_path, serde_json::to_vec(&plan).unwrap()).unwrap();
    let ran =
        openswarm_collector::finish(&run, None, Archive::On(bundle::Options::default())).unwrap();
    assert_eq!(ran.end, None, "never sealed");
    let path = ran.bundle.expect("a partial bundle");
    let tar_bytes = bundle::read_tar(&path).unwrap();
    let members = tar::untar(&tar_bytes).unwrap();
    let leaked: Vec<&str> = members
        .iter()
        .filter(|(_, b)| String::from_utf8_lossy(b).contains(&token))
        .map(|(n, _)| n.as_str())
        .collect();
    assert!(leaked.is_empty(), "the planted key-shaped token was screened out of {leaked:?}");
    let text = String::from_utf8_lossy(&tar_bytes);
    assert!(!text.contains(SENTINEL), "nothing private beside public/");
    let names: Vec<&str> = members.iter().map(|(n, _)| n.as_str()).collect();
    assert!(names.contains(&"record/public/plan.json"), "{names:?}");
    assert!(!names.contains(&"verify/seal.json") && !names.contains(&"record/public/seal.json"));
    for n in names.iter().filter(|n| n.starts_with("record/")) {
        assert!(n.starts_with("record/public/"), "public-only record members: {n}");
    }
    let table = bundle::read_table(&path).unwrap();
    assert_eq!(table["layout"], "native");
    assert_eq!(
        (&table["partial"], &table["failure"]["kind"]),
        (&Value::from(true), &"unsealed".into())
    );
    assert_eq!(table["sealedAt"], Value::Null);
    let reps = table["screening"]["replacements"].as_array().unwrap();
    assert!(
        reps.iter().any(|r| r["member"] == "record/public/plan.json" && r["kind"] == "key"),
        "{reps:?}"
    );
    fs::remove_dir_all(&root).unwrap();
}
