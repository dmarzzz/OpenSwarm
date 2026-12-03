//! The `/v1/perf/*` routes over `live/perf/` the collector built, and the summary across runs
//! against `scripts/perf/summarize.py` over `scripts/perf/extract.py`'s rows of the same runs.

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
};

use http_body_util::BodyExt as _;
use hyper::{Method, Request};
use openswarm_collector::perf::Perf;
use serde_json::Value;

use super::*;
use crate::{provider::lock, Config, Provider};

fn rust_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn fixtures() -> PathBuf {
    rust_dir().join("crates/openswarm-collector/tests/fixtures")
}

struct Runs(PathBuf);

impl Drop for Runs {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn temp_runs(test: &str) -> Runs {
    let p = std::env::temp_dir().join(format!("osw-provider-perf-{test}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&p);
    fs::create_dir_all(&p).unwrap();
    Runs(p)
}

/// A copy of the fixture run `name` as `rid` under `root`, its `live/perf/` built.
fn copy_run(root: &Path, name: &str, rid: &str) {
    let to = root.join(rid);
    fs::create_dir_all(to.join("live")).unwrap();
    for e in fs::read_dir(fixtures().join(name)).unwrap() {
        let e = e.unwrap();
        fs::copy(e.path(), to.join(e.file_name())).unwrap();
    }
    build(root, rid);
}

/// The collector's `live/perf/` of `rid`, built now.
fn build(root: &Path, rid: &str) {
    let dir = root.join(rid);
    assert!(Perf::default().step(&dir, &dir.join("live"), i64::MAX / 2, true).unwrap());
}

async fn get(p: &Arc<Provider>, path: &str) -> (u16, Option<String>, Value) {
    let req = Request::builder().method(Method::GET).uri(path).body(()).unwrap();
    let r = p.handle(req).await;
    let status = r.status().as_u16();
    let cc = r.headers().get("cache-control").map(|v| v.to_str().unwrap().to_string());
    let body = r.into_body().collect().await.unwrap().to_bytes();
    (status, cc, serde_json::from_slice(&body).unwrap())
}

/// summarize.py's document over extract.py's rows of every run in `dirs`, split by `by`; `None`
/// when python3 is not there.
fn oracle_summary(dirs: &[PathBuf], by: &str, tmp: &Path) -> Option<Value> {
    let out = match Command::new("python3")
        .arg("-I")
        .arg(rust_dir().join("scripts/perf/extract.py"))
        .args(dirs)
        .output()
    {
        Ok(o) => o,
        Err(e) => {
            eprintln!("not run: python3 is not available ({e})");
            return None;
        }
    };
    assert!(out.status.success(), "extract.py failed: {}", String::from_utf8_lossy(&out.stderr));
    let samples = tmp.join("samples.ndjson");
    fs::write(&samples, &out.stdout).unwrap();
    let doc = tmp.join("summary.json");
    let st = Command::new("python3")
        .arg("-I")
        .arg(rust_dir().join("scripts/perf/summarize.py"))
        .arg(&samples)
        .args(["--by", by, "--json"])
        .arg(&doc)
        .output()
        .unwrap();
    assert!(st.status.success(), "summarize.py failed: {}", String::from_utf8_lossy(&st.stderr));
    Some(serde_json::from_slice(&fs::read(&doc).unwrap()).unwrap())
}

#[test]
fn a_summary_across_runs_equals_summarize_py_over_their_rows() {
    let r = temp_runs("summary-oracle");
    copy_run(&r.0, "nanocodex-5-60s", "a");
    copy_run(&r.0, "nanocodex-5-full", "b");
    let tmp = r.0.join(".oracle");
    fs::create_dir_all(&tmp).unwrap();
    let served = Cache::default().served(&r.0, |_| true);
    assert_eq!(served.len(), 2);
    for by in BY.iter().filter(|b| **b != "agent") {
        let Some(want) = oracle_summary(&[r.0.join("a"), r.0.join("b")], by, &tmp) else { return };
        let (got, live) = summary(&served, &Filter::default(), by);
        assert!(!live);
        assert_eq!(got, want, "by {by}");
        eprintln!(
            "conformance: 2 runs merged, summary by {by}: {} metrics equal",
            want["metrics"].as_array().unwrap().len()
        );
    }
}

#[test]
fn the_cache_keeps_a_sample_budget_and_refuses_a_run_over_the_cap() {
    let r = temp_runs("budget");
    for rid in ["a", "b", "c"] {
        copy_run(&r.0, "nanocodex-5-60s", rid);
    }
    // a run directory without live/perf/ is not served
    fs::create_dir_all(r.0.join("d/live")).unwrap();
    let per = Cache::default().served(&r.0, |rid| rid == "a")[0].samples.len();
    // room for two runs
    let mut c = Cache::with_limits(2 * per, MAX_RUN_SAMPLES);
    assert_eq!(c.served(&r.0, |_| true).len(), 3);
    assert_eq!((c.held(), c.loads), (2 * per, 3), "the oldest run left the cache");
    c.served(&r.0, |rid| rid == "b" || rid == "c");
    assert_eq!(c.loads, 3, "b and c stayed cached");
    c.served(&r.0, |rid| rid == "a");
    assert_eq!((c.held(), c.loads), (2 * per, 4), "a was read again, b evicted");

    let mut c = Cache::with_limits(CACHE_SAMPLES, per - 1);
    let s = c.served(&r.0, |rid| rid == "a");
    assert!(s[0].overflow && s[0].samples.is_empty());
    assert_eq!(c.held(), 0);
}

#[tokio::test]
async fn a_run_over_the_cap_is_507_and_a_held_cache_is_503() {
    let r = temp_runs("refusals");
    copy_run(&r.0, "nanocodex-5-60s", "a");
    copy_run(&r.0, "nanocodex-5-60s", "b");
    let p = Provider::new(Config::new(r.0.clone()));
    *lock(&p.perf) = Cache::with_limits(CACHE_SAMPLES, 10);
    let (s, _, v) = get(&p, "/v1/perf/summary").await;
    assert_eq!((s, v["title"].as_str()), (507, Some("too-many-samples")));
    let (s, _, v) = get(&p, "/v1/perf/samples?run=b").await;
    assert_eq!((s, v["title"].as_str()), (507, Some("too-many-samples")));
    // a query that cannot take the cache lock is refused, not parked on a pool thread
    let (release, held) = (std::sync::mpsc::channel::<()>(), std::sync::mpsc::channel::<()>());
    let holder = {
        let p = p.clone();
        std::thread::spawn(move || {
            let _cache = lock(&p.perf);
            held.0.send(()).unwrap();
            let _ = release.1.recv();
        })
    };
    held.1.recv().unwrap();
    let (s, _, v) = get(&p, "/v1/perf/samples?run=a").await;
    release.0.send(()).unwrap();
    holder.join().unwrap();
    assert_eq!((s, v["title"].as_str()), (503, Some("busy")));
    // the permit is free again after a refusal
    *lock(&p.perf) = Cache::default();
    let (s, _, _) = get(&p, "/v1/perf/samples?run=a&limit=1").await;
    assert_eq!(s, 200);
}

#[tokio::test]
async fn routes_serve_samples_summary_and_the_catalogue() {
    let r = temp_runs("routes");
    copy_run(&r.0, "nanocodex-5-60s", "sealed-a");
    let p = Provider::new(Config::new(r.0.clone()));

    let (s, cc, v) = get(&p, "/v1/perf/metrics").await;
    assert_eq!((s, cc.as_deref()), (200, Some(CATALOGUE_CACHE)));
    assert_eq!(v["metrics"].as_array().unwrap().len(), METRICS.len());
    assert_eq!(v["metrics"][1]["metric"], "start_ms");

    let (s, cc, v) = get(&p, "/v1/perf/samples?component=vm&metric=start_ms").await;
    assert_eq!((s, cc.as_deref()), (200, Some(SEALED_CACHE)));
    let rows = v["samples"].as_array().unwrap();
    assert_eq!(rows.len(), 5);
    assert!(rows
        .iter()
        .all(|r| r["run"] == "sealed-a" && r["unit"] == "ms" && r["source"] == "host"));
    assert_eq!(v["truncated"], false);
    // the rows as the collector wrote them, byte for byte
    let all = fs::read_to_string(r.0.join("sealed-a/live/perf/samples.jsonl")).unwrap();
    let first = all.lines().find(|l| l.contains("\"start_ms\"")).unwrap();
    assert_eq!(serde_json::to_string(&rows[0]).unwrap(), first);

    let (_, _, v) = get(&p, "/v1/perf/samples?component=edge&limit=3").await;
    assert_eq!(v["samples"].as_array().unwrap().len(), 3);
    assert_eq!(v["truncated"], true);

    let (_, _, v) =
        get(&p, "/v1/perf/samples?component=edge&path=%2Fworld%2Fact&limit=200000").await;
    let rows = v["samples"].as_array().unwrap();
    assert!(!rows.is_empty() && rows.iter().all(|r| r["path"] == "/world/act"));
    let t0 = rows.iter().filter_map(|r| r["t"].as_i64()).max().unwrap();
    let (_, _, v) =
        get(&p, &format!("/v1/perf/samples?component=edge&path=%2Fworld%2Fact&since={t0}")).await;
    assert!(v["samples"].as_array().unwrap().iter().all(|r| r["t"].as_i64() >= Some(t0)));

    let (s, _, v) = get(&p, "/v1/perf/summary?by=run&component=vm&metric=start_ms").await;
    assert_eq!(s, 200);
    assert_eq!(v["schema"], "openswarm.perf-summary/1");
    let m = &v["metrics"][0];
    assert_eq!((m["n"].as_u64(), m["by"]["sealed-a"]["n"].as_u64()), (Some(5), Some(5)));
    assert!(m["p50"].as_i64() <= m["p95"].as_i64() && m["p95"].as_i64() <= m["max"].as_i64());

    for bad in [
        "/v1/perf/samples?limit=200001",
        "/v1/perf/samples?limit=0",
        "/v1/perf/samples?limit=x",
        "/v1/perf/samples?since=yesterday",
        "/v1/perf/samples?component=gpu",
        "/v1/perf/samples?component=vm&metric=model_rtt_ms",
        "/v1/perf/summary?by=world",
        "/v1/perf/summary?by=agent",
    ] {
        let (s, cc, v) = get(&p, bad).await;
        assert_eq!(
            (s, cc.as_deref(), v["title"].as_str()),
            (400, Some("no-store"), Some("bad-query")),
            "{bad}"
        );
    }
    // per agent: a filter, and a split within one run
    let (_, _, v) = get(&p, "/v1/perf/samples?component=vm&metric=start_ms&agent=agent-2").await;
    let rows = v["samples"].as_array().unwrap();
    assert!(rows.len() == 1 && rows[0]["agent"] == "agent-2");
    let (s, _, v) =
        get(&p, "/v1/perf/summary?by=agent&run=sealed-a&component=vm&metric=start_ms").await;
    assert_eq!(s, 200);
    assert_eq!(v["groups"].as_array().unwrap().len(), 5);
    assert_eq!(v["metrics"][0]["by"]["agent-2"]["n"], 1);
    let (s, _, _) = get(&p, "/v1/perf/nothing").await;
    assert_eq!(s, 404);
}

#[tokio::test]
async fn a_live_run_is_not_cached_and_is_read_again_when_the_collector_rebuilds_it() {
    let r = temp_runs("live");
    copy_run(&r.0, "nanocodex-5-60s", "sealed-a");
    fs::create_dir_all(r.0.join("live-b/live")).unwrap();
    for e in fs::read_dir(fixtures().join("nanocodex-5-60s")).unwrap() {
        let e = e.unwrap();
        if e.file_name() != "manifest.json" {
            fs::copy(e.path(), r.0.join("live-b").join(e.file_name())).unwrap();
        }
    }
    let dir = r.0.join("live-b");
    let mut perf = Perf::default();
    perf.step(&dir, &dir.join("live"), 0, false).unwrap();
    assert!(perf.wait().unwrap());
    let p = Provider::new(Config::new(r.0.clone()));

    let q = "/v1/perf/samples?component=edge&metric=request_ms&limit=200000";
    let (_, cc, v) = get(&p, q).await;
    assert_eq!(cc.as_deref(), Some("no-store"), "the live run is in the answer");
    let n = v["samples"].as_array().unwrap().len();
    let (_, cc, _) = get(&p, &format!("{q}&run=sealed-a")).await;
    assert_eq!(cc.as_deref(), Some(SEALED_CACHE));
    assert_eq!(lock(&p.perf).loads, 2, "each run read once");

    // the live run grows by one request and a torn line; the collector rebuilds when due
    let mut f = fs::OpenOptions::new().append(true).open(dir.join("access.jsonl")).unwrap();
    use std::io::Write as _;
    writeln!(
        f,
        r#"{{"at_ms":1,"ms":2,"path":"/world/act","status":200,"agent":"local/agent-01"}}"#
    )
    .unwrap();
    write!(f, r#"{{"at_ms":3,"ms""#).unwrap();
    drop(f);
    perf.step(&dir, &dir.join("live"), i64::MAX / 2, false).unwrap();
    assert!(perf.wait().unwrap());
    let (_, _, v) = get(&p, q).await;
    assert_eq!(v["samples"].as_array().unwrap().len(), n + 1);
    assert_eq!(lock(&p.perf).loads, 3, "only the live run was read again");
    let (_, _, v) = get(&p, &format!("{q}&run=live-b&since=0&path=%2Fworld%2Fact")).await;
    assert!(v["samples"]
        .as_array()
        .unwrap()
        .iter()
        .any(|r| r["t"] == 3 && r["agent"] == "agent-1"));
}
