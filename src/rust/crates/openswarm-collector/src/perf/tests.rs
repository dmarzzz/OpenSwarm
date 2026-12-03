//! Conformance with `scripts/perf/extract.py` and `summarize.py` (the references), and the
//! `live/perf/` outputs.

use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use serde_json::{json, Value};

use super::*;

fn rust_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn fixtures() -> PathBuf {
    rust_dir().join("crates/openswarm-collector/tests/fixtures")
}

/// extract.py's rows for `dir`, or `None` when python3 is not there.
fn oracle(dir: &Path) -> Option<Vec<Value>> {
    let script = rust_dir().join("scripts/perf/extract.py");
    let out = match Command::new("python3").arg("-I").arg(&script).arg(dir).output() {
        Ok(o) => o,
        Err(e) => {
            eprintln!("not run: python3 is not available ({e})");
            return None;
        }
    };
    assert!(out.status.success(), "extract.py failed: {}", String::from_utf8_lossy(&out.stderr));
    Some(
        String::from_utf8(out.stdout)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect(),
    )
}

/// Our rows for the run `dir`.
fn ours(dir: &Path) -> Vec<Value> {
    let r = extract(dir);
    r.samples.iter().map(|s| s.row(&r.base)).collect()
}

/// A row as a canonical string: keys sorted, numbers as JSON writes them (so `7` is not `7.0`).
fn canon(v: &Value) -> String {
    let m: BTreeMap<&String, String> =
        v.as_object().unwrap().iter().map(|(k, v)| (k, v.to_string())).collect();
    format!("{m:?}")
}

/// The task's tuple: (component, metric, agent, path, status, t, value).
fn tuple(v: &Value) -> String {
    ["component", "metric", "agent", "path", "status", "t", "value"]
        .iter()
        .map(|k| v.get(*k).map_or("-".into(), Value::to_string))
        .collect::<Vec<_>>()
        .join("|")
}

/// Compare every row of `dir`; returns the row count, or `None` when not run.
fn conform(dir: &Path) -> Option<usize> {
    let want = oracle(dir)?;
    let got = ours(dir);
    for f in [canon, tuple] {
        let mut a: Vec<String> = want.iter().map(f).collect();
        let mut b: Vec<String> = got.iter().map(f).collect();
        a.sort();
        b.sort();
        let missing: Vec<_> = a.iter().filter(|x| b.binary_search(x).is_err()).take(5).collect();
        let extra: Vec<_> = b.iter().filter(|x| a.binary_search(x).is_err()).take(5).collect();
        assert!(
            a == b,
            "{}: extract.py {} rows, rust {} rows; only in extract.py: {missing:#?}; only in \
             rust: {extra:#?}",
            dir.display(),
            a.len(),
            b.len()
        );
    }
    // the same order too: per run, extract.py's emission order
    assert_eq!(
        want.iter().map(canon).collect::<Vec<_>>(),
        got.iter().map(canon).collect::<Vec<_>>()
    );
    Some(want.len())
}

#[test]
fn rows_equal_extract_py_on_the_fixtures() {
    for name in ["nanocodex-5-60s", "nanocodex-5-full"] {
        let dir = fixtures().join(name);
        let Some(n) = conform(&dir) else { return };
        assert!(n > 1_000, "{name}: only {n} rows");
        eprintln!("conformance: {name}: {n} rows equal");
    }
}

