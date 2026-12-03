//! The collector's outputs, all under `<run>/live/` and nowhere else:
//!
//! - **`stream.jsonl`**: the built log, one event per line in `seq` order (SPEC §5.1 envelope, then
//!   the kind's fields). Appended once per batch and flushed, never fsynced (it is rebuilt from the
//!   records if lost).
//! - **`cursor.json`**: the commit point, `{schema: "openswarm.collector-cursor/1", seq,
//!   streamBytes, appendedAt, host, rev, pipeline}`, replaced atomically right after every append
//!   (`appendedAt`: the host's unix ms when the last batch was appended). `pipeline` is the whole
//!   state of [`Pipeline`]: tail offsets, held lines (as file offsets, never their text), sibling
//!   times, windows, phases, clock checks. A provider serves `stream.jsonl` only up to the cursor's
//!   `seq`: lines past it are a batch whose cursor was never written, and a restart truncates them.
//! - **`metrics.jsonl`**: one line per batch, appended after its cursor: `{appendedAt, seqFrom,
//!   seqTo, lines, bytes, catchUp, lagMs: {p50, max}}`. The lag of an event is `appendedAt − t`,
//!   taken only for the kinds whose `t` is when a producer wrote the record line ([`lag_counts`]);
//!   `p50` and `max` are null when the batch has none. A batch whose newest such line is older than
//!   [`CATCH_UP_MS`] (a catch-up after a restart, or a `--once` rebuild) is `catchUp: true` with a
//!   null lag: the lag means something only while following live. Not fsynced, for watchers like
//!   the stream; a write that fails is logged once and never stops the collector, and a restart
//!   drops a torn last line.
//! - **`row.json`**: the run row (SPEC §3.2) with a rising `rev`, replaced atomically, at most once
//!   a second and at once at the seal.
//! - **`snapshot.json`**: the snapshot (SPEC §5.4, [`reduce`](crate::reduce)) at `head`, replaced
//!   atomically every 1,000 events or 10 s and at the seal.
//! - **`calls/`**: the call bodies, one file per call, when the plan records them
//!   ([`calls`](crate::calls)). A projection of `bodies.jsonl`, not an event source.
//! - **`state/`**: the world state record and its snapshot index, when the run records world state
//!   ([`world_state`](crate::world_state)), for `/state?at=n`.
//! - **`perf/`**: the run's performance samples and their summary ([`perf`](crate::perf)), rebuilt
//!   when their records change.
//!
//! On a native run `calls/` is built from the gateway's `public/bodies.jsonl`; neither `state/`
//! nor `perf/` is: both read development-root records, which are private there, and
//! `coverage.json` lists `perf/` as missing ([`NATIVE_OFF`]).
//!
//! The provider opens nothing else of a run but these, the manifest's record table and the
//! recorded bodies a bundle copies. A failed write of `calls/`, `state/` or `perf/` is logged once
//! and never stops the collector; the next poll tries again.
//!
//! **Restart.** [`Collector::open`] reads the cursor, truncates `stream.jsonl` to the cursor's
//! `streamBytes`, re-reads the stream to rebuild the snapshot reducer and to check that its seqs
//! run gaplessly to the cursor's `seq`, and continues from the cursor's tail offsets. Every `seq`
//! survives a restart. A stream without a cursor is refused: remove `live/` to rebuild from the
//! records.
//!
//! **One collector per run.** [`Collector::open`] creates `live/` (0700) and takes an exclusive
//! lock on `live/.lock`; a second collector for the same run is refused ([`Error::Locked`]). Every
//! output file is created 0600 and opened without following symlinks; with
//! [`set_group_readable`] (the native host's `collector --group-readable`, LIVE_API N5) files are
//! 0640 and directories 0750, so a provider running as another user in the collector's group
//! reads them. The cursor never holds record text: lines held for ordering are saved as their
//! file offsets and re-read on restart.
//!
//! **Coverage.** `coverage.json` ([`COVERAGE`], `openswarm.coverage/1`) is written at the seal
//! and after a `--once` poll: every source the run's layout expects
//! ([`Source::expected`](crate::source::Source::expected)), whether its file was present and how
//! many lines were read, dropped or malformed, and the list of missing files. A native run whose
//! edge or world published nothing is listed as missing there, never failed.
//!
//! **Ending.** [`run`] returns when the run is sealed, when its directory disappears, or after an
//! idle timeout (default [`IDLE_TIMEOUT`], one hour) with no record growing and no seal.
//!
//! **Live off.** When the plan says `live: false`, no record is read until `manifest.json`
//! exists, and only `row.json` is written: `live: false`, the plan's static fields and a coarse
//! state from which records exist ([`reduce::dark_row`](crate::reduce::dark_row)), so the provider
//! can answer `409 live-off` rather than 404. At the seal the whole stream, row and snapshot are
//! built in one pass.
//!
//! The bundle (SPEC §3) is built by a later lane, from these files and the raw records.

use std::{
    fs::{self, DirBuilder, File, OpenOptions, TryLockError},
    io::{self, BufRead as _, BufReader, Write as _},
    os::unix::fs::{DirBuilderExt as _, FileExt as _, OpenOptionsExt as _},
    path::{Path, PathBuf},
    time::Duration,
};

