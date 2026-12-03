//! Performance records (SPEC §9.1): every latency a run's records hold, one sample per
//! measurement, built by the collector into `<run>/live/perf/` and served across every run by the
//! provider's `/v1/perf/samples`, `/v1/perf/summary` and `/v1/perf/metrics`.
//!
//! [`extract`] is a port of `scripts/perf/extract.py`, which stays the reference: for the same
//! run directory both give the same rows (the conformance test compares them exactly).
//! [`METRICS`] is the contract shared with the provider: every metric a sample can carry, its
//! unit, the record it comes from and what it means, the table of `scripts/perf/README.md`.
//! [`summarize`] is `scripts/perf/summarize.py`'s JSON document, with its nearest-rank
//! percentiles; the provider merges runs through it too.
//!
//! **The outputs** ([`Perf`]), under `<run>/live/perf/` (0700), each replaced atomically (written
//! beside, then renamed), 0600:
//!
//! - **`samples.jsonl`**: extract.py's rows for this run, one JSON object per line, in its order,
//!   matrix tags included (from the `matrix-*.json` beside the run, as extract.py reads them).
//! - **`summary.json`**: summarize.py's document over those rows split `by: "run"`, plus `run`,
//!   `base` (the row fields every sample of the run carries), `sealed`, `samples`, `skippedLines`
//!   and `overflow`. A run with more than [`MAX_RUN_SAMPLES`] samples writes no rows and `overflow:
//!   true`.
//! - **`.sources.json`**: the change key the last build used; never served.
//!
//! **When.** The outputs are rebuilt whenever a file extraction reads changed (inode, mtime or
//! length of each of [`READS`] and of the matrix files, and [`EXTRACTOR`]): while a run is live at
//! most once per [`LIVE_EVERY_MS`] or 20 times the last build's duration, whichever is longer, so a
//! large run cannot spend more than a twentieth of the collector re-reading its records; at the
//! seal at once. The key is kept in `.sources.json`, so a sealed run is extracted once, across
//! restarts too.
//!
//! **Off the poll.** A live run's build runs on a thread of its own ([`Perf`]); the stream's
//! polling thread only computes the change key and reads back the result. The seal's last build
//! runs in the polling thread, after the stream is complete.
//!
//! **Reads only.** Every record is opened read-only, without following a symlink, and only if it
//! is a regular file. JSONL records are append-only and read line by line up to [`MAX_RECORD`]
//! bytes each; a line that does not parse (a live file's torn last line) is skipped and counted,
//! as extract.py does.
//!
//! **Differences from extract.py**, all on inputs no producer writes: a string that parses to a
//! non-finite float (`"inf"`, `"nan"`) is not a number (JSON cannot carry it); an integer beyond
//! `i64` is a float; a record that is not a JSON object, or a field of the wrong JSON type, reads
//! as empty where extract.py would stop with an exception.

use std::{
    cmp::Ordering,
    collections::{BTreeMap, BTreeSet, HashMap},
    fs::{self, File, OpenOptions},
    io::{self, BufRead as _, BufReader, Read as _},
    os::unix::fs::{MetadataExt as _, OpenOptionsExt as _},
    path::{Path, PathBuf},
    time::Instant,
};

use serde_json::{json, Map, Value};

/// The most bytes read from one JSONL record; the rest of a larger file is not read.
pub const MAX_RECORD: u64 = 1 << 30;
/// The largest JSON document read whole (a cursor carries the collector's pipeline state).
pub const MAX_JSON: u64 = 64 << 20;
/// The most samples one run may have; a run with more keeps none (`overflow`), and the provider
/// refuses a query covering it (`507`).
pub const MAX_RUN_SAMPLES: usize = 5_000_000;
/// The least time between two builds of a live run's outputs, ms.
pub const LIVE_EVERY_MS: i64 = 5_000;
/// A live run waits this many times its last build's duration before the next.
const LIVE_BUILD_FACTOR: i64 = 20;

/// The extractor's revision, part of the change key: a binary whose extraction or catalogue
/// changed rebuilds every run's outputs once. Raise it with every change to the rows.
pub const EXTRACTOR: u32 = 4;
/// The directory under `live/` that holds the outputs.
pub const PERF_DIR: &str = "perf";
/// The rows.
pub const SAMPLES: &str = "samples.jsonl";
/// The per-run summary.
pub const SUMMARY: &str = "summary.json";
/// The change key of the last build.
const SOURCES: &str = ".sources.json";
/// `summary.json`'s schema.
pub const SUMMARY_SCHEMA: &str = "openswarm.perf-summary/1";
/// The fields of a row that are the sample's own; the rest is the run's base.
pub const SAMPLE_FIELDS: &[&str] =
    &["component", "metric", "value", "unit", "agent", "path", "status", "source", "req", "t"];

/// One metric of the catalogue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Metric {
    /// `vm`, `orchestrator`, `edge`, `agent`, `gateway`, `world`, `collector` or `run`.
    pub component: &'static str,
    /// The metric's name within its component.
    pub metric: &'static str,
    /// The value's unit.
    pub unit: &'static str,
    /// The record and field it is computed from.
    pub from: &'static str,
    /// What it measures.
    pub meaning: &'static str,
}

const fn m(
    component: &'static str,
    metric: &'static str,
    unit: &'static str,
    from: &'static str,
    meaning: &'static str,
) -> Metric {
    Metric { component, metric, unit, from, meaning }
}

const ORCH_FROM: &str = "timings phases `open`/`close`/`replay`/`seal` (agentless)";
const ORCH_MEANING: &str = "when present (a coming change); absent in the runs below";
const EDGE_BYTES_FROM: &str = "access `bytes_out`, `bytes_in`";
const EDGE_BYTES_MEANING: &str = "response and request size per request";
const TOKENS_FROM: &str = "`spend.jsonl`";
const TOKENS_MEANING: &str = "recorded counts per call; absent counts produce no samples";
const ACT_FROM: &str = "`stats.jsonl` `actP50Ms`, `actP95Ms`";
const ACT_MEANING: &str = "world act handling over the 2 s window; only windows with acts";
const LAG_FROM: &str = "`live/metrics.jsonl` `lagMs` per batch (`appendedAt`)";
const LAG_MEANING: &str = "when present (a coming change); absent below";
const STREAM_FROM: &str = "`live/cursor.json` `streamBytes`, `seq` (else the stream file)";
const STREAM_MEANING: &str = "size and length of the live stream";
const TOTALS_FROM: &str = "`live/row.json`, manifest `ledger.calls`, `final.json`";