#[test]
fn start_sub_phases_equal_extract_py() {
    // the timings.jsonl of perf-jobs-6-20261014t192411z, the first run with start sub-phases
    let dir = fixtures().join("perf-jobs-6-subphases");
    let Some(n) = conform(&dir) else { return };
    let rows = ours(&dir);
    for (component, name, want) in [
        ("vm", "start_run_ms", 6),
        ("vm", "start_verify_ms", 6),
        ("vm", "start_facts_ms", 6),
        ("vm", "facts_first_ms", 6),
        ("orchestrator", "image_ms", 1),
    ] {
        let got =
            rows.iter().filter(|r| r["component"] == component && r["metric"] == name).count();
        assert_eq!(got, want, "{component} {name}");
        assert!(metric(component, name).is_some(), "{name} is not in the catalogue");
    }
    // per agent, the sub-phases sum to start_ms
    let sum = |agent: &Value, names: &[&str]| -> i64 {
        rows.iter()
            .filter(|r| &r["agent"] == agent && names.contains(&r["metric"].as_str().unwrap()))
            .map(|r| r["value"].as_i64().unwrap())
            .sum()
    };
    for r in rows.iter().filter(|r| r["metric"] == "start_ms") {
        let parts = sum(&r["agent"], &["start_run_ms", "start_verify_ms", "start_facts_ms"]);
        assert_eq!(parts, r["value"].as_i64().unwrap(), "{}", r["agent"]);
    }
    eprintln!("conformance: perf-jobs-6-subphases: {n} rows equal");
}

#[test]
fn rows_equal_extract_py_on_recorded_runs() {
    // a real run with a matrix, collector metrics, refusals and orchestrator phases, when this
    // host has it; OPENSWARM_PERF_RUNS=<runs dir> compares every run in that directory instead
    let dirs: Vec<PathBuf> = match std::env::var_os("OPENSWARM_PERF_RUNS") {
        Some(runs) => {
            let mut d: Vec<PathBuf> = fs::read_dir(&runs)
                .unwrap()
                .filter_map(|e| e.ok())
                .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
                .filter(|e| !e.file_name().to_string_lossy().starts_with('.'))
                .map(|e| e.path())
                .collect();
            d.sort();
            d
        }
        None => {
            let home = std::env::var_os("HOME").unwrap_or_default();
            let d = Path::new(&home).join("OpenSwarm/runs/perf-jobs-6-20261014t171928z");
            if !d.is_dir() {
                eprintln!("not run: {} is not on this host", d.display());
                return;
            }
            vec![d]
        }
    };
    let (mut runs, mut rows) = (0, 0);
    for d in &dirs {
        let Some(n) = conform(d) else { return };
        runs += 1;
        rows += n;
    }
    eprintln!("conformance: {runs} recorded runs, {rows} rows equal");
}

/// summarize.py's JSON document over extract.py's rows of `dir`, split by `by`.
fn oracle_summary(dir: &Path, by: &str, tmp: &Path) -> Option<Value> {
    let rows = oracle(dir)?;
    let samples = tmp.join("samples.ndjson");
    let mut text = String::new();
    for r in &rows {
        text.push_str(&r.to_string());
        text.push('\n');
    }
    fs::write(&samples, text).unwrap();
    let out = tmp.join("summary.json");
    let st = Command::new("python3")
        .arg("-I")
        .arg(rust_dir().join("scripts/perf/summarize.py"))
        .arg(&samples)
        .args(["--by", by, "--json"])
        .arg(&out)
        .output()
        .unwrap();
    assert!(st.status.success(), "summarize.py failed: {}", String::from_utf8_lossy(&st.stderr));
    Some(serde_json::from_slice(&fs::read(&out).unwrap()).unwrap())
}

#[test]
fn summary_equals_summarize_py_on_the_fixtures() {
    let tmp = temp_runs("summary-oracle");
    for name in ["nanocodex-5-60s", "nanocodex-5-full"] {
        let dir = fixtures().join(name);
        let r = extract(&dir);
        for by in BY {
            let Some(want) = oracle_summary(&dir, by, &tmp.0) else { return };
            let got = summarize([(&r.base, &r.samples)], by);
            assert_eq!(got, want, "{name} by {by}");
            eprintln!(
                "conformance: {name} summary by {by}: {} metrics equal",
                want["metrics"].as_array().unwrap().len()
            );
        }
    }
}

