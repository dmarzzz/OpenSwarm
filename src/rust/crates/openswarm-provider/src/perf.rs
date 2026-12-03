//! `/v1/perf/samples`, `/v1/perf/summary` and `/v1/perf/metrics` (SPEC §3, §9.1), served from what
//! the collector wrote under each run's `live/perf/` ([`openswarm_collector::perf`]): its
//! `samples.jsonl`, the rows of `scripts/perf/extract.py` for that run, and its `summary.json`,
//! whose `base`, `sealed` and `overflow` this module reads. The provider opens no performance
//! record of a run itself.
//!
//! The metric catalogue is the collector's [`METRICS`], the one contract both crates use.
//! A summary across runs is recomputed from the per-run samples (summarize.py's nearest-rank rule
//! over every sample of a group, [`summarize`]), never combined from per-run percentiles, so it
//! equals summarize.py over the same runs' rows.
//!
//! **Cache.** [`Cache`] keeps each run's samples keyed by the version (inode, mtime, length) of
//! its two `live/perf/` files, so a sealed run is read once and a live run again whenever the
//! collector rebuilt it. It holds at most [`CACHE_SAMPLES`] (2,000,000) samples across runs:
//! beyond it the least recently used runs are dropped and read again when a query needs them. A
//! run with more than [`MAX_RUN_SAMPLES`] (5,000,000) samples (the collector says `overflow`, or
//! its file has more lines) keeps none, and every query that covers it is refused with `507
//! too-many-samples` (logged), so one huge run cannot hold the memory.
//!
//! **One query at a time.** A query holds the provider's one perf permit (owned by its blocking
//! task, so a client disconnecting does not release it early) and waits at most [`PERF_WAIT`]
//! for it before `503 busy`. So perf work occupies at most one blocking-pool thread; streams and
//! watches never take the permit or the cache lock.

use std::{
    collections::HashMap,
    io::{self, BufRead as _, BufReader, Read as _},
    path::Path,
    sync::{Arc, TryLockError},
    time::Duration,
};

use hyper::header::{HeaderValue, CACHE_CONTROL, RETRY_AFTER};
pub use openswarm_collector::perf::MAX_RUN_SAMPLES;
use openswarm_collector::{
    collector::LIVE_DIR,
    perf::{
        catalogue, from_row, summarize, Sample, BY, MAX_RECORD, METRICS, PERF_DIR, SAMPLES, SUMMARY,
    },
};
use serde_json::{Map, Value};

use crate::{
    files::{self, Version},
    http::{self, bytes_out, json_out, problem, Out, Refusal},
    provider::{blocking, Provider},
};

/// `/v1/perf/samples`'s default `limit`.
pub const DEFAULT_LIMIT: usize = 50_000;
/// The largest `limit` `/v1/perf/samples` accepts; above it is a `400`.
pub const MAX_LIMIT: usize = 200_000;
/// The most samples the cache keeps across all runs; beyond it the least recently used runs are
/// dropped and read again when a query needs them.
pub const CACHE_SAMPLES: usize = 2_000_000;
/// How long a query waits for the one perf permit before `503 busy`.
pub const PERF_WAIT: Duration = Duration::from_secs(10);

/// One run's samples, as the collector wrote them.
#[derive(Debug, Clone)]
pub struct RunSamples {
    /// The run id.
    pub rid: String,
    /// The row fields every sample of the run carries: `run`, `world`, `agents`, `experiment`,
    /// and `matrix`/`index` when a matrix lists the run.
    pub base: Map<String, Value>,
    /// Whether the run is finished; a finished run's samples never change.
    pub sealed: bool,
    /// The samples, in extract.py's order.
    pub samples: Vec<Sample>,
    /// The run has more than the per-run cap of samples: none are kept and every query covering
    /// it is refused with `507 too-many-samples`.
    pub overflow: bool,
}

/// The `live/perf/` files of `rid`, relative to the runs directory.
fn rel<'a>(rid: &'a str, file: &'a str) -> [&'a str; 4] {
    [rid, LIVE_DIR, PERF_DIR, file]
}