/// The metric catalogue: the contract of `/v1/perf/*`, the table "Metrics and where they come
/// from" of `scripts/perf/README.md`, one entry per metric. Every sample's `(component, metric)`
/// is one of these and its unit is the entry's.
pub const METRICS: &[Metric] = &[
    m(
        "vm",
        "start_wait_ms",
        "ms",
        "timings host `start.atMs − start.ms − starting.atMs`",
        "host: `starting` until a start permit is acquired (the queue for start slots)",
    ),
    m(
        "vm",
        "start_ms",
        "ms",
        "`timings.jsonl` host `start`",
        "host: permit acquired → sandbox started + facts connected; excludes the permit wait",
    ),
    m(
        "vm",
        "start_run_ms",
        "ms",
        "timings host `start.run`",
        "host: permit acquired → `container run --detach` returned (apple; the VM exists, its guest booting) or the jailer spawned (firecracker); includes the provider's own start slot",
    ),
    m(
        "vm",
        "start_verify_ms",
        "ms",
        "timings host `start.verify`",
        "host: `start.run` → `container inspect` matched (apple) or the VMM read back (firecracker)",
    ),
    m(
        "vm",
        "start_facts_ms",
        "ms",
        "timings host `start.facts`",
        "host: `start.verify` → the facts reader handed over (it connects in the background); `start_run_ms + start_verify_ms + start_facts_ms = start_ms` exactly",
    ),
    m(
        "vm",
        "facts_first_ms",
        "ms",
        "timings host `facts.first`",
        "host: `start` ended → the guest's first parsed fact arrived (its version header: socket connect + header, not boot); after `start`, not part of it",
    ),
    m(
        "vm",
        "boot_ms",
        "ms",
        "timings guest `boot`",
        "guest claim: guest uptime when its init reported boot done",
    ),
    m(
        "vm",
        "runner_start_ms",
        "ms",
        "timings guest `runner-start`",
        "guest claim: launching the runner",
    ),
    m(
        "vm",
        "guest_ready_ms",
        "ms",
        "timings guest `ready`",
        "guest claim: runner start until ready (probes passed)",
    ),
    m(
        "vm",
        "host_ready_ms",
        "ms",
        "timings host `ready`",
        "host: `starting` until the host saw the guest ready (includes the permit wait)",
    ),
    m("vm", "runner_exit_ms", "ms", "timings guest `runner-exit`", "guest claim: runner lifetime"),
    m(
        "vm",
        "teardown_ms",
        "ms",
        "timings host `stopped` − guest `runner-exit` `atMs`",
        "host clock: runner exit received until the sandbox is stopped with proof",
    ),
    m(
        "vm",
        "stopped_ms",
        "ms",
        "timings host `stopped` − host `starting`",
        "the sandbox's whole life on the host clock",
    ),
    m(
        "orchestrator",
        "image_ms",
        "ms",
        "timings host `image` (agentless)",
        "once per run, before any start permit: the provider's `prepare` (host checks, `container image inspect`, a pull if remote); not in `start_ms`",
    ),
    m("orchestrator", "open_ms", "ms", ORCH_FROM, ORCH_MEANING),
    m("orchestrator", "close_ms", "ms", ORCH_FROM, ORCH_MEANING),
    m("orchestrator", "replay_ms", "ms", ORCH_FROM, ORCH_MEANING),
    m("orchestrator", "seal_ms", "ms", ORCH_FROM, ORCH_MEANING),
    m(
        "orchestrator",
        "record_bytes",
        "B",
        "timings `record` line `bytes`",
        "when present; absent below",
    ),
    m(
        "orchestrator",
        "first_ready_to_open",
        "ms",
        "open − earliest host `ready`",
        "how long the first ready agent waited for the world to open",
    ),
    m(
        "orchestrator",
        "last_ready_to_open",
        "ms",
        "open − latest host `ready`",
        "the orchestrator's own gap after the last agent was ready",
    ),
    m(
        "edge",
        "request_ms",
        "ms",
        "`access.jsonl` `ms`, by `path` and `status`",
        "edge request time, per request",
    ),
    m("edge", "bytes", "B", EDGE_BYTES_FROM, EDGE_BYTES_MEANING),
    m("edge", "bytes_in", "B", EDGE_BYTES_FROM, EDGE_BYTES_MEANING),
    m(
        "agent",
        "think_ms",
        "ms",
        "`access.jsonl`: an act's `at_ms` − the latest `at_ms + ms` of the same agent's \
         `/world/` requests (any status) that started strictly before the act and had ended by \
         then",
        "per `/world/act`: how long the agent took to decide between its last answer from the \
         world (a view, a wait, a rules read, an earlier act) and acting, its model round trips \
         included; `t` is the act's `at_ms`, with `agent` and `path=/world/act`; an act with no \
         earlier finished `/world/` request has no sample",
    ),
    m(
        "gateway",
        "model_rtt_ms",
        "ms",
        "`spend.jsonl` `ms`",
        "gateway request receipt until settled: body read + admission + the provider call, per \
         settled call; `t` is the receipt (`at_ms`)",
    ),
    m(
        "gateway",
        "admission_ms",
        "ms",
        "`calls.jsonl` `t − at_ms`",
        "request receipt until the dispatched line is queued for the `calls.jsonl` writer",
    ),
    m(
        "gateway",
        "refused",
        "calls",
        "spend rows with `basis: refused` and an agent",
        "one row (value 1) per refused agent call, with `status`; the agentless startup \
         `/v1/models` 401 is skipped",
    ),
    m("gateway", "input_tokens", "tokens", TOKENS_FROM, TOKENS_MEANING),
    m("gateway", "output_tokens", "tokens", TOKENS_FROM, TOKENS_MEANING),
    m("gateway", "cached_tokens", "tokens", TOKENS_FROM, TOKENS_MEANING),
    m("world", "act_p50_ms", "ms", ACT_FROM, ACT_MEANING),
    m("world", "act_p95_ms", "ms", ACT_FROM, ACT_MEANING),
    m("world", "loop_lag_p95_ms", "ms", "stats `loopLagP95Ms`", "world event-loop lag, every 2 s"),
    m("world", "requests_per_s", "1/s", "stats `requestsPerS`", "world request rate, every 2 s"),
    m("collector", "lag_p50_ms", "ms", LAG_FROM, LAG_MEANING),
    m("collector", "lag_max_ms", "ms", LAG_FROM, LAG_MEANING),
    m("collector", "stream_bytes", "B", STREAM_FROM, STREAM_MEANING),
    m("collector", "events", "events", STREAM_FROM, STREAM_MEANING),
    m(
        "run",
        "wall_ms",
        "ms",
        "`manifest.json` `wallMs` (else `live/row.json`)",
        "spec to sealed record",
    ),
    m("run", "acts", "acts", TOTALS_FROM, "run totals"),
    m("run", "calls", "calls", TOTALS_FROM, "run totals"),
];

/// The catalogue entry of `component`/`metric`.
pub fn metric(component: &str, metric: &str) -> Option<&'static Metric> {
    METRICS.iter().find(|m| m.component == component && m.metric == metric)
}

/// `/v1/perf/metrics`: the catalogue as JSON.
pub fn catalogue() -> Value {
    let metrics: Vec<Value> = METRICS
        .iter()
        .map(|m| {
            json!({"component": m.component, "metric": m.metric, "unit": m.unit,
                "from": m.from, "meaning": m.meaning})
        })
        .collect();
    json!({"schema": "openswarm.perf-metrics/1", "metrics": metrics})
}

/// A sample's number, with Python's int/float distinction (extract.py writes `7` and `7.0`
/// differently, and so does this module).
#[derive(Debug, Clone, Copy)]
pub enum Num {
    /// An integer.
    Int(i64),
    /// A finite float.
    Float(f64),
}

