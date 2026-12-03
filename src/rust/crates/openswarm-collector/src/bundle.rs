//! The archive bundle (ADR-0006, LIVE_API §3.5, #8 A2): one file per sealed run,
//! `<run>/archive/bundle.tar.zst`, written by the collector once the run is sealed and its live
//! data is final. It holds the live data (final), the call bodies when recorded, the performance
//! projections, the verifiers' results, the record screened of key, secret and socket paths
//! ([`crate::screen`]), and last `bundle.json`: every member's name, size, sha256 and schema, the
//! manifest's record digest table, the screening replacements and the bundle digest. Before the
//! verifiers' results it holds `provenance.json`, what the run ran on ([`crate::provenance`]).
//!
//! **Seal boundary.** The collector writes the bundle only when its pipeline is done, which is when
//! the run's manifest exists; the orchestrator publishes the manifest after the world sealed, the
//! replay check wrote `replay.json` and the stop proofs were gathered, so the bundle never freezes
//! before that evidence. Nothing here runs while a run plays.
//!
//! **Partial runs** (#8 A13). A run whose seal says it failed (`outcome.ok` false), or that ended
//! without a seal at all ([`write_unsealed`], the collector's `--final` pack), gets a bundle too,
//! through the same members and the same screening: `bundle.json` says `partial: true` and names
//! its first failure ([`Label`]). An unsealed run's members carry the pack time, so its bundle is
//! not byte-reproducible the way a sealed run's is.
//!
//! **Deterministic.** Members come in a fixed order ([`RECORD_FILES`] and the lists below), as a
//! ustar with mode 0644, uid and gid 0 and every mtime the run's seal time ([`crate::tar`]),
//! compressed with zstd level [`LEVEL`], long-distance matching on and a [`WINDOW_LOG`] window,
//! single-threaded, so the same sealed run gives the same bytes twice.
//!
//! **Streamed.** Every member is copied through in chunks and digested on the way; a screened
//! record file goes through a temporary file beside the bundle so its size is known before its
//! header. Nothing is held whole and there is no size cap.
//!
//! **Never a producer's concern.** A failed bundle is reported by the collector and never fails
//! the run; the archive gate (ARCHIVE_CONTRACT.md §5.4) is what catches a missing one.

use std::{
    fs::{self, File, OpenOptions},
    io::{self, BufReader, BufWriter, Read, Write},
    os::unix::fs::OpenOptionsExt as _,
    path::{Path, PathBuf},
};

use serde_json::{json, Map, Value};
use sha2::{Digest as _, Sha256};

use crate::{
    calls, collector, perf, provenance,
    screen::{self, Format, Replacements},
    source,
    tar::{Member, TarWriter},
};

/// The directory under the run that holds the bundle.
pub const DIR: &str = "archive";
/// The bundle's file name.
pub const FILE: &str = "bundle.tar.zst";
/// The push receipt beside the bundle, `<run>/archive/push.json` (ARCHIVE_CONTRACT.md §5.3),
/// written by the host's push step, never by the collector.
pub const PUSH: &str = "push.json";
/// The table member, last in the tar.
pub const TABLE: &str = "bundle.json";
/// The table's schema.
pub const SCHEMA: &str = "openswarm.bundle/2";
/// zstd level.
pub const LEVEL: i32 = 3;
/// zstd window: 2^27 bytes, 128 MiB, the largest a stock decoder accepts without a flag.
pub const WINDOW_LOG: u32 = 27;