use serde_json::{json, Value};

use crate::{
    calls::Calls, event::Event, perf::Perf, pipeline::Pipeline, reduce::Reducer,
    world_state::WorldState,
};

/// How often the run's files are polled: a dozen stats and reads a step, so 50 a second is cheap,
/// and the mean wait a line spends until the next poll is half of this.
pub const POLL: Duration = Duration::from_millis(20);
/// The least time between two row writes, ms.
pub const ROW_EVERY_MS: i64 = 1_000;
/// A snapshot is written after this many events.
pub const SNAPSHOT_EVENTS: u64 = 1_000;
/// Or after this long with any new event, ms.
pub const SNAPSHOT_EVERY_MS: i64 = 10_000;

/// The directory under the run that holds the collector's outputs.
pub const LIVE_DIR: &str = "live";
/// The built log.
pub const STREAM: &str = "stream.jsonl";
/// The commit point.
pub const CURSOR: &str = "cursor.json";
/// The collector's own lag, one line per batch.
pub const METRICS: &str = "metrics.jsonl";
/// A batch whose newest timed line is older than this at its append is a catch-up, ms.
pub const CATCH_UP_MS: i64 = 60_000;
/// The run row.
pub const ROW: &str = "row.json";
/// The snapshot.
pub const SNAPSHOT: &str = "snapshot.json";
/// The lock one collector holds on `live/` while it runs.
pub const LOCK: &str = ".lock";
/// How long a run may write nothing before [`run`] gives up on it, by default.
pub const IDLE_TIMEOUT: Duration = Duration::from_secs(3_600);

const CURSOR_SCHEMA: &str = "openswarm.collector-cursor/1";
/// The coverage document.
pub const COVERAGE: &str = "coverage.json";
/// The coverage document's schema.
pub const COVERAGE_SCHEMA: &str = "openswarm.coverage/1";
/// The projections a native run does without: the extractor reads development-root records,
/// which are private on a native host, so it does not run there and `coverage.json` lists it as
/// missing until public sources for it are accepted (#8 A15). `live/calls/` is built on native
/// from the gateway's `public/bodies.jsonl` ([`crate::calls::bodies_path`]).
pub const NATIVE_OFF: [&str; 1] = ["live/perf/"];

/// Whether outputs are created group-readable (see the module docs). Process-wide: one collector
/// process serves one run.
static GROUP_READABLE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Create every output from now on group-readable (files 0640, directories 0750) instead of
/// private (0600, 0700). Set before [`Collector::open`].
pub fn set_group_readable(on: bool) {
    GROUP_READABLE.store(on, std::sync::atomic::Ordering::SeqCst);
}

/// The mode of a file the collector creates: 0600, or 0640 group-readable.
pub(crate) fn file_mode() -> u32 {
    if GROUP_READABLE.load(std::sync::atomic::Ordering::SeqCst) {
        0o640
    } else {
        0o600
    }
}

fn dir_mode() -> u32 {
    if GROUP_READABLE.load(std::sync::atomic::Ordering::SeqCst) {
        0o750
    } else {
        0o700
    }
}

/// A collector failure. The run's records are never touched, whatever fails.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// Reading a record or writing an output failed.
    #[error("{op} {path}: {source}")]
    Io {
        /// What was being done.
        op: &'static str,
        /// The file.
        path: PathBuf,
        /// The OS error.
        #[source]
        source: io::Error,
    },
    /// The collector's own outputs are inconsistent (a stream without a cursor, a gap in its
    /// seqs); they are left as found.
    #[error("{0}")]
    Corrupt(String),
    /// Another collector holds `live/.lock` for this run.
    #[error("{0} is locked by another collector")]
    Locked(PathBuf),
}

/// What one [`Collector::step`] did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Step {
    /// Events written.
    pub events: usize,
    /// Record bytes read.
    pub read: usize,
}

/// Why [`run`] returned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum End {
    /// The run sealed and everything is written.
    Sealed,
    /// The run directory disappeared.
    Gone,
    /// Nothing was appended to any record for the idle timeout, and no seal came.
    Idle,
}

/// Whether the collector writes the archive bundle ([`crate::bundle`]) when the run seals.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Archive {
    /// Never.
    Off,
    /// Always, with these options.
    On(crate::bundle::Options),
    /// When the plan says so: `archive.enabled` true, `archive.bodies` (default true) for the
    /// call bodies. With no `archive` in the plan, never.
    Plan,
}

impl End {
    /// The wire name.
    pub fn as_str(self) -> &'static str {
        match self {
            End::Sealed => "sealed",
            End::Gone => "gone",
            End::Idle => "idle",
        }
    }
}

fn io_err(op: &'static str, path: &Path) -> impl FnOnce(io::Error) -> Error {
    let path = path.to_path_buf();
    move |source| Error::Io { op, path, source }
}