impl Num {
    /// extract.py's `num`: a JSON number, or a string that parses as a float; never a bool.
    pub fn of(v: Option<&Value>) -> Option<Num> {
        match v? {
            Value::Number(n) => match n.as_i64() {
                Some(i) => Some(Num::Int(i)),
                None => n.as_f64().filter(|f| f.is_finite()).map(Num::Float),
            },
            Value::String(s) => {
                s.trim().parse::<f64>().ok().filter(|f| f.is_finite()).map(Num::Float)
            }
            _ => None,
        }
    }

    /// As a float.
    pub fn f(self) -> f64 {
        match self {
            Num::Int(i) => i as f64,
            Num::Float(f) => f,
        }
    }

    /// Python truthiness: zero is false.
    fn truthy(self) -> bool {
        match self {
            Num::Int(i) => i != 0,
            Num::Float(f) => f != 0.0,
        }
    }

    fn sub(self, o: Num) -> Num {
        match (self, o) {
            (Num::Int(a), Num::Int(b)) => {
                a.checked_sub(b).map_or(Num::Float(a as f64 - b as f64), Num::Int)
            }
            _ => Num::Float(self.f() - o.f()),
        }
    }

    fn add(self, o: Num) -> Num {
        match (self, o) {
            (Num::Int(a), Num::Int(b)) => {
                a.checked_add(b).map_or(Num::Float(a as f64 + b as f64), Num::Int)
            }
            _ => Num::Float(self.f() + o.f()),
        }
    }

    /// As JSON.
    pub fn to_value(self) -> Value {
        match self {
            Num::Int(i) => i.into(),
            Num::Float(f) => serde_json::Number::from_f64(f).map_or(Value::Null, Value::Number),
        }
    }

    /// Numeric order, ints and floats compared by value.
    fn cmp(&self, o: &Num) -> Ordering {
        match (self, o) {
            (Num::Int(a), Num::Int(b)) => a.cmp(b),
            _ => self.f().partial_cmp(&o.f()).unwrap_or(Ordering::Equal),
        }
    }
}

/// Python's `a or b` over optional numbers.
fn or(a: Option<Num>, b: Option<Num>) -> Option<Num> {
    match a {
        Some(x) if x.truthy() => a,
        _ => b,
    }
}

/// Python's `sum` from `0`, left to right (CPython 3.9, extract.py's target).
fn py_sum(xs: impl IntoIterator<Item = Num>) -> Num {
    xs.into_iter().fold(Num::Int(0), Num::add)
}

/// One measurement.
#[derive(Debug, Clone)]
pub struct Sample {
    /// The catalogue entry.
    pub metric: &'static Metric,
    /// The measured value.
    pub value: Num,
    /// The agent, normalized to `agent-N`.
    pub agent: Option<String>,
    /// The request path (edge) or route (gateway).
    pub path: Option<Value>,
    /// The HTTP status.
    pub status: Option<Value>,
    /// `host` or `guest`, on vm samples.
    pub source: Option<&'static str>,
    /// The request id (`agent-N-K`, SPEC §3.2) on edge and gateway samples, so a sample joins
    /// the `edge.request` or `model.call` event with the same `src.req`.
    pub req: Option<String>,
    /// The epoch ms the measurement refers to, on the host clock.
    pub t: Option<Num>,
}

impl Sample {
    /// The sample as extract.py's row, under `base` (run, world, agents, experiment, and the
    /// matrix tags).
    pub fn row(&self, base: &Map<String, Value>) -> Value {
        let mut o = base.clone();
        o.insert("component".into(), self.metric.component.into());
        o.insert("metric".into(), self.metric.metric.into());
        o.insert("value".into(), self.value.to_value());
        o.insert("unit".into(), self.metric.unit.into());
        if let Some(a) = &self.agent {
            o.insert("agent".into(), a.clone().into());
        }
        if let Some(p) = &self.path {
            o.insert("path".into(), p.clone());
        }
        if let Some(s) = &self.status {
            o.insert("status".into(), s.clone());
        }
        if let Some(s) = self.source {
            o.insert("source".into(), s.into());
        }
        if let Some(r) = &self.req {
            o.insert("req".into(), r.clone().into());
        }
        o.insert("t".into(), self.t.map_or(Value::Null, Num::to_value));
        Value::Object(o)
    }
}

/// A row of [`Sample::row`] read back: the sample and the row's base (every field that is not
/// one of [`SAMPLE_FIELDS`]). `None` for a row that is not an object, whose metric is not in the
/// catalogue or whose value is not a number.
pub fn from_row(row: &Value) -> Option<(Sample, Map<String, Value>)> {
    let o = row.as_object()?;
    let metric = metric(o.get("component")?.as_str()?, o.get("metric")?.as_str()?)?;
    let value = o.get("value").filter(|v| v.is_number()).and_then(|v| Num::of(Some(v)))?;
    let source = match o.get("source").and_then(Value::as_str) {
        Some("host") => Some("host"),
        Some("guest") => Some("guest"),
        _ => None,
    };
    let sample = Sample {
        metric,
        value,
        agent: o.get("agent").and_then(Value::as_str).map(String::from),
        path: o.get("path").cloned(),
        status: o.get("status").cloned(),
        source,
        req: o.get("req").and_then(Value::as_str).map(String::from),
        t: Num::of(o.get("t")),
    };
    let base = o
        .iter()
        .filter(|(k, _)| !SAMPLE_FIELDS.contains(&k.as_str()))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    Some((sample, base))
}

/// One run's samples.
#[derive(Debug, Clone)]
pub struct RunSamples {
    /// `run`, `world`, `agents`, `experiment`, as extract.py derives them, then `matrix` and
    /// `index` when a matrix lists the run (its `experiment` overrides the run's own).
    pub base: Map<String, Value>,
    /// Whether the run is finished: it has a `manifest.json`, or its row is `sealed` or `failed`.
    /// A finished run's samples never change.
    pub sealed: bool,
    /// The samples, in extract.py's order.
    pub samples: Vec<Sample>,
    /// Lines skipped because they did not parse, over all records.
    pub skipped_lines: usize,
    /// The run has more than the per-run cap of samples ([`MAX_RUN_SAMPLES`]): none are kept and
    /// every query covering it is refused with `507 too-many-samples`.
    pub overflow: bool,
}
/// The files extraction reads, relative to the run directory: with the matrix files beside the
/// run, the change key.
pub const READS: &[&[&str]] = &[
    &["manifest.json"],
    &["plan.json"],
    &["live", "row.json"],
    &["timings.jsonl"],
    &["live", "stream.jsonl"],
    &["live", "cursor.json"],
    &["access.jsonl"],
    &["spend.jsonl"],
    &["calls.jsonl"],
    &["stats.jsonl"],
    &["live", "metrics.jsonl"],
    &["final.json"],
];

/// What identifies one version of a file: its inode, mtime (s, ns) and length.
pub type Version = (u64, i64, i64, u64);