/// The development record files that become `record/` members, screened, in this order, when
/// present. An explicit allowlist: nothing else under the run directory enters the bundle. Agent
/// logs (`logs/<agent>.log`, a guest's own output) are not members (LIVE_API §9.3); `bodies.jsonl`
/// enters as `calls/bodies.jsonl` instead. On the native layout this list is not consulted at
/// all: a private record planted at the root of a native run is never a member
/// ([`NATIVE_RECORD_FILES`]).
pub const RECORD_FILES: &[&str] = &[
    "spec.toml",
    "config.json",
    "world.json",
    "edge.json",
    "gateway.json",
    "plan.json",
    "resolved-plan.json",
    "lineage.json",
    "inputs.jsonl",
    "events.jsonl",
    "final.json",
    "stats.jsonl",
    "access.jsonl",
    "spend.jsonl",
    "calls.jsonl",
    "ledger.jsonl",
    "ledger.json",
    "facts.jsonl",
    "probes.jsonl",
    "timings.jsonl",
    "services.jsonl",
    "replay.json",
    "manifest.json",
    "report.md",
    "logs/world-program.log",
    "logs/replay-world-program.log",
    "logs/world.log",
    "logs/edge.log",
    "logs/gateway.log",
];

/// A native run's record: its approved `public/` projections (LIVE_API §6 N1 to N4,
/// `run-record.md`), which the collector reads and nothing else, so there is nothing private
/// beside them to screen (the token screening still runs). In this order, when present; then
/// every file of [`PUBLIC_WORLD_DIR`].
pub const NATIVE_RECORD_FILES: &[&str] = &[
    "public/plan.json",
    "public/lifecycle.jsonl",
    "public/calls.jsonl",
    "public/access.jsonl",
    "public/seal.json",
];

/// Where a native bundle holds the run's lifecycle receipts, once: the helper's projection of every
/// receipt (N1), one line each. `bundle.json`'s `receipts` names this member when it is in the
/// bundle; the receipts themselves (`evidence/receipts`, and the helper's byte copy of them) are
/// root's private record and never members.
pub const RECEIPTS_MEMBER: &str = "record/public/lifecycle.jsonl";

/// A native run's world projections (N3): every regular file in it, sorted by name, becomes a
/// `record/public/world/<file>` member after [`NATIVE_RECORD_FILES`].
pub const PUBLIC_WORLD_DIR: &str = "public/world";

/// The collector's coverage matrix (`openswarm.coverage/1`, A9), a member when present.
pub const COVERAGE: &str = "coverage.json";

/// Reserved members, written when the record has them: `(record path, member name)`. On the
/// native layout the record path is joined under `public/` (`public/benchmark.json`, PERF_DATA.md):
/// a file at the root of a native run is never read.
pub const RESERVED: &[(&str, &str)] = &[
    ("benchmark/decisions.jsonl", "benchmark/decisions.jsonl"),
    ("benchmark.json", "benchmark.json"),
    ("world/state.jsonl", "state.jsonl"),
    ("evidence/checkpoints.jsonl", "evidence/checkpoints.jsonl"),
];

/// Reserved `perf/` members, written when the collector's `live/perf/` has them (#8 A14, A15).
pub const PERF_RESERVED: &[&str] =
    &["entities.json", "spans.jsonl", "coverage.json", "observations.jsonl"];

/// What to include.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Options {
    /// The recorded call bodies (`calls/`), LIVE_API §9.2.
    pub bodies: bool,
}

impl Default for Options {
    fn default() -> Options {
        Options { bodies: true }
    }
}

/// A written bundle.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Written {
    pub path: PathBuf,
    /// The file's size.
    pub size: u64,
    /// `sha256:<hex>` over the file's bytes: what the archive notice and the gate compare.
    pub sha256: String,
    pub members: usize,
    /// Values replaced by screening, over every member.
    pub replacements: u64,
}

/// Counts bytes and digests them on the way to `inner`.
struct HashWriter<W: Write> {
    inner: W,
    hasher: Sha256,
    len: u64,
}

impl<W: Write> Write for HashWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.hasher.update(&buf[..n]);
        self.len += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// The tar under construction, with the table it will end with.
struct Build<W: Write> {
    tar: TarWriter<W>,
    schemas: Vec<Value>,
    missing: Vec<String>,
    screening: Vec<Value>,
    replacements: u64,
    run: PathBuf,
    tmp: PathBuf,
}

impl<W: Write> Build<W> {
    fn add_bytes(&mut self, name: &str, data: &[u8], schema: Value) -> io::Result<()> {
        self.tar.add_bytes(name, data)?;
        self.schemas.push(schema);
        Ok(())
    }