#[test]
fn every_sample_is_in_the_catalogue() {
    let mut seen = std::collections::HashSet::new();
    for s in extract(&fixtures().join("nanocodex-5-full")).samples {
        assert_eq!(metric(s.metric.component, s.metric.metric), Some(s.metric));
        seen.insert((s.metric.component, s.metric.metric));
    }
    assert!(seen.len() >= 18, "{seen:?}");
    let mut names: Vec<_> = METRICS.iter().map(|m| (m.component, m.metric)).collect();
    names.sort();
    names.dedup();
    assert_eq!(names.len(), METRICS.len(), "a metric is listed twice");
}

#[test]
fn agent_names_normalize() {
    let a = |s: &str| agent_name(Some(&Value::from(s)));
    assert_eq!(a("local/agent-05").as_deref(), Some("agent-5"));
    assert_eq!(a("agent12").as_deref(), Some("agent-12"));
    assert_eq!(a("agent-000").as_deref(), Some("agent-0"));
    assert_eq!(a("x/agent-agent3").as_deref(), Some("agent-3"));
    assert_eq!(a("x/boss").as_deref(), Some("boss"));
    assert_eq!(a("x/").as_deref(), Some(""));
    assert_eq!(a(""), None);
    assert_eq!(agent_name(Some(&json!(5))), None);
}

#[test]
fn nearest_rank_percentiles() {
    let xs: Vec<Num> = (1..=20).map(Num::Int).collect();
    let p = |n| match pct(&xs, n) {
        Num::Int(i) => i,
        Num::Float(_) => unreachable!(),
    };
    assert_eq!((p(50), p(90), p(95), p(99)), (10, 18, 19, 20));
    let one = [Num::Float(2.5)];
    assert_eq!(pct(&one, 50).f(), 2.5);
}

struct Runs(PathBuf);