/// One run's collector.
#[derive(Debug)]
pub struct Collector {
    run: PathBuf,
    live: PathBuf,
    /// The rid every event, row and snapshot carries: the pipeline's once the plan is read
    /// ([`crate::plan::rid_of`]), the run directory's name before that and for a run with no
    /// minted rid and no manifest.
    rid: String,
    host_override: Option<String>,
    host: Option<String>,
    pipe: Pipeline,
    reducer: Option<Reducer>,
    stream_bytes: u64,
    /// When the last batch was appended (unix ms), as the cursor says.
    appended_at: Option<i64>,
    /// A `metrics.jsonl` write failed and was logged; later failures are not.
    metrics_failed: bool,
    rev: u64,
    row: Option<Value>,
    row_written_at: Option<i64>,
    row_dirty: bool,
    since_snapshot: u64,
    snapshot_at: Option<i64>,
    calls: Calls,
    world_state: WorldState,
    perf: Perf,
    /// A `calls/`, `state/` or `perf/` write failed and was logged; later failures are not.
    projection_failed: bool,
    archive: Archive,
    /// The bundle was written (or found, or refused) for this sealed run: once.
    bundled: bool,
    /// The bundle this collector wrote or found.
    bundle: Option<PathBuf>,
    /// The archive outcome `coverage.json` carries (`archive`): `off`, `pending`, `written` or
    /// `failed` with the error, so a bundle that was not written is never silent.
    archive_outcome: Value,
    /// How the run ended, for the bundle and `coverage.json` (`partial`, `failure`): decided once
    /// the run sealed or was packed unsealed ([`Collector::finish`]), and only with archiving on,
    /// so `coverage.json` is as before with archiving off.
    label: Option<crate::bundle::Label>,
    _lock: File,
}

/// Create `live/` (0700, or 0750 group-readable) and take its lock, so two collectors never
/// interleave one run's outputs.
fn lock(live: &Path) -> Result<File, Error> {
    match DirBuilder::new().mode(dir_mode()).create(live) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(io_err("create", live)(e)),
    }
    let path = live.join(LOCK);
    let f = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(file_mode())
        .custom_flags(libc::O_NOFOLLOW)
        .open(&path)
        .map_err(io_err("open", &path))?;
    match f.try_lock() {
        Ok(()) => Ok(f),
        Err(TryLockError::WouldBlock) => Err(Error::Locked(live.to_path_buf())),
        Err(TryLockError::Error(e)) => Err(io_err("lock", &path)(e)),
    }
}

/// Open one of the collector's own files for writing, 0600 (0640 group-readable), refusing a
/// symlink.
pub(crate) fn create_private(path: &Path, append: bool) -> io::Result<File> {
    let mut o = OpenOptions::new();
    o.create(true).mode(file_mode()).custom_flags(libc::O_NOFOLLOW);
    if append {
        o.append(true)
    } else {
        o.write(true).truncate(true)
    };
    o.open(path)
}

impl Collector {
    /// Open the collector for run directory `run`, resuming from `live/cursor.json` when there
    /// is one. `host` names the host in every event; without it the plan's host name is used, else
    /// `local`. The rid is the plan's (or `imp-<digest>` for an imported run) once the plan is
    /// read; [`Collector::rid`] says the directory's name until then.
    pub fn open(run: &Path, host: Option<String>) -> Result<Collector, Error> {
        Collector::open_with(run, host, Archive::Plan)
    }

    /// [`Collector::open`] with an explicit archive policy.
    pub fn open_with(
        run: &Path,
        host: Option<String>,
        archive: Archive,
    ) -> Result<Collector, Error> {
        let rid = run
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .ok_or_else(|| Error::Corrupt(format!("{} names no run directory", run.display())))?;
        let live = run.join(LIVE_DIR);
        let lock = lock(&live)?;
        let mut c = Collector {
            run: run.to_path_buf(),
            live,
            rid,
            host_override: host,
            host: None,
            pipe: Pipeline::default(),
            reducer: None,
            stream_bytes: 0,
            appended_at: None,
            metrics_failed: false,
            rev: 0,
            row: None,
            row_written_at: None,
            row_dirty: false,
            since_snapshot: 0,
            snapshot_at: None,
            calls: Calls::default(),
            world_state: WorldState::default(),
            perf: Perf::default(),
            projection_failed: false,
            archive,
            bundled: false,
            bundle: None,
            archive_outcome: json!({"state": "pending"}),
            label: None,
            _lock: lock,
        };
        c.resume()?;
        Ok(c)
    }

    /// The run id (LIVE_API §3): the plan's `rid`, `imp-<digest>` for a run recorded before rids
    /// were minted, else the run directory's name.
    pub fn rid(&self) -> &str {
        &self.rid
    }

    /// Take the pipeline's rid once it has decided one.
    fn sync_rid(&mut self) {
        if let Some(r) = &self.pipe.rid &&
            *r != self.rid
        {
            self.rid = r.clone();
        }
    }

    /// The last `seq` written.
    pub fn seq(&self) -> u64 {
        self.pipe.seq
    }

    /// Whether the run is sealed and everything is written.
    pub fn done(&self) -> bool {
        self.pipe.done()
    }

    /// The archive bundle this collector wrote or found, once the run sealed with archiving on.
    pub fn bundle(&self) -> Option<&Path> {
        self.bundle.as_deref()
    }