    /// Add a file's bytes unchanged, or list the member as missing when `path` is absent.
    fn add_file(&mut self, name: &str, path: &Path, schema: Value) -> io::Result<bool> {
        let Some(mut f) = open_regular(path)? else {
            self.missing.push(name.to_string());
            return Ok(false);
        };
        let size = f.metadata()?.len();
        self.tar.add(name, size, &mut f)?;
        self.schemas.push(schema);
        Ok(true)
    }

    /// Add the first `size` bytes of `path` unchanged.
    fn add_prefix(&mut self, name: &str, path: &Path, size: u64, schema: Value) -> io::Result<()> {
        let Some(f) = open_regular(path)? else {
            self.missing.push(name.to_string());
            return Ok(());
        };
        self.tar.add(name, size, &mut f.take(size))?;
        self.schemas.push(schema);
        Ok(())
    }

    /// Add `path` screened ([`screen::screen`]) as `name`, through the temporary file, counting
    /// the replacements under the member's name. Absent: nothing (these members are optional).
    fn add_screened(&mut self, name: &str, path: &Path, schema: Value) -> io::Result<bool> {
        let Some(f) = open_regular(path)? else { return Ok(false) };
        let reps = {
            let tmp = OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(collector::file_mode())
                .custom_flags(libc::O_NOFOLLOW)
                .open(&self.tmp)?;
            screen::screen(Format::of(name), BufReader::new(f), BufWriter::new(tmp))?
        };
        let mut screened = File::open(&self.tmp)?;
        let size = screened.metadata()?.len();
        let r = self.tar.add(name, size, &mut screened);
        let _ = fs::remove_file(&self.tmp);
        r?;
        self.schemas.push(schema);
        self.note(name, &reps);
        Ok(true)
    }

    fn note(&mut self, member: &str, reps: &Replacements) {
        for (key, kind, n) in &reps.counts {
            self.replacements += n;
            self.screening.push(json!({
                "member": member, "key": key, "kind": kind.as_str(), "count": n,
            }));
        }
    }
}

/// Open `path` for reading when it is a regular file (never through a symlink); `None` when
/// absent.
fn open_regular(path: &Path) -> io::Result<Option<File>> {
    match OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW).open(path) {
        Ok(f) if f.metadata()?.is_file() => Ok(Some(f)),
        Ok(_) => Ok(None),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        // a symlink where a file was expected: not a member
        Err(e) if e.raw_os_error() == Some(libc::ELOOP) => Ok(None),
        Err(e) => Err(e),
    }
}

/// `sha256:<hex>` over a file's bytes, streamed.
fn file_sha256(mut f: &File) -> io::Result<String> {
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 64 << 10];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(format!("sha256:{}", hex::encode(h.finalize())))
}

/// `v` as one JSON line.
fn line(v: &Value) -> Vec<u8> {
    let mut b = serde_json::to_vec(v).unwrap_or_default();
    b.push(b'\n');
    b
}

/// The manifest's record digest table as `{name: "sha256:<hex>"}`, keeping only safe names and
/// well-formed digests.
pub fn record_table(manifest: &Value) -> Map<String, Value> {
    let mut out = Map::new();
    for (name, sha) in manifest["files"].as_object().into_iter().flatten() {
        let safe = !name.is_empty() &&
            name.split('/').count() <= 8 &&
            name.split('/').all(|c| {
                !c.is_empty() &&
                    !c.starts_with('.') &&
                    c.bytes().all(|b| b.is_ascii_alphanumeric() || b"._+-".contains(&b))
            });
        let sha_ok = sha
            .as_str()
            .and_then(|s| s.strip_prefix("sha256:"))
            .is_some_and(|h| h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit()));
        if safe && sha_ok {
            out.insert(name.clone(), sha.clone());
        }
    }
    out
}