impl Drop for Runs {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn temp_runs(test: &str) -> Runs {
    let p = std::env::temp_dir().join(format!("osw-collector-perf-{test}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&p);
    fs::create_dir_all(&p).unwrap();
    Runs(p)
}

/// A copy of the fixture run `name` as `rid` under `root`.
fn copy_run(root: &Path, name: &str, rid: &str) {
    let to = root.join(rid);
    fs::create_dir_all(&to).unwrap();
    for e in fs::read_dir(fixtures().join(name)).unwrap() {
        let e = e.unwrap();
        fs::copy(e.path(), to.join(e.file_name())).unwrap();
    }
}

#[test]
fn live_perf_holds_the_rows_and_is_built_again_only_when_a_record_changes() {
    let r = temp_runs("outputs");
    copy_run(&r.0, "nanocodex-5-60s", "a");
    let (dir, live) = (r.0.join("a"), r.0.join("a/live"));
    fs::create_dir_all(&live).unwrap();
    let mut p = Perf::default();
    assert!(p.step(&dir, &live, 0, true).unwrap());
    let rows: Vec<Value> = fs::read_to_string(live.join("perf/samples.jsonl"))
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(
        rows.iter().map(canon).collect::<Vec<_>>(),
        ours(&dir).iter().map(canon).collect::<Vec<_>>()
    );
    // read back, every row is the same sample under the same base
    for row in &rows {
        let (s, base) = from_row(row).unwrap();
        assert_eq!(canon(&s.row(&base)), canon(row));
    }
    let doc: Value =
        serde_json::from_slice(&fs::read(live.join("perf/summary.json")).unwrap()).unwrap();
    assert_eq!((doc["schema"].as_str(), doc["by"].as_str()), (Some(SUMMARY_SCHEMA), Some("run")));
    assert_eq!(
        (doc["samples"].as_u64(), doc["sealed"].as_bool()),
        (Some(rows.len() as u64), Some(true))
    );
    assert_eq!(doc["overflow"], false);
    use std::os::unix::fs::PermissionsExt as _;
    let mode = fs::metadata(live.join("perf/samples.jsonl")).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    // unchanged sources: not built again, by this collector or a restarted one
    assert!(!p.step(&dir, &live, 1, true).unwrap());
    assert!(!Perf::default().step(&dir, &live, 2, true).unwrap());
    // a record grows: built again, at once when finished, else when due
    let mut f = fs::OpenOptions::new().append(true).open(dir.join("access.jsonl")).unwrap();
    use std::io::Write as _;
    writeln!(
        f,
        r#"{{"at_ms":1,"ms":2,"path":"/world/act","status":200,"agent":"local/agent-01"}}"#
    )
    .unwrap();
    drop(f);
    assert!(!p.step(&dir, &live, 3, false).unwrap(), "a live run's build starts on its thread");
    assert!(p.wait().unwrap(), "and completes there");
    let n = fs::read_to_string(live.join("perf/samples.jsonl")).unwrap().lines().count();
    assert_eq!(n, rows.len() + 1, "the request's edge time");
    // a matrix beside the run tags it
    fs::write(
        r.0.join("matrix-x.json"),
        json!({"experiment": "exp", "runs": [{"index": 2, "run": "a"}]}).to_string(),
    )
    .unwrap();
    assert!(p.step(&dir, &live, 4, true).unwrap());
    let first: Value = serde_json::from_str(
        fs::read_to_string(live.join("perf/samples.jsonl")).unwrap().lines().next().unwrap(),
    )
    .unwrap();
    assert_eq!((first["matrix"].as_str(), first["index"].as_u64()), (Some("matrix-x"), Some(2)));
    assert_eq!(first["experiment"], "exp");
}

#[test]
fn a_run_over_the_cap_keeps_no_samples() {
    let r = extract_capped(&fixtures().join("nanocodex-5-60s"), 10);
    assert!(r.overflow && r.samples.is_empty());
}

#[test]
fn a_slow_build_never_holds_up_the_poll() {
    let r = temp_runs("slow");
    copy_run(&r.0, "nanocodex-5-60s", "a");
    let (dir, live) = (r.0.join("a"), r.0.join("a/live"));
    fs::create_dir_all(&live).unwrap();
    let mut p = Perf::default();
    p.delay = std::time::Duration::from_millis(600);
    for now in [0, 1, 2] {
        let began = std::time::Instant::now();
        assert!(!p.step(&dir, &live, now, false).unwrap());
        assert!(began.elapsed() < crate::collector::POLL, "a poll waited {:?}", began.elapsed());
    }
    assert!(!live.join("perf/samples.jsonl").exists(), "still building");
    assert!(p.wait().unwrap());
    assert!(live.join("perf/samples.jsonl").exists());
}

#[test]
fn a_failed_build_waits_its_turn() {
    use std::os::unix::fs::PermissionsExt as _;
    let r = temp_runs("unwritable");
    copy_run(&r.0, "nanocodex-5-60s", "a");
    let (dir, live) = (r.0.join("a"), r.0.join("a/live"));
    fs::create_dir_all(live.join("perf")).unwrap();
    fs::set_permissions(live.join("perf"), fs::Permissions::from_mode(0o500)).unwrap();
    let mut p = Perf::default();
    assert!(!p.step(&dir, &live, 0, false).unwrap());
    assert!(p.wait().is_err(), "perf/ cannot be written");
    // not again on the next polls, only once due
    for now in [1, 20, LIVE_EVERY_MS - 1] {
        assert!(!p.step(&dir, &live, now, false).unwrap());
        assert!(p.running.is_none(), "rebuilt at {now}");
    }
    fs::set_permissions(live.join("perf"), fs::Permissions::from_mode(0o700)).unwrap();
    assert!(!p.step(&dir, &live, LIVE_EVERY_MS, false).unwrap());
    assert!(p.running.is_some());
    assert!(p.wait().unwrap());
}