    /// The bundle options in force, or `None` when archiving is off for this run.
    fn archive_options(&self) -> Option<crate::bundle::Options> {
        match self.archive {
            Archive::Off => None,
            Archive::On(o) => Some(o),
            Archive::Plan => {
                let p = crate::plan::read(&self.run, self.pipe.layout)?;
                (p.v["archive"]["enabled"] == true).then(|| crate::bundle::Options {
                    bodies: p.v["archive"]["bodies"].as_bool().unwrap_or(true),
                })
            }
        }
    }

    /// Decide the run's label (complete, or partial with its first failure) once it ended, when
    /// archiving is on: from the seal's outcome, or [`Label::unsealed`](crate::bundle::Label)
    /// for a run packed at `unsealed_at` without one.
    fn decide_label(&mut self, unsealed_at: Option<i64>) {
        if self.label.is_some() || self.archive_options().is_none() {
            return;
        }
        let sealed = self.row.as_ref().and_then(|r| r["sealed"].as_i64());
        // an unsealed run packed before (a second `--final`): its bundle's own label and pack
        // time, never a new one, so coverage.json and the push agree with the bundle
        let path = crate::bundle::path(&self.run);
        if sealed.is_none() &&
            path.is_file() &&
            let Ok(table) = crate::bundle::read_table(&path)
        {
            self.label = Some(crate::bundle::Label::of_table(&table));
            return;
        }
        self.label = match (sealed, unsealed_at) {
            (Some(ms), _) => Some(crate::bundle::Label::of_run(&self.run, ms)),
            (None, Some(at)) => Some(crate::bundle::Label::unsealed(at)),
            (None, None) => None,
        };
    }

    /// Once the run ended, once: write the archive bundle when archiving is on and none exists.
    /// The row, snapshot and projections are final by now (this runs last in the sealing step, or
    /// in [`Collector::finish`] for a run that never sealed, `unsealed_at` its pack time). A
    /// failure is printed, written into `coverage.json` (`archive`) and never the collector's:
    /// the archive gate catches a missing bundle, and the push step reads the reason from there.
    fn archive_once(&mut self, unsealed_at: Option<i64>) {
        if self.bundled {
            return;
        }
        self.bundled = true;
        let Some(opts) = self.archive_options() else {
            self.archive_outcome = json!({"state": "off"});
            return;
        };
        let path = crate::bundle::path(&self.run);
        let sealed = self.row.as_ref().and_then(|r| r["sealed"].as_i64());
        if path.is_file() {
            self.bundle = Some(path.clone());
            let mut outcome = json!({"state": "written", "path": path, "found": true});
            // what the bundle says (`decide_label` read it for an unsealed run), so the push sends
            // the bundle's own time
            if let Some(l) = &self.label {
                outcome["at"] = l.at(sealed).into();
                outcome["partial"] = l.partial.into();
                outcome["failure"] = l.failure_json();
            }
            self.archive_outcome = outcome;
            return;
        }
        let written = match unsealed_at {
            None => crate::bundle::write(&self.run, &self.live, &self.rid, opts),
            Some(at) => crate::bundle::write_unsealed(&self.run, &self.live, &self.rid, opts, at),
        };
        match written {
            Ok(w) => {
                eprintln!(
                    "openswarm collector: archive bundle {} ({} bytes, {} members, {} values screened, {}{})",
                    w.path.display(),
                    w.size,
                    w.members,
                    w.replacements,
                    w.sha256,
                    if self.label.as_ref().is_some_and(|l| l.partial) { ", partial" } else { "" }
                );
                let label = self.label.clone().unwrap_or(crate::bundle::Label::COMPLETE);
                // `at`: the instant every member's mtime carries (the seal, or the pack time of a
                // run that never sealed), which the push sends as the notice's `sealed_at`
                let at = sealed.or(unsealed_at);
                self.archive_outcome = json!({
                    "state": "written", "path": w.path, "size": w.size, "sha256": w.sha256,
                    "members": w.members, "replacements": w.replacements, "at": at,
                    "partial": label.partial, "failure": label.failure_json(),
                });
                self.bundle = Some(w.path);
            }
            Err(e) => {
                let why = format!("{e}");
                eprintln!(
                    "openswarm collector: archive bundle for {} not written: {why} (the run is sealed; the archive gate reports it)",
                    self.run.display()
                );
                self.archive_outcome = json!({"state": "failed", "path": path, "error": why});
            }
        }
    }