/// The bundle digest: `sha256:<hex>` over the member table as `<name>\t<sha256>\n` lines sorted
/// bytewise by name, the same rule as the run digest (LIVE_API §3.2). `bundle.json` itself, which
/// carries it, is not in the table.
pub fn bundle_digest(members: &[Member]) -> String {
    let mut rows: Vec<(&str, &str)> =
        members.iter().map(|m| (m.name.as_str(), m.sha256.as_str())).collect();
    rows.sort();
    let mut h = Sha256::new();
    for (n, s) in rows {
        h.update(n.as_bytes());
        h.update(b"\t");
        h.update(s.as_bytes());
        h.update(b"\n");
    }
    format!("sha256:{}", hex::encode(h.finalize()))
}

/// The bundle's path for `run`.
pub fn path(run: &Path) -> PathBuf {
    run.join(DIR).join(FILE)
}

/// The `kind` of a run that ended without a seal ([`write_unsealed`]).
pub const UNSEALED: &str = "unsealed";

/// What a bundle says about how its run ended (#8 A13): complete, or `partial` with the run's first
/// failure. `bundle.json` and, with archiving on, `coverage.json` carry it as `partial` and
/// `failure`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Label {
    /// The run failed, was interrupted or never sealed: the bundle holds its approved partial
    /// evidence.
    pub partial: bool,
    /// The first failure, `None` for a complete run.
    pub failure: Option<Failure>,
}

/// A run's first failure, as its record states it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Failure {
    /// The phase the run failed in (the seal's `outcome.phase`: `setup`, `agent`, `replay`, ...),
    /// or [`UNSEALED`] for a run that ended without a seal.
    pub kind: String,
    /// The record's reason (`outcome.why`), when it gives one.
    pub message: Option<String>,
    /// Unix ms: the seal time of a sealed run (the record does not time the failure itself), the
    /// pack time of an unsealed one.
    pub at_ms: i64,
}

impl Label {
    /// A complete run.
    pub const COMPLETE: Label = Label { partial: false, failure: None };

    /// A sealed run's label from its seal's `outcome` (`{ok, phase, why}`, the development
    /// manifest's and the native seal's alike): partial only when `ok` is `false`; a seal without
    /// an outcome (an older record) is complete.
    pub fn of_outcome(outcome: &Value, sealed_ms: i64) -> Label {
        if outcome["ok"] != false {
            return Label::COMPLETE;
        }
        Label {
            partial: true,
            failure: Some(Failure {
                kind: outcome["phase"].as_str().unwrap_or("failed").to_string(),
                message: outcome["why"].as_str().map(String::from),
                at_ms: sealed_ms,
            }),
        }
    }

    /// The label of a run that ended without a seal, packed at `at_ms`.
    pub fn unsealed(at_ms: i64) -> Label {
        Label {
            partial: true,
            failure: Some(Failure {
                kind: UNSEALED.into(),
                message: Some(
                    "the run ended without a seal: the bundle holds what was recorded by then"
                        .into(),
                ),
                at_ms,
            }),
        }
    }

    /// The label of `run` as its seal states it, `sealed_ms` being the row's seal time.
    pub fn of_run(run: &Path, sealed_ms: i64) -> Label {
        let layout = source::Layout::of(run);
        let outcome = source::read_seal(run, layout)
            .map_or(Value::Null, |s| s["manifest"]["outcome"].clone());
        Label::of_outcome(&outcome, sealed_ms)
    }

    /// The label a written bundle's table states (`partial`, `failure`); a table from before #8
    /// A13, without them, is complete.
    pub fn of_table(table: &Value) -> Label {
        let failure = table["failure"].as_object().map(|f| Failure {
            kind: f.get("kind").and_then(Value::as_str).unwrap_or("failed").to_string(),
            message: f.get("message").and_then(Value::as_str).map(String::from),
            at_ms: f.get("atMs").and_then(Value::as_i64).unwrap_or(0),
        });
        Label { partial: table["partial"] == true, failure }
    }

    /// The instant a bundle with this label carries in every member's mtime: `sealed_ms` for a
    /// sealed run, else (an [`UNSEALED`] pack) its failure's time.
    pub fn at(&self, sealed_ms: Option<i64>) -> Option<i64> {
        sealed_ms.or_else(|| self.failure.as_ref().filter(|f| f.kind == UNSEALED).map(|f| f.at_ms))
    }