/// Read `rid`'s `live/perf/`; `None` when the collector has not written it.
fn load(runs: &Path, rid: &str, max_run: usize) -> io::Result<Option<RunSamples>> {
    let Some((doc, _)) = files::read_json::<Value>(runs, &rel(rid, SUMMARY))? else {
        return Ok(None);
    };
    let base = match &doc["base"] {
        Value::Object(o) => o.clone(),
        _ => Map::new(),
    };
    let mut r = RunSamples {
        rid: rid.to_string(),
        base,
        sealed: doc["sealed"].as_bool().unwrap_or(false),
        samples: Vec::new(),
        overflow: doc["overflow"].as_bool().unwrap_or(false),
    };
    if !r.overflow {
        let f = match files::open_under(runs, &rel(rid, SAMPLES)) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Some(r)),
            Err(e) => return Err(e),
        };
        let mut lines = BufReader::new(f.take(MAX_RECORD));
        let mut buf = Vec::new();
        loop {
            buf.clear();
            if lines.read_until(b'\n', &mut buf)? == 0 {
                break;
            }
            let Ok(row) = serde_json::from_slice::<Value>(buf.trim_ascii()) else { continue };
            let Some((s, _)) = from_row(&row) else { continue };
            if r.samples.len() == max_run {
                r.overflow = true;
                break;
            }
            r.samples.push(s);
        }
    }
    if r.overflow {
        tracing::warn!(run = rid, max = max_run, "perf: the run has too many samples to serve");
        r.samples = Vec::new();
    }
    Ok(Some(r))
}

/// The cache key of `rid`: the versions of its two `live/perf/` files.
fn run_key(runs: &Path, rid: &str) -> (Option<Version>, Option<Version>) {
    let v = |f| files::stat_version(runs, &rel(rid, f)).ok().flatten();
    (v(SUMMARY), v(SAMPLES))
}

/// One cached run.
struct Entry {
    key: (Option<Version>, Option<Version>),
    run: Arc<RunSamples>,
    used: u64,
}

/// Every run's samples, read again only when the collector rewrote them, and at most
/// [`Cache::budget`] samples in all (see the module docs).
pub struct Cache {
    runs: HashMap<String, Entry>,
    tick: u64,
    held: usize,
    /// The most samples kept across runs ([`CACHE_SAMPLES`]).
    pub budget: usize,
    /// The most samples per run ([`MAX_RUN_SAMPLES`]).
    pub max_run: usize,
    /// How many runs were read, for tests.
    pub loads: usize,
}

impl Default for Cache {
    fn default() -> Cache {
        Cache::with_limits(CACHE_SAMPLES, MAX_RUN_SAMPLES)
    }
}

impl Cache {
    /// An empty cache keeping at most `budget` samples in all and `max_run` per run.
    pub fn with_limits(budget: usize, max_run: usize) -> Cache {
        Cache { runs: HashMap::new(), tick: 0, held: 0, budget, max_run, loads: 0 }
    }

    /// How many samples the cache holds.
    pub fn held(&self) -> usize {
        self.held
    }

    fn remove(&mut self, rid: &str) {
        if let Some(e) = self.runs.remove(rid) {
            self.held -= e.run.samples.len();
        }
    }

    /// Every run under `runs` that `keep` accepts (by rid) and that has `live/perf/`, refreshed.
    /// Runs no longer on disk leave the cache; then the least recently used runs leave it until
    /// it holds at most [`Cache::budget`] samples (the ones returned stay alive while the caller
    /// holds them).
    pub fn served(&mut self, runs: &Path, keep: impl Fn(&str) -> bool) -> Vec<Arc<RunSamples>> {
        let rids = files::list_runs(runs).unwrap_or_default();
        let gone: Vec<String> =
            self.runs.keys().filter(|r| rids.binary_search(r).is_err()).cloned().collect();
        for rid in gone {
            self.remove(&rid);
        }
        let mut out = Vec::new();
        for rid in rids.iter().filter(|r| keep(r)) {
            self.tick += 1;
            let key = run_key(runs, rid);
            if key.0.is_none() {
                self.remove(rid);
                continue;
            }
            match self.runs.get_mut(rid) {
                Some(e) if e.key == key => {
                    e.used = self.tick;
                    out.push(e.run.clone());
                }
                _ => {
                    self.remove(rid);
                    let r = match load(runs, rid, self.max_run) {
                        Ok(Some(r)) => Arc::new(r),
                        Ok(None) => continue,
                        Err(e) => {
                            tracing::debug!(run = %rid, error = %e, "perf: live/perf unreadable");
                            continue;
                        }
                    };
                    self.loads += 1;
                    self.held += r.samples.len();
                    self.runs.insert(rid.clone(), Entry { key, run: r.clone(), used: self.tick });
                    out.push(r);
                }
            }
        }
        while self.held > self.budget &&
            let Some(oldest) =
                self.runs.iter().min_by_key(|(_, e)| e.used).map(|(rid, _)| rid.clone())
        {
            self.remove(&oldest);
        }
        out
    }
}