    fn resume(&mut self) -> Result<(), Error> {
        trim_torn_tail(&self.live.join(METRICS));
        let cursor_path = self.live.join(CURSOR);
        let stream_path = self.live.join(STREAM);
        let cursor = match fs::read(&cursor_path) {
            Ok(b) => Some(b),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(io_err("read", &cursor_path)(e)),
        };
        let stream_len = match fs::metadata(&stream_path) {
            Ok(m) => m.len(),
            Err(e) if e.kind() == io::ErrorKind::NotFound => 0,
            Err(e) => return Err(io_err("stat", &stream_path)(e)),
        };
        let Some(cursor) = cursor else {
            if let Ok(b) = fs::read(self.live.join(ROW)) &&
                let Ok(v) = serde_json::from_slice::<Value>(&b)
            {
                self.rev = v["rev"].as_u64().unwrap_or(0);
            }
            if stream_len > 0 {
                return Err(Error::Corrupt(format!(
                    "{} has no {CURSOR}: remove {} to rebuild from the records",
                    stream_path.display(),
                    self.live.display()
                )));
            }
            return Ok(());
        };
        let v: Value = serde_json::from_slice(&cursor)
            .map_err(|e| Error::Corrupt(format!("{}: {e}", cursor_path.display())))?;
        if v["schema"] != CURSOR_SCHEMA {
            return Err(Error::Corrupt(format!("{}: not {CURSOR_SCHEMA}", cursor_path.display())));
        }
        self.pipe = serde_json::from_value(v["pipeline"].clone())
            .map_err(|e| Error::Corrupt(format!("{}: {e}", cursor_path.display())))?;
        self.pipe.rehydrate(&self.run).map_err(io_err("re-read a held line of", &self.run))?;
        self.sync_rid();
        self.stream_bytes = v["streamBytes"].as_u64().unwrap_or(0);
        self.appended_at = v["appendedAt"].as_i64();
        self.rev = v["rev"].as_u64().unwrap_or(0);
        self.host = v["host"].as_str().map(String::from);
        if stream_len < self.stream_bytes {
            return Err(Error::Corrupt(format!(
                "{} is {stream_len} bytes, shorter than its cursor's {}",
                stream_path.display(),
                self.stream_bytes
            )));
        }
        if stream_len > self.stream_bytes {
            // a batch appended after the last cursor: never committed, rebuilt from the records
            OpenOptions::new()
                .write(true)
                .open(&stream_path)
                .and_then(|f| f.set_len(self.stream_bytes))
                .map_err(io_err("truncate", &stream_path))?;
        }
        let host = self.host.clone().unwrap_or_else(|| "local".into());
        let mut reducer = Reducer::new(&self.rid, &host);
        let mut expect = 1;
        if self.stream_bytes > 0 {
            let f = File::open(&stream_path).map_err(io_err("open", &stream_path))?;
            for line in BufReader::new(f).lines() {
                let line = line.map_err(io_err("read", &stream_path))?;
                let e =
                    serde_json::from_str::<Value>(&line).ok().and_then(|v| Event::from_json(&v));
                let Some(e) = e.filter(|e| e.seq == expect) else {
                    return Err(Error::Corrupt(format!(
                        "{}: seq {expect} is missing",
                        stream_path.display()
                    )));
                };
                reducer.apply(&e);
                expect += 1;
            }
        }
        if expect - 1 != self.pipe.seq {
            return Err(Error::Corrupt(format!(
                "{} ends at seq {}, its cursor at {}",
                stream_path.display(),
                expect - 1,
                self.pipe.seq
            )));
        }
        if self.stream_bytes > 0 {
            self.row = Some(reducer.snapshot().row());
            self.reducer = Some(reducer);
        }
        Ok(())
    }

    /// One poll at wall time `now` (unix ms): read, build, append, and write the cursor, row and
    /// snapshot when due.
    pub fn step(&mut self, now: i64) -> Result<Step, Error> {
        let began = std::time::Instant::now();
        let events = self.pipe.step(&self.run, now).map_err(io_err("read", &self.run))?;
        // the plan may have named the rid just now, before anything carries it
        self.sync_rid();
        let n = events.len();
        if n > 0 {
            self.append(&events, now, began)?;
        }
        let done = self.pipe.done();
        // the projections read records only when the stream does: the plan is read, and the
        // run is live or sealed. The call files come before the row, so a run that has a row
        // and records bodies always has its `calls/`.
        let planned = self.pipe.live.is_some();
        let tail = planned && self.pipe.dark.is_none();
        // `calls/` reads the layout's bodies (`public/bodies.jsonl` on native, the gateway's byte
        // copy). `state/` and `perf/` read development-root records (`world/state.jsonl`,
        // `spend.jsonl`, ...): on a native host those are private, so both stay off there until a
        // public/ source is accepted for them (#8 A15), and `coverage.json` lists `perf/` as
        // missing ([`NATIVE_OFF`])
        let auxiliary = self.pipe.layout != crate::source::Layout::Native;
        if planned {
            let r = self.calls.step(&self.run, &self.live, done, tail);
            self.logged("calls", r.map(drop));
        }
        if planned && auxiliary {
            let r = self.world_state.step(&self.run, &self.live, done, tail);
            self.logged("state", r.map(drop));
        }
        if let Some(plan) = &self.pipe.dark {
            // live off: a row for the provider, nothing else, until the seal
            let row = crate::reduce::dark_row(&self.rid, plan, &self.run);
            if self.row.as_ref() != Some(&row) {
                self.row = Some(row);
                self.row_dirty = true;
            }
        } else if let Some(r) = &self.reducer {
            let row = r.snapshot().row();
            if self.row.as_ref() != Some(&row) {
                self.row = Some(row);
                self.row_dirty = true;
            }
        }
        if self.row_dirty && (done || self.row_written_at.is_none_or(|w| now - w >= ROW_EVERY_MS)) {
            self.write_row(now)?;
        }
        let snapshot_due = self.since_snapshot >= SNAPSHOT_EVENTS ||
            (self.since_snapshot > 0 &&
                (done || self.snapshot_at.is_none_or(|w| now - w >= SNAPSHOT_EVERY_MS)));
        if snapshot_due {
            self.write_snapshot(now)?;
        }
        // after the row and snapshot: extraction reads them
        if tail && auxiliary {
            let r = self.perf.step(&self.run, &self.live, now, done);
            self.logged("perf", r.map(drop));
        }
        if done {
            // the coverage document first: the bundle below carries live/ as it stands (its
            // copy says `archive.state: pending`, and with archiving on how the run ended)
            self.decide_label(None);
            self.write_coverage(now)?;
            // last of all, once sealed: the archive bundle, from everything above
            let before = self.bundled;
            self.archive_once(None);
            if !before {
                // the outcome, written or failed, on disk where the push step and an operator
                // find it; a write failure here is logged like a projection's
                let r = self.write_coverage(now);
                self.logged("coverage", r.map_err(|e| io::Error::other(e.to_string())));
            }
        }
        Ok(Step { events: n, read: self.pipe.last_read })
    }