    /// `failure` as JSON: `{kind, message, atMs}`, or null.
    pub fn failure_json(&self) -> Value {
        self.failure
            .as_ref()
            .map_or(Value::Null, |f| json!({"kind": f.kind, "message": f.message, "atMs": f.at_ms}))
    }
}

/// Write `run`'s bundle from its record and the collector's `live` directory, whose row and
/// snapshot must be final (the run sealed). `rid` is the run's id. Returns the file written;
/// on any error nothing is left behind but the `archive/` directory.
pub fn write(run: &Path, live: &Path, rid: &str, opts: Options) -> io::Result<Written> {
    write_ended(run, live, rid, opts, None)
}

/// [`write()`] for a run that ended without a seal (it failed before its seal, was killed, or its
/// controller was refused): the same members from what was recorded by then, through the same
/// screening, labelled partial ([`Label::unsealed`]) with every member's mtime `at_ms`, the pack
/// time. The row and cursor must be the collector's last (it flushed them); a run that streamed
/// nothing has no cursor and an empty or missing `stream.jsonl`.
pub fn write_unsealed(
    run: &Path,
    live: &Path,
    rid: &str,
    opts: Options,
    at_ms: i64,
) -> io::Result<Written> {
    write_ended(run, live, rid, opts, Some(at_ms))
}

/// [`write`] (`unsealed_at` `None`: the row must be sealed) or [`write_unsealed`].
fn write_ended(
    run: &Path,
    live: &Path,
    rid: &str,
    opts: Options,
    unsealed_at: Option<i64>,
) -> io::Result<Written> {
    let bad = |why: String| io::Error::new(io::ErrorKind::InvalidData, why);
    let row = source::read_json(&live.join(collector::ROW))
        .ok_or_else(|| bad(format!("{}: no row", live.display())))?;
    let (sealed_ms, label) = match (row["sealed"].as_i64(), unsealed_at) {
        (Some(ms), _) => (ms, Label::of_run(run, ms)),
        (None, Some(at)) => (at, Label::unsealed(at)),
        (None, None) => {
            return Err(bad("the row has no sealed time: the run is not sealed".into()));
        }
    };
    let cursor = match (source::read_json(&live.join(collector::CURSOR)), unsealed_at) {
        (Some(c), _) => c,
        (None, Some(_)) => Value::Null,
        (None, None) => return Err(bad(format!("{}: no cursor", live.display()))),
    };
    let stream_bytes = cursor["streamBytes"].as_u64().unwrap_or(0);
    let snapshot = source::read_json(&live.join(collector::SNAPSHOT)).unwrap_or(Value::Null);
    // the layout's sources: the development record's manifest and config at the root, or the
    // native run's seal document (its manifest and replay stand-in, `read_seal`) under public/
    let layout = source::Layout::of(run);
    // every member's `schema` is a string (`openswarm.plan/1`): the record files carry the record
    // format's id, `<name>/<version>` of `config.json`'s `recordFormat`
    let (manifest, record_format) = match layout {
        source::Layout::Dev => (
            source::read_json(&run.join(source::MANIFEST)).unwrap_or(Value::Null),
            source::read_json(&run.join(source::CONFIG))
                .and_then(|c| {
                    let f = &c["recordFormat"];
                    Some(format!("{}/{}", f["name"].as_str()?, f["version"].as_u64()?))
                })
                .map_or(Value::Null, Value::from),
        ),
        source::Layout::Native => (
            source::read_seal(run, layout).map_or(Value::Null, |s| s["manifest"].clone()),
            source::SEAL_SCHEMA.into(),
        ),
    };

    let dir = run.join(DIR);
    collector::private_dir(&dir)?;
    let pid = std::process::id();
    let out_tmp = dir.join(format!(".{FILE}.{pid}.tmp"));
    let screen_tmp = dir.join(format!(".screen.{pid}.tmp"));
    let result = write_into(
        run,
        live,
        rid,
        opts,
        &out_tmp,
        &screen_tmp,
        Inputs {
            row: &row,
            snapshot: &snapshot,
            manifest: &manifest,
            record_format,
            stream_bytes,
            sealed_ms,
            layout,
            label: &label,
        },
    );
    let _ = fs::remove_file(&screen_tmp);
    match result {
        Ok((size, sha256, members, replacements)) => {
            let path = dir.join(FILE);
            fs::rename(&out_tmp, &path)?;
            Ok(Written { path, size, sha256, members, replacements })
        }
        Err(e) => {
            let _ = fs::remove_file(&out_tmp);
            Err(e)
        }
    }
}