/// Open `path` for reading: no symlink, and only a regular file (`O_NONBLOCK` keeps a planted
/// FIFO from blocking the open).
pub fn open_regular(path: &Path) -> io::Result<File> {
    let f = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    if !f.metadata()?.file_type().is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a regular file"));
    }
    Ok(f)
}

/// The version of the regular file at `path`, `None` when there is none.
fn version_of(path: &Path) -> Option<Version> {
    let m = open_regular(path).ok()?.metadata().ok()?;
    Some((m.ino(), m.mtime(), m.mtime_nsec(), m.len()))
}

/// A JSON document of at most [`MAX_JSON`] bytes, as an object; missing, malformed or not an
/// object is empty.
fn read_object(path: &Path) -> Map<String, Value> {
    let Ok(f) = open_regular(path) else { return Map::new() };
    let mut buf = Vec::new();
    if f.take(MAX_JSON + 1).read_to_end(&mut buf).is_err() || buf.len() as u64 > MAX_JSON {
        return Map::new();
    }
    match serde_json::from_slice(&buf) {
        Ok(Value::Object(o)) => o,
        _ => Map::new(),
    }
}

/// The change key of the run `dir`: the version of every file of [`READS`], then each matrix
/// file beside it with its version.
pub fn key(dir: &Path) -> Value {
    key_of(dir, &matrix_files(dir.parent().unwrap_or(Path::new("."))))
}

/// [`key`] with the matrix files already listed.
fn key_of(dir: &Path, matrix: &[(String, PathBuf)]) -> Value {
    let reads: Vec<Value> = READS
        .iter()
        .map(|rel| {
            let p = rel.iter().fold(dir.to_path_buf(), |p, c| p.join(c));
            json!(version_of(&p))
        })
        .collect();
    let matrix: Vec<Value> = matrix.iter().map(|(n, p)| json!([n, version_of(p)])).collect();
    json!({"extractor": EXTRACTOR, "reads": reads, "matrix": matrix})
}

/// Python truthiness of a JSON value.
fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

/// Python's `a or b`.
fn or_v<'a>(a: Option<&'a Value>, b: Option<&'a Value>) -> Option<&'a Value> {
    if truthy(a) {
        a
    } else {
        b
    }
}

/// The object at `v`, else empty (`x or {}`).
fn obj(v: Option<&Value>) -> Map<String, Value> {
    match v {
        Some(Value::Object(o)) => o.clone(),
        _ => Map::new(),
    }
}

/// extract.py's `request_id`: the request id in its canonical spelling (`agent-N-K`), the
/// namespace of an older record's `local/agent-N-K` stripped; `None` when absent or empty.
pub fn request_id(raw: Option<&Value>) -> Option<String> {
    let raw = raw?.as_str().filter(|s| !s.is_empty())?;
    Some(raw.rsplit('/').next().unwrap_or(raw).to_string())
}

/// extract.py's `agent_name`: `local/agent-05` is `agent-5`; a name without `agent<N>` at its
/// end is its last `/` component.
pub fn agent_name(raw: Option<&Value>) -> Option<String> {
    let raw = raw?.as_str().filter(|s| !s.is_empty())?;
    let tail = raw.rsplit('/').next().unwrap_or(raw);
    // AGENT_RE = agent-?0*(\d+)$, searched: some "agent" followed by an optional '-' and only
    // ASCII digits to the end
    for (i, _) in tail.match_indices("agent") {
        let rest = &tail[i + 5..];
        let digits = rest.strip_prefix('-').unwrap_or(rest);
        if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
            let n = digits.trim_start_matches('0');
            return Some(format!("agent-{}", if n.is_empty() { "0" } else { n }));
        }
    }
    Some(tail.to_string())
}

struct Ex<'a> {
    dir: &'a Path,
    out: Vec<Sample>,
    skipped: usize,
    max: usize,
    overflow: bool,
}

/// A sample's optional fields.
#[derive(Default, Clone)]
struct Extra {
    agent: Option<String>,
    path: Option<Value>,
    status: Option<Value>,
    source: Option<&'static str>,
    req: Option<String>,
}

/// extract.py keeps an extra field unless it is `None` or `""`.
fn kept(v: Option<&Value>) -> Option<Value> {
    match v {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if s.is_empty() => None,
        Some(v) => Some(v.clone()),
    }
}