/// A query's filters; every one given must match.
#[derive(Debug, Default, Clone)]
pub struct Filter {
    /// The sample's component.
    pub component: Option<String>,
    /// The sample's metric.
    pub metric: Option<String>,
    /// The run's experiment (after matrix tags).
    pub experiment: Option<String>,
    /// The run id.
    pub run: Option<String>,
    /// The sample's path (edge path, gateway route).
    pub path: Option<String>,
    /// The sample's agent (`agent-N`).
    pub agent: Option<String>,
    /// Only samples whose `t` is at or after this epoch ms.
    pub since: Option<i64>,
}

impl Filter {
    /// Whether run-level filters admit the run `rid` (its experiment is checked in
    /// [`Filter::admits_run`]).
    pub fn admits_rid(&self, rid: &str) -> bool {
        self.run.as_deref().is_none_or(|r| r == rid)
    }

    /// Whether the run filters admit `s`.
    pub fn admits_run(&self, s: &RunSamples) -> bool {
        self.admits_rid(&s.rid) &&
            self.experiment
                .as_deref()
                .is_none_or(|e| s.base.get("experiment").and_then(Value::as_str) == Some(e))
    }

    /// Whether the sample filters admit `x`.
    pub fn admits(&self, x: &Sample) -> bool {
        self.component.as_deref().is_none_or(|c| x.metric.component == c) &&
            self.metric.as_deref().is_none_or(|m| x.metric.metric == m) &&
            self.path
                .as_deref()
                .is_none_or(|p| x.path.as_ref().and_then(Value::as_str) == Some(p)) &&
            self.agent.as_deref().is_none_or(|a| x.agent.as_deref() == Some(a)) &&
            self.since.is_none_or(|s| x.t.is_some_and(|t| t.f() >= s as f64))
    }
}

/// `/v1/perf/samples`' body: `{"samples": [...], "truncated": bool}`, at most `limit` rows, and
/// whether any run it covered is still live.
pub fn samples_body(served: &[Arc<RunSamples>], f: &Filter, limit: usize) -> (Vec<u8>, bool) {
    let mut body = b"{\"samples\":[".to_vec();
    let (mut n, mut live, mut truncated) = (0usize, false, false);
    'runs: for s in served.iter().filter(|s| f.admits_run(s)) {
        live |= !s.sealed;
        for x in s.samples.iter().filter(|x| f.admits(x)) {
            if n == limit {
                truncated = true;
                break 'runs;
            }
            if n > 0 {
                body.push(b',');
            }
            // a Value always serializes
            let _ = serde_json::to_writer(&mut body, &x.row(&s.base));
            n += 1;
        }
    }
    body.extend_from_slice(format!("],\"truncated\":{truncated}}}\n").as_bytes());
    (body, live)
}

/// `/v1/perf/summary`: summarize.py's JSON document (`openswarm.perf-summary/1`) over the
/// samples `f` admits across runs, split by `by` (one of [`BY`]), edge metrics also by path; and
/// whether any run it covered is still live.
pub fn summary(served: &[Arc<RunSamples>], f: &Filter, by: &str) -> (Value, bool) {
    let runs: Vec<&Arc<RunSamples>> = served.iter().filter(|s| f.admits_run(s)).collect();
    let live = runs.iter().any(|s| !s.sealed);
    let doc =
        summarize(runs.iter().map(|s| (&s.base, s.samples.iter().filter(|x| f.admits(x)))), by);
    (doc, live)
}

/// `Cache-Control` of a summary or samples reply that covers only finished runs.
pub const SEALED_CACHE: &str = "max-age=60";
/// `Cache-Control` of the metric catalogue, which changes only with the binary.
pub const CATALOGUE_CACHE: &str = "max-age=3600";