struct Inputs<'a> {
    row: &'a Value,
    snapshot: &'a Value,
    manifest: &'a Value,
    record_format: Value,
    stream_bytes: u64,
    sealed_ms: i64,
    layout: source::Layout,
    label: &'a Label,
}

#[allow(clippy::too_many_arguments)]
fn write_into(
    run: &Path,
    live: &Path,
    rid: &str,
    opts: Options,
    out_tmp: &Path,
    screen_tmp: &Path,
    inputs: Inputs<'_>,
) -> io::Result<(u64, String, usize, u64)> {
    let Inputs { row, snapshot, manifest, record_format, stream_bytes, sealed_ms, layout, label } =
        inputs;
    // 0600, or 0640 for a provider in the collector's group (`--group-readable`, LIVE_API N5)
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(collector::file_mode())
        .custom_flags(libc::O_NOFOLLOW)
        .open(out_tmp)?;
    let hashed = HashWriter { inner: BufWriter::new(file), hasher: Sha256::new(), len: 0 };
    let mut enc = zstd::stream::write::Encoder::new(hashed, LEVEL)?;
    enc.set_parameter(zstd::stream::raw::CParameter::EnableLongDistanceMatching(true))?;
    enc.set_parameter(zstd::stream::raw::CParameter::WindowLog(WINDOW_LOG))?;
    enc.include_checksum(true)?;
    let mtime = u64::try_from(sealed_ms / 1000).unwrap_or(0);
    let mut b = Build {
        tar: TarWriter::new(enc, mtime),
        schemas: Vec::new(),
        missing: Vec::new(),
        screening: Vec::new(),
        replacements: 0,
        run: run.to_path_buf(),
        tmp: screen_tmp.to_path_buf(),
    };

    // the live data, final
    match snapshot.get("plan").filter(|p| p.is_object()) {
        Some(plan) => b.add_bytes("plan.json", &line(plan), plan["schema"].clone())?,
        None => b.missing.push("plan.json".into()),
    }
    b.add_prefix(
        "stream.jsonl",
        &live.join(collector::STREAM),
        stream_bytes,
        crate::reduce::SCHEMA.into(),
    )?;
    b.add_file("row.json", &live.join(collector::ROW), Value::Null)?;
    b.add_file("snapshot.json", &live.join(collector::SNAPSHOT), snapshot["schema"].clone())?;

    // the call bodies, when recorded and exactly the bytes the manifest digested: the record's
    // `bodies.jsonl`, or on native the gateway's byte copy `public/bodies.jsonl` under the seal's
    // name for it. Unscreened on either layout: the digest binds the bytes, and the gateway
    // redacted the key and recorded no header (LIVE_API §9.2)
    if opts.bodies {
        let (bodies, name) = calls::bodies_path(&b.run, layout);
        if let Some(want) = manifest["files"][name].as_str() &&
            let Some(f) = open_regular(&bodies)?
        {
            if file_sha256(&f)? == want {
                b.add_file("calls/bodies.jsonl", &bodies, Value::Null)?;
            } else {
                b.missing.push("calls/bodies.jsonl".into());
            }
        }
        let stopped = live.join(calls::CALLS_DIR).join(calls::STOPPED);
        if stopped.is_file() {
            b.add_file("calls/stopped.json", &stopped, Value::Null)?;
        }
    }

    // the performance projections
    let perf_dir = live.join(perf::PERF_DIR);
    if perf_dir.join(perf::SAMPLES).is_file() {
        b.add_file("perf/samples.jsonl", &perf_dir.join(perf::SAMPLES), Value::Null)?;
        b.add_file(
            "perf/summary.json",
            &perf_dir.join(perf::SUMMARY),
            perf::SUMMARY_SCHEMA.into(),
        )?;
    }
    for name in PERF_RESERVED {
        let p = perf_dir.join(name);
        if p.is_file() {
            b.add_file(&format!("perf/{name}"), &p, Value::Null)?;
        }
    }
    // the coverage matrix: which sources the collector expected and found (native, A9)
    let coverage = live.join(COVERAGE);
    if coverage.is_file() {
        let schema = source::read_json(&coverage).map_or(Value::Null, |c| c["schema"].clone());
        b.add_file(COVERAGE, &coverage, schema)?;
    }

    // what the run ran on (#8 A5), from the record's own documents: no screening needed, since
    // every value is a digest, a version, a name or a model id copied from them
    let prov = provenance::build(&b.run, layout, &snapshot["plan"], manifest, rid, &row["name"]);
    let mut prov_bytes = serde_json::to_vec_pretty(&prov)?;
    prov_bytes.push(b'\n');
    b.add_bytes(provenance::FILE, &prov_bytes, provenance::SCHEMA.into())?;

    // the verifiers' results: the replay verdict, the ledger's reconciliation and the stop
    // proofs, copied whole so the verdicts the screened record supported stay with it. They
    // pass through the same token screening (a stop proof names the socket it removed), which
    // changes path tokens only and never a verdict; a file naming none stays byte for byte. A
    // native run has one such document, the controller's `public/seal.json` (the manifest and
    // replay stand-in, A9), which becomes `verify/seal.json`.
    match layout {
        source::Layout::Dev => {
            let replay = b.run.join("replay.json");
            b.add_screened("verify/replay.json", &replay, Value::Null)?;
            let ledger = b.run.join("ledger.json");
            b.add_screened("verify/ledger.json", &ledger, Value::Null)?;
            if manifest.get("stops").is_some() {
                let mut cleanup = json!({
                    "stops": manifest["stops"], "stopErrors": manifest["stopErrors"],
                    "hostStops": manifest["hostStops"], "hostUsers": manifest["hostUsers"],
                });
                let mut reps = Replacements::default();
                screen::screen_value(&mut cleanup, None, &mut reps);
                b.add_bytes("verify/cleanup.json", &line(&cleanup), Value::Null)?;
                b.note("verify/cleanup.json", &reps);
            }
        }
        source::Layout::Native => {
            let seal = b.run.join(source::PUBLIC).join(source::SEAL);
            b.add_screened("verify/seal.json", &seal, source::SEAL_SCHEMA.into())?;
        }
    }

    // the record, screened: the layout's allowlist and nothing else
    let files = match layout {
        source::Layout::Dev => RECORD_FILES,
        source::Layout::Native => NATIVE_RECORD_FILES,
    };
    for name in files {
        let p = b.run.join(name);
        b.add_screened(&format!("record/{name}"), &p, record_format.clone())?;
    }
    let world_dir = b.run.join(PUBLIC_WORLD_DIR);
    if layout == source::Layout::Native &&
        let Ok(entries) = fs::read_dir(&world_dir)
    {
        let mut names: Vec<String> = entries
            .filter_map(|e| e.ok())
            .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
            .filter_map(|e| e.file_name().to_str().map(String::from))
            .filter(|n| !n.starts_with('.'))
            .collect();
        names.sort();
        for n in names {
            let p = world_dir.join(&n);
            b.add_screened(&format!("record/{PUBLIC_WORLD_DIR}/{n}"), &p, record_format.clone())?;
        }
    }
    for (path, name) in RESERVED {
        let p = match layout {
            source::Layout::Dev => b.run.join(path),
            source::Layout::Native => b.run.join(source::PUBLIC).join(path),
        };
        b.add_screened(name, &p, Value::Null)?;
    }

    // the table, last; `receipts` says which member holds the lifecycle receipts (a development
    // run has none)
    let receipts = match layout {
        source::Layout::Native if b.tar.members().iter().any(|m| m.name == RECEIPTS_MEMBER) => {
            Value::from(RECEIPTS_MEMBER)
        }
        _ => Value::Null,
    };
    let members: Vec<Value> = b
        .tar
        .members()
        .iter()
        .zip(&b.schemas)
        .map(|(m, s)| json!({"name": m.name, "size": m.size, "sha256": m.sha256, "schema": s}))
        .collect();
    let table = json!({
        "schema": SCHEMA,
        "rid": rid,
        "layout": layout.as_str(),
        "sourceName": row["name"],
        // null for a run that never sealed; its members carry the pack time instead
        "sealedAt": if row["sealed"].is_i64() { Value::from(sealed_ms) } else { Value::Null },
        "digest": row["digest"],
        "partial": label.partial,
        "failure": label.failure_json(),
        "bundleDigest": bundle_digest(b.tar.members()),
        "members": members,
        "missing": b.missing,
        "receipts": receipts,
        "records": record_table(manifest),
        "screening": {
            "pathToken": screen::PATH_TOKEN,
            "keyToken": screen::KEY_TOKEN,
            "replacements": b.screening,
        },
    });
    let mut bytes = serde_json::to_vec_pretty(&table)?;
    bytes.push(b'\n');
    b.tar.add_bytes(TABLE, &bytes)?;
    let count = b.tar.members().len();
    let replacements = b.replacements;
    let (enc, _) = b.tar.finish()?;
    let mut hashed = enc.finish()?;
    hashed.flush()?;
    let HashWriter { inner, hasher, len } = hashed;
    drop(inner);
    Ok((len, format!("sha256:{}", hex::encode(hasher.finalize())), count, replacements))
}