    /// The run has ended (its host says so: the controller exited, was refused or was killed):
    /// one more poll, and when that finds no seal and archiving is on, flush the row and snapshot
    /// as they stand and pack the archive bundle of what was recorded, labelled partial
    /// ([`crate::bundle::write_unsealed`], #8 A13). A sealed run is handled exactly as [`step`]
    /// handles it, and with archiving off an unsealed one exactly as a `--once` poll. Returns
    /// whether the run was sealed.
    ///
    /// [`step`]: Collector::step
    pub fn finish(&mut self, now: i64) -> Result<bool, Error> {
        self.step(now)?;
        if self.done() {
            return Ok(true);
        }
        if self.archive_options().is_none() {
            // archiving off: exactly what a `--once` poll of an unsealed run writes
            self.write_coverage(now)?;
            return Ok(false);
        }
        if self.row_dirty {
            self.write_row(now)?;
        }
        if self.since_snapshot > 0 {
            self.write_snapshot(now)?;
        }
        self.decide_label(Some(now));
        self.write_coverage(now)?;
        let before = self.bundled;
        self.archive_once(Some(now));
        if !before {
            let r = self.write_coverage(now);
            self.logged("coverage", r.map_err(|e| io::Error::other(e.to_string())));
        }
        Ok(false)
    }

    /// Write `coverage.json`: every source the run's layout expects and what was read of it, plus
    /// whether the plan was read, as of `now`.
    pub fn write_coverage(&self, now: i64) -> Result<(), Error> {
        let layout = self.pipe.layout;
        let plan = crate::source::plan_path(&self.run, layout);
        let plan_present = plan.is_file();
        let sources = self.pipe.follow.coverage(&self.run, layout);
        let mut missing: Vec<String> =
            sources.iter().filter(|c| !c.present).map(|c| c.file.clone()).collect();
        if layout == crate::source::Layout::Native {
            missing.extend(NATIVE_OFF.iter().map(|p| p.to_string()));
        }
        if !plan_present {
            missing.insert(
                0,
                plan.strip_prefix(&self.run).unwrap_or(&plan).to_string_lossy().into_owned(),
            );
        }
        let mut v = json!({
            "schema": COVERAGE_SCHEMA,
            "rid": self.rid,
            "layout": layout.as_str(),
            "sealed": self.pipe.done(),
            "atMs": now,
            "plan": {"present": plan_present},
            "sources": sources,
            "missing": missing,
            "archive": self.archive_outcome,
        });
        // how the run ended, once it did and only with archiving on (#8 A13)
        if let Some(l) = &self.label {
            v["partial"] = l.partial.into();
            v["failure"] = l.failure_json();
        }
        write_atomic(&self.live.join(COVERAGE), &v)
    }

    /// Log a projection's failure, once per collector: the stream goes on regardless.
    fn logged(&mut self, what: &str, r: io::Result<()>) {
        if let Err(e) = r &&
            !std::mem::replace(&mut self.projection_failed, true)
        {
            eprintln!(
                "openswarm collector: {}/{what}: {e} (logged once; the stream goes on)",
                self.live.display()
            );
        }
    }