impl Ex<'_> {
    fn path(&self, rel: &[&str]) -> PathBuf {
        rel.iter().fold(self.dir.to_path_buf(), |p, c| p.join(c))
    }

    /// A JSON document as an object; missing, malformed or not an object is empty.
    fn json(&self, rel: &[&str]) -> Map<String, Value> {
        read_object(&self.path(rel))
    }

    /// Call `f` on every JSON object line of `rel`, up to [`MAX_RECORD`] bytes. Returns how many
    /// objects there were.
    fn each(&mut self, rel: &[&str], mut f: impl FnMut(&mut Self, &Map<String, Value>)) -> usize {
        // missing or unreadable reads as empty, as in extract.py
        let Ok(file) = open_regular(&self.path(rel)) else { return 0 };
        let mut r = BufReader::new(file.take(MAX_RECORD));
        let (mut buf, mut n) = (Vec::new(), 0);
        loop {
            buf.clear();
            match r.read_until(b'\n', &mut buf) {
                Ok(0) => break,
                Ok(_) => {}
                Err(_) => break,
            }
            let line = buf.trim_ascii();
            if line.is_empty() {
                continue;
            }
            match serde_json::from_slice::<Value>(line) {
                Ok(Value::Object(o)) => {
                    n += 1;
                    f(self, &o);
                }
                Ok(_) => {}
                // a torn last line of a live file is normal
                Err(_) => self.skipped += 1,
            }
        }
        n
    }

    fn emit(&mut self, component: &str, name: &str, value: Option<Num>, t: Option<Num>, x: Extra) {
        let Some(value) = value else { return };
        if self.out.len() >= self.max {
            self.overflow = true;
            return;
        }
        let Some(metric) = metric(component, name) else {
            debug_assert!(false, "{component}/{name} is not in the catalogue");
            return;
        };
        self.out.push(Sample {
            metric,
            value,
            agent: x.agent.filter(|a| !a.is_empty()),
            path: x.path,
            status: x.status,
            source: x.source,
            req: x.req,
            t,
        });
    }

    // -- vm and orchestrator: timings.jsonl
    fn timings(&mut self) -> (HashMap<&'static str, Num>, Vec<Num>) {
        let mut starting: HashMap<String, Num> = HashMap::new();
        let mut exits: HashMap<String, Num> = HashMap::new();
        let mut readies = Vec::new();
        let mut orch = HashMap::new();
        self.each(&["timings.jsonl"], |ex, d| {
            let phase = d.get("phase").and_then(Value::as_str);
            let src = d.get("source").and_then(Value::as_str);
            let at = Num::of(d.get("atMs"));
            let agent = agent_name(d.get("agent")).filter(|a| !a.is_empty());
            let orch_phase = match phase {
                Some(p @ ("open" | "close" | "replay" | "seal" | "image")) => Some(p),
                _ => None,
            };
            if phase == Some("record") ||
                (orch_phase.is_none() && d.contains_key("bytes") && agent.is_none())
            {
                ex.emit(
                    "orchestrator",
                    "record_bytes",
                    Num::of(d.get("bytes")),
                    at,
                    Extra::default(),
                );
                return;
            }
            if let Some(p) = orch_phase &&
                agent.is_none()
            {
                let (p, name) = match p {
                    "open" => ("open", "open_ms"),
                    "close" => ("close", "close_ms"),
                    "replay" => ("replay", "replay_ms"),
                    "image" => ("image", "image_ms"),
                    _ => ("seal", "seal_ms"),
                };
                ex.emit("orchestrator", name, Num::of(d.get("ms")), at, Extra::default());
                if let Some(at) = at {
                    orch.insert(p, at);
                }
                return;
            }
            let Some(agent) = agent else { return };
            let host = |source| Extra {
                agent: Some(agent.clone()),
                source: Some(source),
                ..Extra::default()
            };
            match (src, phase) {
                (Some("host"), Some("starting")) if at.is_some() => {
                    starting.insert(agent.clone(), at.unwrap_or(Num::Int(0)));
                }
                (Some("host"), Some("stopped")) => {
                    if let Some(at) = at {
                        if let Some(s) = starting.get(&agent) {
                            ex.emit("vm", "stopped_ms", Some(at.sub(*s)), Some(at), host("host"));
                        }
                        if let Some(e) = exits.get(&agent) {
                            ex.emit("vm", "teardown_ms", Some(at.sub(*e)), Some(at), host("host"));
                        }
                    }
                }
                (Some(s), Some(p)) => {
                    let (source, name) = match (s, p) {
                        ("host", "start") => ("host", "start_ms"),
                        ("host", "start.run") => ("host", "start_run_ms"),
                        ("host", "start.verify") => ("host", "start_verify_ms"),
                        ("host", "start.facts") => ("host", "start_facts_ms"),
                        ("host", "facts.first") => ("host", "facts_first_ms"),
                        ("host", "ready") => ("host", "host_ready_ms"),
                        ("guest", "boot") => ("guest", "boot_ms"),
                        ("guest", "ready") => ("guest", "guest_ready_ms"),
                        ("guest", "runner-start") => ("guest", "runner_start_ms"),
                        ("guest", "runner-exit") => ("guest", "runner_exit_ms"),
                        _ => return,
                    };
                    if name == "start_ms" &&
                        let Some(at) = at &&
                        let Some(s) = starting.get(&agent) &&
                        let Some(ms) = Num::of(d.get("ms"))
                    {
                        // starting -> permit acquired: the wait for a start slot
                        let wait = at.sub(ms).sub(*s);
                        ex.emit("vm", "start_wait_ms", Some(wait), Some(at.sub(ms)), host("host"));
                    }
                    ex.emit("vm", name, Num::of(d.get("ms")), at, host(source));
                    if let Some(at) = at {
                        if name == "host_ready_ms" {
                            readies.push(at);
                        }
                        if name == "runner_exit_ms" {
                            exits.insert(agent.clone(), at);
                        }
                    }
                }
                _ => {}
            }
        });
        (orch, readies)
    }

    /// The `open` timing, else the stream's first `world.open`, else the cursor's merge open_t.
    fn open_t(
        &mut self,
        orch: &HashMap<&'static str, Num>,
        cursor: &Map<String, Value>,
    ) -> Option<Num> {
        if let Some(t) = orch.get("open") {
            return Some(*t);
        }
        let mut found: Option<Option<Num>> = None;
        self.each(&["live", "stream.jsonl"], |_, d| {
            if found.is_none() && d.get("kind").and_then(Value::as_str) == Some("world.open") {
                found = Some(Num::of(d.get("t")));
            }
        });
        if let Some(t) = found {
            return t;
        }
        let merge = obj(obj(cursor.get("pipeline")).get("merge"));
        Num::of(merge.get("open_t"))
    }

    fn orchestrator(&mut self, opened_at: Option<Num>, readies: &[Num]) {
        let (Some(opened_at), Some(first)) = (opened_at, readies.iter().min_by(|a, b| a.cmp(b)))
        else {
            return
        };
        let last = readies.iter().rev().max_by(|a, b| a.cmp(b)).copied().unwrap_or(*first);
        let first = *first;
        self.emit(
            "orchestrator",
            "first_ready_to_open",
            Some(opened_at.sub(first)),
            Some(opened_at),
            Extra::default(),
        );
        self.emit(
            "orchestrator",
            "last_ready_to_open",
            Some(opened_at.sub(last)),
            Some(opened_at),
            Extra::default(),
        );
    }

    // -- edge: access.jsonl
    fn edge(&mut self) {
        // for think_ms: every agent's request ends, and its acts in file order
        let mut ends: HashMap<String, Vec<(Num, Num)>> = HashMap::new();
        let mut acts: Vec<(String, Num)> = Vec::new();
        self.each(&["access.jsonl"], |ex, d| {
            if let Some(agent) = agent_name(d.get("agent")).filter(|a| !a.is_empty()) &&
                let (Some(at), Some(ms)) = (Num::of(d.get("at_ms")), Num::of(d.get("ms")))
            {
                let p = d.get("path").and_then(Value::as_str).unwrap_or_default();
                let p = p.split('?').next().unwrap_or_default();
                // only world requests bound think time; model calls fall inside it
                if p.starts_with("/world/") {
                    ends.entry(agent.clone()).or_default().push((at.add(ms), at));
                    if p == "/world/act" {
                        acts.push((agent, at));
                    }
                }
            }
            let (at, ms) = (Num::of(d.get("at_ms")), Num::of(d.get("ms")));
            let path = d
                .get("path")
                .and_then(Value::as_str)
                .map(|p| p.split('?').next().unwrap_or(p))
                .filter(|p| !p.is_empty())
                .map(|p| Value::String(p.into()));
            let x = Extra {
                agent: agent_name(d.get("agent")),
                path,
                status: kept(d.get("status")),
                source: None,
                req: request_id(d.get("request")),
            };
            let end = match (at, ms) {
                (Some(a), Some(m)) => Some(a.add(m)),
                _ => at,
            };
            ex.emit("edge", "request_ms", ms, end, x.clone());
            ex.emit("edge", "bytes", Num::of(d.get("bytes_out")), end, x.clone());
            ex.emit("edge", "bytes_in", Num::of(d.get("bytes_in")), at, x);
        });
        self.think(ends, acts);
    }

    // -- agent: access.jsonl, derived
    /// `think_ms`: per `/world/act`, its start minus the latest end of the same agent's edge
    /// `/world/` requests (any status) that started strictly before it and had ended by then, as
    /// extract.py's `think`.
    fn think(&mut self, mut ends: HashMap<String, Vec<(Num, Num)>>, acts: Vec<(String, Num)>) {
        for xs in ends.values_mut() {
            xs.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        }
        for (agent, at) in acts {
            let xs = &ends[&agent];
            // bisect_right: the requests that ended at or before this act started
            let mut i = xs.partition_point(|e| e.0.cmp(&at) != Ordering::Greater);
            // one that started at the act's own at_ms (the act itself when its ms is 0) is not
            // earlier
            while i > 0 && xs[i - 1].1.cmp(&at) != Ordering::Less {
                i -= 1;
            }
            if i > 0 {
                let x = Extra {
                    agent: Some(agent.clone()),
                    path: Some(Value::String("/world/act".into())),
                    ..Extra::default()
                };
                self.emit("agent", "think_ms", Some(at.sub(xs[i - 1].0)), Some(at), x);
            }
        }
    }

    // -- gateway: spend.jsonl + calls.jsonl
    fn gateway(&mut self) {
        self.each(&["spend.jsonl"], |ex, d| {
            let at = Num::of(d.get("at_ms"));
            let agent = agent_name(d.get("agent")).filter(|a| !a.is_empty());
            let x = Extra {
                agent: agent.clone(),
                path: kept(d.get("route")),
                status: kept(d.get("status")),
                source: None,
                req: request_id(d.get("request")),
            };
            if d.get("basis").and_then(Value::as_str) == Some("refused") {
                // The agentless startup /v1/models 401 is the gateway's own key check, not a call.
                // A refusal of an agent's call (429, policy, ...) is a count: value 1 per refusal.
                if agent.is_some() {
                    ex.emit("gateway", "refused", Some(Num::Int(1)), at, x);
                }
                return;
            }
            for (name, field) in [
                ("model_rtt_ms", "ms"),
                ("input_tokens", "input_tokens"),
                ("output_tokens", "output_tokens"),
                ("cached_tokens", "cached_tokens"),
            ] {
                ex.emit("gateway", name, Num::of(d.get(field)), at, x.clone());
            }
        });
        self.each(&["calls.jsonl"], |ex, d| {
            match d.get("phase") {
                None | Some(Value::Null) => {}
                Some(Value::String(s)) if s == "dispatched" => {}
                _ => return,
            }
            if let (Some(at), Some(t)) = (Num::of(d.get("at_ms")), Num::of(d.get("t"))) {
                let x = Extra {
                    agent: agent_name(d.get("agent")),
                    req: request_id(d.get("request")),
                    ..Extra::default()
                };
                ex.emit("gateway", "admission_ms", Some(t.sub(at)), Some(t), x);
            }
        });
    }

    // -- world: stats.jsonl
    fn world(&mut self) {
        self.each(&["stats.jsonl"], |ex, d| {
            let t = Num::of(d.get("t"));
            let positive = |k| Num::of(d.get(k)).is_some_and(|n| n.f() > 0.0);
            // act percentiles are 0.0 placeholders in windows with no act
            if positive("actionsPerS") || positive("actP95Ms") {
                ex.emit("world", "act_p50_ms", Num::of(d.get("actP50Ms")), t, Extra::default());
                ex.emit("world", "act_p95_ms", Num::of(d.get("actP95Ms")), t, Extra::default());
            }
            ex.emit(
                "world",
                "loop_lag_p95_ms",
                Num::of(d.get("loopLagP95Ms")),
                t,
                Extra::default(),
            );
            ex.emit("world", "requests_per_s", Num::of(d.get("requestsPerS")), t, Extra::default());
        });
    }

    // -- collector: live/
    fn collector(&mut self, cursor: &Map<String, Value>, row: &Map<String, Value>) {
        self.each(&["live", "metrics.jsonl"], |ex, d| {
            let t = or(Num::of(d.get("appendedAt")), Num::of(d.get("t")));
            let (mut p50, mut mx) = (None, None);
            match d.get("lagMs") {
                Some(Value::Array(a)) => {
                    let mut xs: Vec<Num> = a.iter().filter_map(|x| Num::of(Some(x))).collect();
                    xs.sort_by(Num::cmp);
                    if let Some(last) = xs.last() {
                        (p50, mx) = (Some(xs[(xs.len() - 1) / 2]), Some(*last));
                    }
                }
                Some(Value::Object(o)) => {
                    (p50, mx) = (Num::of(o.get("p50")), Num::of(o.get("max")))
                }
                lag => {
                    if let Some(n) = Num::of(lag) {
                        (p50, mx) = (Some(n), Some(n));
                    }
                }
            }
            let p50 = Num::of(d.get("lagP50Ms")).or(p50);
            let mx = Num::of(d.get("lagMaxMs")).or(mx);
            ex.emit("collector", "lag_p50_ms", p50, t, Extra::default());
            ex.emit("collector", "lag_max_ms", mx, t, Extra::default());
        });
        let sealed = Num::of(row.get("sealed"));
        let stream = self.path(&["live", "stream.jsonl"]);
        let size = Num::of(cursor.get("streamBytes")).or_else(|| {
            open_regular(&stream)
                .and_then(|f| f.metadata())
                .ok()
                .map(|m| i64::try_from(m.len()).map_or(Num::Float(m.len() as f64), Num::Int))
        });
        self.emit("collector", "stream_bytes", size, sealed, Extra::default());
        let events = Num::of(cursor.get("seq")).or_else(|| count_lines(&stream).map(Num::Int));
        self.emit("collector", "events", events, sealed, Extra::default());
    }

    // -- run totals
    fn totals(&mut self, m: &Map<String, Value>, row: &Map<String, Value>) {
        let end = or(Num::of(m.get("endedAtMs")), Num::of(row.get("sealed")));
        let wall = if m.contains_key("wallMs") { m.get("wallMs") } else { row.get("wallMs") };
        self.emit("run", "wall_ms", Num::of(wall), end, Extra::default());
        let acts = match row.get("acts") {
            None | Some(Value::Null) => match self.json(&["final.json"]).get("actionsUsed") {
                Some(Value::Object(used)) => {
                    Some(py_sum(used.values().filter_map(|v| Num::of(Some(v)))))
                }
                _ => None,
            },
            a => Num::of(a),
        };
        self.emit("run", "acts", acts, end, Extra::default());
        let calls = if m.is_empty() { None } else { obj(m.get("ledger")).get("calls").cloned() };
        let calls = match calls {
            None | Some(Value::Null) => Num::of(row.get("calls")),
            c => Num::of(c.as_ref()),
        };
        self.emit("run", "calls", calls, end, Extra::default());
    }
}