/// The largest `bundle.json` [`read_table`] reads.
const TABLE_MAX: u64 = 64 << 20;

/// A bundle file's table, `bundle.json`, found by streaming through its members (the table is
/// last; nothing else is held). `InvalidData` when the file has none or it does not parse.
pub fn read_table(path: &Path) -> io::Result<Value> {
    let bad = |why: &str| io::Error::new(io::ErrorKind::InvalidData, why.to_string());
    let f = File::open(path)?;
    let mut d = zstd::stream::read::Decoder::new(BufReader::new(f))?;
    d.window_log_max(WINDOW_LOG)?;
    let mut h = [0u8; 512];
    loop {
        d.read_exact(&mut h)?;
        if h.iter().all(|&b| b == 0) {
            return Err(bad("the bundle has no bundle.json"));
        }
        let field = |r: std::ops::Range<usize>| {
            String::from_utf8_lossy(&h[r]).trim_end_matches(['\0', ' ']).to_string()
        };
        let size = if h[124] & 0x80 != 0 {
            u64::from_be_bytes(h[128..136].try_into().expect("8 bytes"))
        } else {
            u64::from_str_radix(&field(124..135), 8).map_err(|_| bad("a size is not octal"))?
        };
        let (prefix, name) = (field(345..500), field(0..100));
        let name = if prefix.is_empty() { name } else { format!("{prefix}/{name}") };
        if name == TABLE {
            if size > TABLE_MAX {
                return Err(bad("bundle.json is over its cap"));
            }
            let mut b = Vec::new();
            (&mut d).take(size).read_to_end(&mut b)?;
            return serde_json::from_slice(&b).map_err(|e| bad(&e.to_string()));
        }
        io::copy(&mut (&mut d).take(size.div_ceil(512) * 512), &mut io::sink())?;
    }
}

/// Decompress a bundle file into memory: for tests and small checks only.
pub fn read_tar(path: &Path) -> io::Result<Vec<u8>> {
    let f = File::open(path)?;
    let mut d = zstd::stream::read::Decoder::new(BufReader::new(f))?;
    d.window_log_max(WINDOW_LOG)?;
    let mut out = Vec::new();
    d.read_to_end(&mut out)?;
    Ok(out)
}