/// The filters of a query, or why they are refused.
fn filter(q: &[(String, String)]) -> Result<Filter, Refusal> {
    let s = |k| http::get(q, k).map(String::from);
    let f = Filter {
        component: s("component"),
        metric: s("metric"),
        experiment: s("experiment"),
        run: s("run"),
        path: s("path"),
        agent: s("agent"),
        since: match http::get(q, "since").map(str::parse::<i64>) {
            None => None,
            Some(Ok(t)) => Some(t),
            Some(Err(_)) => {
                return Err(Refusal::new(400, "bad-query", "since must be an epoch time in ms"));
            }
        },
    };
    if let Some(c) = &f.component &&
        !METRICS.iter().any(|m| m.component == c)
    {
        return Err(Refusal::new(
            400,
            "bad-query",
            format!("no component {c:?}; see /v1/perf/metrics"),
        ));
    }
    if let Some(name) = &f.metric &&
        !METRICS
            .iter()
            .any(|m| m.metric == name && f.component.as_ref().is_none_or(|c| m.component == c))
    {
        return Err(Refusal::new(
            400,
            "bad-query",
            format!("no metric {name:?}; see /v1/perf/metrics"),
        ));
    }
    Ok(f)
}

/// `503 busy`: another perf query holds the permit.
fn busy() -> Out {
    let mut r = problem(503, "busy", "another performance query is running; retry");
    r.headers_mut().insert(RETRY_AFTER, HeaderValue::from_static("1"));
    r
}

fn cached(mut r: Out, live: bool) -> Out {
    let v = if live { "no-store" } else { SEALED_CACHE };
    r.headers_mut().insert(CACHE_CONTROL, HeaderValue::from_static(v));
    r
}

/// `/v1/perf/{which}` (SPEC §3, §9.1).
pub(crate) async fn route(p: &Arc<Provider>, which: &str, q: &[(String, String)]) -> Out {
    match which {
        "metrics" => {
            let mut r = json_out(200, &catalogue());
            r.headers_mut().insert(CACHE_CONTROL, HeaderValue::from_static(CATALOGUE_CACHE));
            r
        }
        "samples" | "summary" => match query(p, which, q).await {
            Ok(r) | Err(r) => r,
        },
        _ => problem(404, "not-found", "no such route"),
    }
}

async fn query(p: &Arc<Provider>, which: &str, q: &[(String, String)]) -> Result<Out, Out> {
    let f = filter(q).map_err(Refusal::out)?;
    let limit = match http::get(q, "limit").map(str::parse::<usize>) {
        None => DEFAULT_LIMIT,
        Some(Ok(n)) if (1..=MAX_LIMIT).contains(&n) => n,
        Some(_) => {
            return Err(problem(400, "bad-query", &format!("limit must be 1 to {MAX_LIMIT}")));
        }
    };
    let by = http::get(q, "by").unwrap_or("experiment");
    let Some(by) = BY.iter().copied().find(|b| *b == by) else {
        return Err(problem(400, "bad-query", "by must be experiment, run, agents or agent"));
    };
    if by == "agent" && f.run.is_none() {
        return Err(problem(400, "bad-query", "by=agent needs run="));
    }
    // One perf query at a time host-wide: a cold cache reads every run's samples. The permit is
    // owned by the blocking work, so a client that goes away does not free it while that work
    // still runs; a query that cannot get it within PERF_WAIT is refused instead of parking.
    let permit = match tokio::time::timeout(PERF_WAIT, p.perf_permit.clone().acquire_owned()).await
    {
        Ok(Ok(permit)) => permit,
        Ok(Err(_)) => return Err(problem(503, "stopping", "the provider is shutting down")),
        Err(_) => return Err(busy()),
    };
    let (p, which) = (p.clone(), which.to_string());
    let out = blocking(move || {
        let _permit = permit;
        // never wait on the cache from a pool thread (the permit makes this uncontended)
        let mut cache = match p.perf.try_lock() {
            Ok(c) => c,
            Err(TryLockError::Poisoned(e)) => e.into_inner(),
            Err(TryLockError::WouldBlock) => return busy(),
        };
        let served = cache.served(&p.cfg.runs, |rid| f.admits_rid(rid));
        drop(cache);
        if let Some(s) = served.iter().find(|s| s.overflow && f.admits_run(s)) {
            let rid = &s.rid;
            tracing::warn!(run = %rid, "perf: refused a query covering a run over the sample cap");
            return problem(
                507,
                "too-many-samples",
                &format!(
                    "run {rid} has more than {MAX_RUN_SAMPLES} samples; filter it out with \
                     run= or experiment="
                ),
            );
        }
        if which == "samples" {
            let (body, live) = samples_body(&served, &f, limit);
            cached(bytes_out(200, "application/json", body.into()), live)
        } else {
            let (doc, live) = summary(&served, &f, by);
            cached(json_out(200, &doc), live)
        }
    })
    .await
    .map_err(Refusal::out)?;
    Ok(out)
}

#[cfg(test)]
mod tests;