    /// Append a batch at the step's wall time `now`, which `began` measures from.
    fn append(
        &mut self,
        events: &[Event],
        now: i64,
        began: std::time::Instant,
    ) -> Result<(), Error> {
        let host = self
            .host
            .get_or_insert_with(|| {
                self.host_override
                    .clone()
                    .or(self.pipe.plan_host.clone())
                    .unwrap_or_else(|| "local".into())
            })
            .clone();
        let reducer = self.reducer.get_or_insert_with(|| Reducer::new(&self.rid, &host));
        let mut buf = Vec::with_capacity(events.len() * 256);
        for e in events {
            let line = e.to_json(&self.rid, &host).to_string();
            // the reducer sees exactly what a reader of the stream will parse
            let back = serde_json::from_str::<Value>(&line).ok().and_then(|v| Event::from_json(&v));
            reducer.apply(back.as_ref().unwrap_or(e));
            buf.extend_from_slice(line.as_bytes());
            buf.push(b'\n');
        }
        let path = self.live.join(STREAM);
        let mut f = create_private(&path, true).map_err(io_err("open", &path))?;
        f.write_all(&buf).and_then(|()| f.flush()).map_err(io_err("append", &path))?;
        // the step's wall clock once the batch is in the stream: the collector's side of every lag
        let at = now + began.elapsed().as_millis() as i64;
        self.appended_at = Some(at);
        self.stream_bytes += buf.len() as u64;
        self.since_snapshot += events.len() as u64;
        self.write_cursor()?;
        // for watchers: a failure is logged, never the collector's
        if let Err(e) = self.write_metrics(at, events, buf.len()) &&
            !std::mem::replace(&mut self.metrics_failed, true)
        {
            eprintln!("openswarm collector: {e} (logged once; the stream goes on)");
        }
        Ok(())
    }

    /// One `metrics.jsonl` line for the batch just committed.
    fn write_metrics(&self, at: i64, events: &[Event], bytes: usize) -> Result<(), Error> {
        let mut lags: Vec<i64> =
            events.iter().filter(|e| lag_counts(e)).map(|e| at - e.t).collect();
        lags.sort_unstable();
        let catch_up = lags.first().is_some_and(|&newest| newest > CATCH_UP_MS);
        let (p50, max) = if catch_up {
            (None, None)
        } else {
            (lags.get(lags.len().saturating_sub(1) / 2).copied(), lags.last().copied())
        };
        let v = json!({
            "appendedAt": at,
            "seqFrom": events.first().map(|e| e.seq),
            "seqTo": events.last().map(|e| e.seq),
            "lines": events.len(),
            "bytes": bytes,
            "catchUp": catch_up,
            "lagMs": {"p50": p50, "max": max},
        });
        let mut line = v.to_string().into_bytes();
        line.push(b'\n');
        let path = self.live.join(METRICS);
        let mut f = create_private(&path, true).map_err(io_err("open", &path))?;
        f.write_all(&line).and_then(|()| f.flush()).map_err(io_err("append", &path))
    }

    fn write_cursor(&self) -> Result<(), Error> {
        let pipeline = serde_json::to_value(&self.pipe)
            .map_err(|e| Error::Corrupt(format!("the pipeline state does not serialize: {e}")))?;
        let v = json!({
            "schema": CURSOR_SCHEMA,
            "seq": self.pipe.seq,
            "streamBytes": self.stream_bytes,
            "appendedAt": self.appended_at,
            "host": self.host,
            "rev": self.rev,
            "pipeline": pipeline,
        });
        write_atomic(&self.live.join(CURSOR), &v)
    }

    fn write_row(&mut self, now: i64) -> Result<(), Error> {
        let Some(row) = &self.row else { return Ok(()) };
        self.rev += 1;
        let mut v = row.clone();
        if let Some(o) = v.as_object_mut() {
            o.insert("rev".into(), self.rev.into());
        }
        // the rev is committed first, so a restart never reuses one; before any event (a dark
        // run) there is no cursor, and a restart takes the rev from row.json itself
        if self.stream_bytes > 0 {
            self.write_cursor()?;
        }
        write_atomic(&self.live.join(ROW), &v)?;
        self.row_dirty = false;
        self.row_written_at = Some(now);
        Ok(())
    }

    fn write_snapshot(&mut self, now: i64) -> Result<(), Error> {
        let Some(r) = &self.reducer else { return Ok(()) };
        write_atomic(&self.live.join(SNAPSHOT), &r.snapshot().to_json())?;
        self.since_snapshot = 0;
        self.snapshot_at = Some(now);
        Ok(())
    }
}

/// Whether an event's `t` is when a producer wrote its record line, so `appendedAt − t` is the
/// collector's lag: guest facts, host timings, world events and stats, settled model calls, service
/// states and a written plan. Never an edge request (its `t` is when the request started), an
/// input, a refused or dispatched call, a synthesized plan or what the collector derives itself.
pub fn lag_counts(e: &Event) -> bool {
    // a stop or exit derived at the seal is timed at the manifest, not at a line's write
    if e.from_seal {
        return false;
    }
    match e.via.as_deref() {
        Some("facts-socket" | "timings:host" | "events" | "world-relay") => true,
        Some("spend") => {
            e.kind == "model.call" && e.data.get("phase").and_then(Value::as_str) == Some("settled")
        }
        Some("lifecycle") => {
            e.kind == "svc.state" ||
                (e.kind == "run.plan" && e.data.get("synthesized") != Some(&Value::Bool(true)))
        }
        _ => false,
    }
}