/// How many lines `path` has (a last line without a newline counts), up to [`MAX_RECORD`] bytes.
fn count_lines(path: &Path) -> Option<i64> {
    let f = open_regular(path).ok()?;
    let mut r = f.take(MAX_RECORD);
    let (mut buf, mut n, mut last) = (vec![0u8; 64 << 10], 0i64, b'\n');
    loop {
        match r.read(&mut buf) {
            Ok(0) => break,
            Ok(k) => {
                n += buf[..k].iter().filter(|b| **b == b'\n').count() as i64;
                last = buf[k - 1];
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
    Some(if last == b'\n' { n } else { n + 1 })
}

/// The samples of the run directory `dir`, as extract.py gives them, its matrix tags included
/// ([`matrix_tags`]). Reads only; every record is optional.
pub fn extract(dir: &Path) -> RunSamples {
    extract_capped(dir, MAX_RUN_SAMPLES)
}

/// [`extract`], keeping at most `max_samples` samples: a run with more keeps none and says
/// [`RunSamples::overflow`].
pub fn extract_capped(dir: &Path, max_samples: usize) -> RunSamples {
    let rid = dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let mut ex = Ex { dir, out: Vec::new(), skipped: 0, max: max_samples, overflow: false };
    let manifest = ex.json(&["manifest.json"]);
    let plan = ex.json(&["plan.json"]);
    let row = ex.json(&["live", "row.json"]);
    let cursor = ex.json(&["live", "cursor.json"]);
    let spec = obj(manifest.get("spec"));
    let plan_world = obj(plan.get("world"));
    let world = or_v(or_v(spec.get("world"), plan_world.get("name")), row.get("world"));
    let plan_agents = match plan.get("agents") {
        Some(Value::Array(a)) => a.len(),
        Some(Value::Object(o)) => o.len(),
        Some(Value::String(s)) if !s.is_empty() => s.chars().count(),
        _ => 0,
    };
    let plan_agents = Value::from(plan_agents);
    let agents = or_v(or_v(spec.get("agents"), Some(&plan_agents)), row.get("agents"));
    let experiment = or_v(or_v(spec.get("name"), plan.get("spec")), row.get("name"));
    let mut base = Map::new();
    base.insert("run".into(), rid.as_str().into());
    base.insert("world".into(), world.cloned().unwrap_or(Value::Null));
    base.insert("agents".into(), agents.cloned().unwrap_or(Value::Null));
    base.insert("experiment".into(), experiment.cloned().unwrap_or(Value::Null));
    base.extend(matrix_tags(dir));

    let (orch, readies) = ex.timings();
    let opened_at = ex.open_t(&orch, &cursor);
    ex.orchestrator(opened_at, &readies);
    ex.edge();
    ex.gateway();
    ex.world();
    ex.collector(&cursor, &row);
    ex.totals(&manifest, &row);
    let finished = matches!(row.get("state").and_then(Value::as_str), Some("sealed" | "failed"));
    let sealed = !manifest.is_empty() || finished;
    if ex.overflow {
        ex.out = Vec::new();
    }
    RunSamples { base, sealed, samples: ex.out, skipped_lines: ex.skipped, overflow: ex.overflow }
}

/// The `matrix-*.json` files of the runs directory `runs`, sorted by name.
fn matrix_files(runs: &Path) -> Vec<(String, PathBuf)> {
    let Ok(dir) = fs::read_dir(runs) else { return Vec::new() };
    let mut names: Vec<String> = dir
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .filter(|n| n.starts_with("matrix-") && n.ends_with(".json"))
        .collect();
    names.sort();
    names.into_iter().map(|n| (n.clone(), runs.join(n))).collect()
}

/// extract.py's `matrix_index`: `matrix`, `index` and `experiment` from the first `matrix-*.json`
/// beside the run `dir` (by name) that lists it. These override the run's own `experiment`.
pub fn matrix_tags(dir: &Path) -> Map<String, Value> {
    let Some(rid) = dir.file_name().and_then(|n| n.to_str()) else { return Map::new() };
    for (n, p) in matrix_files(dir.parent().unwrap_or(Path::new("."))) {
        let m = read_object(&p);
        let Some(Value::Array(rs)) = m.get("runs") else { continue };
        let Some(r) = rs.iter().find(|r| r.get("run").and_then(Value::as_str) == Some(rid)) else {
            continue;
        };
        let mut t = Map::new();
        t.insert("matrix".into(), n[..n.len() - 5].into());
        for (k, v) in [("index", r.get("index")), ("experiment", m.get("experiment"))] {
            if let Some(v) = v.filter(|v| !v.is_null()) {
                t.insert(k.into(), v.clone());
            }
        }
        return t;
    }
    Map::new()
}

/// The grouping a summary splits by.
pub const BY: &[&str] = &["experiment", "run", "agents", "agent"];

/// Nearest-rank percentile of a sorted, non-empty slice: the ⌈p/100·n⌉-th smallest.
pub fn pct(xs: &[Num], p: u32) -> Num {
    let k = ((f64::from(p) / 100.0 * xs.len() as f64).ceil() as usize).max(1);
    xs[k - 1]
}

/// summarize.py's `stats`: n, p50, p90, p95, p99, max, min, mean.
fn stats(mut xs: Vec<Num>) -> Value {
    xs.sort_by(Num::cmp);
    let mut o = Map::new();
    o.insert("n".into(), xs.len().into());
    for p in [50, 90, 95, 99] {
        o.insert(format!("p{p}"), pct(&xs, p).to_value());
    }
    o.insert("max".into(), xs[xs.len() - 1].to_value());
    o.insert("min".into(), xs[0].to_value());
    let mean = py_sum(xs.iter().copied()).f() / xs.len() as f64;
    o.insert("mean".into(), Num::Float(mean).to_value());
    Value::Object(o)
}

/// Python's `str` of a group value.
fn py_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::Number(n) if n.is_f64() => {
            let f = n.as_f64().unwrap_or_default();
            if f.fract() == 0.0 && f.abs() < 1e16 {
                format!("{f:.1}")
            } else {
                f.to_string()
            }
        }
        v => v.to_string(),
    }
}

/// summarize.py's JSON document (`openswarm.perf-summary/1`) over the samples of every run
/// given (each with its base), split by the base field `by`, edge metrics also by path. Merging
/// runs is the same as summarizing their rows together: every statistic is recomputed over all
/// the samples of a group, never combined from per-run percentiles.
pub fn summarize<'a, R, S>(runs: R, by: &str) -> Value
where
    R: IntoIterator<Item = (&'a Map<String, Value>, S)>,
    S: IntoIterator<Item = &'a Sample>,
{
    type Key = (&'static str, &'static str, Option<String>);
    type Group = (&'static Metric, Option<Value>, BTreeMap<String, Vec<Num>>);
    let mut groups: BTreeMap<Key, Group> = BTreeMap::new();
    let mut cols = BTreeSet::new();
    for (base, samples) in runs {
        let g = base.get(by).filter(|v| !v.is_null()).map_or_else(|| "(none)".to_string(), py_str);
        for x in samples {
            // `agent` is a sample's own field, not the run's
            let g = match (by, &x.agent) {
                ("agent", Some(a)) => a.clone(),
                ("agent", None) => "(none)".to_string(),
                _ => g.clone(),
            };
            let path = if x.metric.component == "edge" { x.path.clone() } else { None };
            let key = (x.metric.component, x.metric.metric, path.as_ref().map(py_str));
            cols.insert(g.clone());
            let e = groups.entry(key).or_insert_with(|| (x.metric, path, BTreeMap::new()));
            e.2.entry(g.clone()).or_default().push(x.value);
        }
    }
    let metrics: Vec<Value> = groups
        .into_values()
        .map(|(m, path, by_group)| {
            let mut o = Map::new();
            o.insert("component".into(), m.component.into());
            o.insert("metric".into(), m.metric.into());
            o.insert("unit".into(), m.unit.into());
            if let Some(p) = path {
                o.insert("path".into(), p);
            }
            let all: Vec<Num> = by_group.values().flatten().copied().collect();
            if let Value::Object(st) = stats(all) {
                o.extend(st);
            }
            let per: Map<String, Value> =
                by_group.into_iter().map(|(g, xs)| (g, stats(xs))).collect();
            o.insert("by".into(), Value::Object(per));
            Value::Object(o)
        })
        .collect();
    json!({"schema": SUMMARY_SCHEMA, "by": by, "groups": cols,
        "percentiles": "nearest-rank, exact over sorted samples", "metrics": metrics})
}

/// One run's `live/perf/` outputs, rebuilt when their sources change (see the module docs).
///
/// **Its own thread.** A live run's build runs on a thread of its own ([`Perf::step`] starts it
/// and later joins it), so extraction never holds up the stream's poll: the polling thread only
/// computes the change key and reads back what was built. At most one build runs at a time; its
/// handle is kept and joined, on [`Perf::finish`] (the seal, in the polling thread) or on drop.
/// A build's next turn is fixed before it starts (at least [`LIVE_EVERY_MS`] later, then 20
/// times its duration once it is known), so a build that fails is retried only then, never in a
/// loop.
#[derive(Debug, Default)]
pub struct Perf {
    /// The change key of the last build, from `.sources.json` after a restart.
    built: Option<Value>,
    loaded: bool,
    /// The earliest wall time (unix ms) a live run is built again.
    next_at: i64,
    /// The matrix files beside the run, listed again only when the runs directory changed.
    matrix: Option<(Option<Version>, MatrixFiles)>,
    /// The build in flight: its key, when it started (unix ms) and its thread.
    running: Option<Running>,
    /// A test hook: every build sleeps this long first.
    #[cfg(test)]
    pub(crate) delay: std::time::Duration,
}

/// The matrix files of a runs directory: name and path.
type MatrixFiles = Vec<(String, PathBuf)>;

#[derive(Debug)]
struct Running {
    key: Value,
    started: i64,
    thread: std::thread::JoinHandle<io::Result<i64>>,
}

impl Perf {
    /// Rebuild `<live>/perf/` of the run `dir` if its sources changed and a build is due at wall
    /// time `now` (unix ms), on the build thread; `finished` (the collector has written the
    /// run's last event, row and snapshot) builds at once and waits ([`Perf::finish`]). Returns
    /// whether a build completed in this call; an error is the failure of a build that ended.
    pub fn step(&mut self, dir: &Path, live: &Path, now: i64, finished: bool) -> io::Result<bool> {
        if finished {
            return self.finish(dir, live);
        }
        let done = match &self.running {
            Some(r) if r.thread.is_finished() => self.reap(),
            _ => Ok(false),
        };
        if self.running.is_some() || now < self.next_at {
            return done;
        }
        self.load(live);
        // the key before the read: a file that changes during it makes a later step build again
        let key = self.key(dir);
        if self.built.as_ref() == Some(&key) {
            return done;
        }
        // fixed before the build: a failed one waits its turn like any other
        self.next_at = now + LIVE_EVERY_MS;
        let (d, l, k) = (dir.to_path_buf(), live.to_path_buf(), key.clone());
        #[cfg(test)]
        let delay = self.delay;
        let thread =
            std::thread::Builder::new().name("openswarm-perf".into()).spawn(move || {
                #[cfg(test)]
                std::thread::sleep(delay);
                build(&d, &l, &k)
            })?;
        self.running = Some(Running { key, started: now, thread });
        done
    }

    /// Wait for the build in flight, if any. Whether one completed.
    pub fn wait(&mut self) -> io::Result<bool> {
        if self.running.is_some() {
            self.reap()
        } else {
            Ok(false)
        }
    }

    /// The seal: wait for the build in flight, then build in this thread if the sources changed
    /// since. Whether a build completed.
    pub fn finish(&mut self, dir: &Path, live: &Path) -> io::Result<bool> {
        let waited = self.wait();
        self.load(live);
        let key = self.key(dir);
        if self.built.as_ref() == Some(&key) {
            return waited;
        }
        build(dir, live, &key)?;
        self.built = Some(key);
        Ok(true)
    }

    /// Join the finished (or, from [`Perf::wait`], the running) build and take its result.
    fn reap(&mut self) -> io::Result<bool> {
        let Some(r) = self.running.take() else { return Ok(false) };
        let took =
            r.thread.join().map_err(|_| io::Error::other("the performance build panicked"))??;
        self.next_at = self.next_at.max(r.started + LIVE_BUILD_FACTOR * took);
        self.built = Some(r.key);
        Ok(true)
    }

    fn load(&mut self, live: &Path) {
        if !self.loaded {
            self.loaded = true;
            self.built = fs::read(live.join(PERF_DIR).join(SOURCES))
                .ok()
                .and_then(|b| serde_json::from_slice(&b).ok());
        }
    }

    /// The change key of `dir`, the runs directory listed again only when its own version
    /// changed (a matrix file added, removed or renamed into place).
    fn key(&mut self, dir: &Path) -> Value {
        let runs = dir.parent().unwrap_or(Path::new("."));
        let v = fs::metadata(runs).ok().map(|m| (m.ino(), m.mtime(), m.mtime_nsec(), m.len()));
        match &self.matrix {
            Some((seen, _)) if *seen == v && v.is_some() => {}
            _ => self.matrix = Some((v, matrix_files(runs))),
        }
        key_of(dir, self.matrix.as_ref().map_or(&[][..], |(_, m)| m))
    }
}

impl Drop for Perf {
    fn drop(&mut self) {
        // a build in flight finishes its atomic replaces before the collector goes
        let _ = self.wait();
    }
}

/// Extract `dir` and replace `<live>/perf/` with the result, recording `key`; the build's
/// duration, ms.
fn build(dir: &Path, live: &Path, key: &Value) -> io::Result<i64> {
    let out = live.join(PERF_DIR);
    let began = Instant::now();
    let r = extract(dir);
    crate::collector::private_dir(&out)?;
    crate::collector::replace(&out.join(SAMPLES), |w| {
        for x in &r.samples {
            serde_json::to_writer(&mut *w, &x.row(&r.base))?;
            w.write_all(b"\n")?;
        }
        Ok(())
    })?;
    let mut doc = summarize([(&r.base, &r.samples)], "run");
    if let Some(o) = doc.as_object_mut() {
        o.insert("run".into(), r.base.get("run").cloned().unwrap_or(Value::Null));
        o.insert("base".into(), Value::Object(r.base.clone()));
        o.insert("sealed".into(), r.sealed.into());
        o.insert("samples".into(), r.samples.len().into());
        o.insert("skippedLines".into(), r.skipped_lines.into());
        o.insert("overflow".into(), r.overflow.into());
    }
    crate::collector::replace(&out.join(SUMMARY), |w| {
        serde_json::to_writer(&mut *w, &doc)?;
        w.write_all(b"\n")
    })?;
    crate::collector::replace(&out.join(SOURCES), |w| {
        serde_json::to_writer(&mut *w, key).map_err(io::Error::from)
    })?;
    if r.overflow {
        eprintln!(
            "openswarm collector: {} has more than {MAX_RUN_SAMPLES} performance samples; none \
             are written",
            dir.display()
        );
    }
    Ok(began.elapsed().as_millis() as i64)
}

#[cfg(test)]
mod tests;