/// Cut a torn last line (no newline: a crash mid-append) off `path`, reading only its tail. Best
/// effort, like every write to it: a file that cannot be read or cut is left as it is.
fn trim_torn_tail(path: &Path) {
    let Ok(f) = OpenOptions::new().read(true).write(true).custom_flags(libc::O_NOFOLLOW).open(path)
    else {
        return;
    };
    let Ok(len) = f.metadata().map(|m| m.len()) else { return };
    // a metrics line is a few hundred bytes; walk back in chunks until a newline
    let mut end = len;
    let mut buf = vec![0u8; 4096];
    while end > 0 {
        let start = end.saturating_sub(buf.len() as u64);
        let chunk = &mut buf[..(end - start) as usize];
        if f.read_exact_at(chunk, start).is_err() {
            return;
        }
        if let Some(i) = chunk.iter().rposition(|&b| b == b'\n') {
            let keep = start + i as u64 + 1;
            if keep < len {
                let _ = f.set_len(keep);
            }
            return;
        }
        end = start;
    }
    // no newline at all: the only line is torn
    let _ = f.set_len(0);
}

/// Create the directory `path` (0700, or 0750 group-readable) unless it exists.
pub(crate) fn private_dir(path: &Path) -> io::Result<()> {
    match DirBuilder::new().mode(dir_mode()).create(path) {
        Err(e) if e.kind() != io::ErrorKind::AlreadyExists => Err(e),
        _ => Ok(()),
    }
}

/// Write a file beside `path` (0600, never through a symlink) with `write`, then rename it into
/// place, so a reader sees the old file or the whole new one. No fsync, as [`write_atomic`].
pub(crate) fn replace(
    path: &Path,
    write: impl FnOnce(&mut dyn io::Write) -> io::Result<()>,
) -> io::Result<()> {
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let tmp = path.with_file_name(format!(".{name}.{}.tmp", std::process::id()));
    let r = create_private(&tmp, false)
        .and_then(|f| {
            let mut w = io::BufWriter::new(f);
            write(&mut w)?;
            w.flush()
        })
        .and_then(|()| fs::rename(&tmp, path));
    if r.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    r
}

/// Write `v` beside `path` and rename it into place. No fsync: these files are for watchers and
/// are rebuilt from the records if lost.
fn write_atomic(path: &Path, v: &Value) -> Result<(), Error> {
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let tmp = path.with_file_name(format!(".{name}.{}.tmp", std::process::id()));
    let r = serde_json::to_vec(v)
        .map_err(io::Error::other)
        .and_then(|b| create_private(&tmp, false)?.write_all(&b))
        .and_then(|()| fs::rename(&tmp, path));
    if r.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    r.map_err(io_err("write", path))
}

/// How [`run`] ended: why (`None` after a `--once` poll of an unsealed run) and the last `seq`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ran {
    /// Why it returned.
    pub end: Option<End>,
    /// The last `seq` written.
    pub seq: u64,
    /// The archive bundle written or found at the seal, when archiving was on.
    pub bundle: Option<PathBuf>,
}

/// Follow `run`, polling every [`POLL`], until it is sealed and everything is written, until the
/// run directory disappears, or until no record has grown for `idle` (a run whose manifest never
/// comes). With `once`, poll once and return.
pub fn run(
    run: &Path,
    host: Option<String>,
    once: bool,
    idle: Duration,
    archive: Archive,
) -> Result<Ran, Error> {
    let mut c = Collector::open_with(run, host, archive)?;
    let mut active = std::time::Instant::now();
    loop {
        if !run.is_dir() {
            return Ok(Ran { end: Some(End::Gone), seq: c.seq(), bundle: None });
        }
        let step = match c.step(now_ms()) {
            Ok(s) => s,
            // deleted while this step read or wrote
            Err(_) if !run.is_dir() => {
                return Ok(Ran { end: Some(End::Gone), seq: c.seq(), bundle: None });
            }
            Err(e) => return Err(e),
        };
        if c.done() {
            return Ok(Ran {
                end: Some(End::Sealed),
                seq: c.seq(),
                bundle: c.bundle().map(Path::to_path_buf),
            });
        }
        if once {
            // what one poll found, for the operator: an unsealed run's partial coverage
            c.write_coverage(now_ms())?;
            return Ok(Ran { end: None, seq: c.seq(), bundle: None });
        }
        if step.read > 0 || step.events > 0 {
            active = std::time::Instant::now();
        } else if active.elapsed() >= idle {
            return Ok(Ran { end: Some(End::Idle), seq: c.seq(), bundle: None });
        }
        std::thread::sleep(POLL);
    }
}

/// The run has ended: open its collector, poll once and, when no seal came, pack what was
/// recorded ([`Collector::finish`]). `end` is `Sealed` for a sealed run and `None` otherwise;
/// `bundle` is the bundle written or found, sealed or partial.
pub fn finish(run: &Path, host: Option<String>, archive: Archive) -> Result<Ran, Error> {
    let mut c = Collector::open_with(run, host, archive)?;
    let sealed = c.finish(now_ms())?;
    Ok(Ran {
        end: sealed.then_some(End::Sealed),
        seq: c.seq(),
        bundle: c.bundle().map(Path::to_path_buf),
    })
}

/// The host's wall clock, unix ms.
pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}
