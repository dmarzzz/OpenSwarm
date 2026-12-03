//! The run's logs: the input log (the sequencer's seam), the event log, the observer's feed (a
//! chunked, bounded index into the event log; [`Feed`] says what it retains), and the final state,
//! all written by the one thread that owns the engine.
//!
//! The durability contract (ADR `src/docs/RUST_RECORDING.md`, ported from the legacy `journal.py`):
//! an input is written and fsynced **before** the engine applies it and before any reply
//! acknowledges it; the run directory is fsynced when a log is created in it; `final.json` is
//! written to a temporary, fsynced, renamed into place and the directory fsynced, after the event
//! log is fsynced. The mode is [`DURABILITY`]: one fsync per input, no group commit (a group-commit
//! window would have to keep the same acknowledgment contract; none is implemented). A failed write
//! or fsync is a [`DurabilityError`] naming the file and the operation; the sequencer turns it into
//! the run's fatal error, so the input is never acknowledged and the run never gets a success
//! receipt. [`Backing`] is the seam tests inject failures through.

use std::{
    collections::VecDeque,
    fs::{File, OpenOptions},
    io,
    os::unix::fs::{FileExt as _, OpenOptionsExt as _},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, RwLock},
};

use bytes::Bytes;

use openswarm_proto::{Event, Input};
use serde_json::{json, Value};
use tokio::sync::watch;

/// How the world server makes the record durable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Durability {
    /// `fsync-each-input`: every input is fsynced before it is applied.
    pub mode: &'static str,
    /// The group-commit window in ms; 0 means none (every input on its own).
    pub group_commit_ms: u64,
}

impl Durability {
    /// As `manifest.json` records it: `{mode, groupCommitMs}`.
    pub fn to_json(self) -> Value {
        json!({"mode": self.mode, "groupCommitMs": self.group_commit_ms})
    }
}

/// The one durability mode this server has.
pub const DURABILITY: Durability = Durability { mode: "fsync-each-input", group_commit_ms: 0 };

/// A write or fsync of a record file failed: which file, which operation, the OS error.
#[derive(Debug)]
pub struct DurabilityError {
    /// The file.
    pub path: PathBuf,
    /// `create`, `write`, `fsync`, `rename`, `fsync directory`, `encode`.
    pub op: &'static str,
    /// The OS error.
    pub source: io::Error,
}

impl std::fmt::Display for DurabilityError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} {}: {}", self.op, self.path.display(), self.source)
    }
}

impl std::error::Error for DurabilityError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

fn fail(path: &Path, op: &'static str) -> impl FnOnce(io::Error) -> DurabilityError {
    let path = path.to_path_buf();
    move |source| DurabilityError { path, op, source }
}

/// What a log is written to: a file, or in tests something that fails on cue.
pub trait Backing: Send {
    /// Write all of `bytes`.
    fn write_all(&mut self, bytes: &[u8]) -> io::Result<()>;
    /// Make everything written so far durable (fsync).
    fn sync(&mut self) -> io::Result<()>;
}

impl Backing for File {
    fn write_all(&mut self, bytes: &[u8]) -> io::Result<()> {
        io::Write::write_all(self, bytes)
    }

    fn sync(&mut self) -> io::Result<()> {
        self.sync_all()
    }
}

/// What the record says once an input is durable: its sequence number and the sha256 of the exact
/// line recorded. The development path computes it from what it fsynced; the native path receives
/// it from the Witness.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ack {
    /// The input's `seq`.
    pub seq: u64,
    /// `sha256:<hex>` of the recorded line (the JSON and its newline).
    pub digest: String,
}

/// Where the sequencer makes every input durable **before** the engine applies it and before
/// anything acknowledges it. This is the seam between the two profiles (ADR
/// `src/docs/RUST_RECORDING.md` §6):
///
/// - development: [`FileInputLog`], `inputs.jsonl` written and fsynced line by line in this
///   process;
/// - native (root's composition): a synchronous sequencer → Witness RPC that answers `seq` + digest
///   within a deadline; a missed or wrong acknowledgment is a [`DurabilityError`] (`op: "ack"`) and
///   refuses the input before it is applied, exactly as a failed fsync does here.
///
/// Either way `append` returns only when the input is durable, with the [`Ack`] that says so, and
/// an error stops the world server: an input it cannot record is one it must not apply or
/// acknowledge.
///
/// The engine's sink is built over any such log as `|i|
/// log.append(i).map(drop).map_err(SinkError::from_error)`;
/// C10's `WitnessInputLog::append_acknowledged(&Input) -> Result<Ack, WitnessError>`
/// (`openswarm-world/src/access.rs` in the transport lane) plugs in the same way, its
/// `WitnessError` kept as the `SinkError`'s source, and the engine stops before apply on `Err`
/// (root integrates the adapter).
pub trait InputLog: Send {
    /// Make one input durable and answer its acknowledgment.
    fn append(&mut self, input: &Input) -> Result<Ack, DurabilityError>;
}

/// `inputs.jsonl`: one JSON line per input, each written with one write and fsynced before `append`
/// returns.
pub struct FileInputLog {
    path: PathBuf,
    f: Box<dyn Backing>,
}

impl FileInputLog {
    /// Create the log (it must not exist yet, or be empty: a run's input log is never appended to
    /// by a second server) and fsync the directory it was created in.
    pub fn create(path: &Path) -> Result<Self, DurabilityError> {
        Ok(FileInputLog { path: path.to_path_buf(), f: Box::new(create_log(path)?) })
    }

    /// The log over `backing` (tests: a backing that fails).
    pub fn with_backing(path: &Path, backing: Box<dyn Backing>) -> Self {
        FileInputLog { path: path.to_path_buf(), f: backing }
    }
}

impl InputLog for FileInputLog {
    fn append(&mut self, input: &Input) -> Result<Ack, DurabilityError> {
        let mut line = serde_json::to_vec(input).map_err(|e| DurabilityError {
            path: self.path.clone(),
            op: "encode",
            source: io::Error::other(e),
        })?;
        line.push(b'\n');
        self.f.write_all(&line).map_err(fail(&self.path, "write"))?;
        self.f.sync().map_err(fail(&self.path, "fsync"))?;
        use sha2::Digest as _;
        Ok(Ack {
            seq: input.seq,
            digest: format!("sha256:{}", hex::encode(sha2::Sha256::digest(&line))),
        })
    }
}

/// fsync a directory, so a new or renamed entry in it is on disk.
pub fn sync_dir(dir: &Path) -> Result<(), DurabilityError> {
    let d = File::open(dir).map_err(fail(dir, "open directory"))?;
    d.sync_all().map_err(fail(dir, "fsync directory"))
}

fn parent(path: &Path) -> PathBuf {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map_or_else(|| PathBuf::from("."), Path::to_path_buf)
}

/// Open a record file for appending: created if missing (never through a symlink), refused if it
/// already holds anything, its directory fsynced so the entry is on disk.
pub fn create_log(path: &Path) -> Result<File, DurabilityError> {
    let f = OpenOptions::new()
        .create(true)
        .append(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
        .map_err(fail(path, "create"))?;
    let m = f.metadata().map_err(fail(path, "fstat"))?;
    if !m.is_file() {
        return Err(DurabilityError {
            path: path.to_path_buf(),
            op: "fstat",
            source: io::Error::other("not a regular file"),
        });
    }
    if m.len() > 0 {
        return Err(DurabilityError {
            path: path.to_path_buf(),
            op: "create",
            source: io::Error::new(
                io::ErrorKind::AlreadyExists,
                "already has records: a run directory is written by one world server",
            ),
        });
    }
    sync_dir(&parent(path))?;
    Ok(f)
}

/// Events per chunk of the feed's index (8 bytes each: 512 KiB a chunk).
pub const FEED_CHUNK: usize = 64 * 1024;
/// Chunks of the feed's index kept in memory: the newest `FEED_RETAIN * FEED_CHUNK` events (2 Mi,
/// 16 MiB) are found by lookup; older ones from a checkpoint in the file.
pub const FEED_RETAIN: usize = 32;
/// Events between the feed's file checkpoints (8 bytes each, kept for the whole run): a `since`
/// older than the retained index skips at most this many lines of the file.
pub const FEED_STRIDE: usize = 1024;
/// Checkpoints per segment of the checkpoint list (512 KiB a segment, one per 64 Mi events).
const BASES_SEG: usize = 64 * 1024;

/// Where events' lines end in `events.jsonl`, in fixed-size chunks.
///
/// Only the newest `retain` chunks are kept; a full chunk past that is recycled as the next one, so
/// in steady state a push allocates nothing and never copies an offset. Checkpoint `k` is where the
/// line of event `k * stride + 1` starts (one u64 per `stride` events, kept for the whole run, in
/// fixed segments): an event whose chunk was recycled is found by reading the file from the
/// checkpoint before it, skipping fewer than `stride` lines.
struct Index {
    chunk: usize,
    stride: usize,
    /// The retained chunks, oldest first; the last one is being filled.
    chunks: VecDeque<Vec<u64>>,
    /// The chunk number of `chunks[0]`.
    first: u64,
    /// Checkpoint `k` is `bases[k / BASES_SEG][k % BASES_SEG]`.
    bases: Vec<Vec<u64>>,
    /// Events pushed.
    len: u64,
    /// The end of the last event pushed.
    pos: u64,
}

impl Index {
    /// Where event `n`'s line ends (`n` >= 1), if its chunk is retained.
    fn end_of(&self, n: u64) -> Option<u64> {
        let i = n - 1;
        let c = (i / self.chunk as u64).checked_sub(self.first)?;
        self.chunks.get(c as usize)?.get((i % self.chunk as u64) as usize).copied()
    }

    /// Checkpoint `k`.
    fn base(&self, k: u64) -> u64 {
        self.bases[k as usize / BASES_SEG][k as usize % BASES_SEG]
    }

    /// Checkpoints kept.
    #[cfg(test)]
    fn checkpoints(&self) -> usize {
        self.bases.iter().map(Vec::len).sum()
    }

    /// Where the line of the event after `n` starts, if `n` is 0 or retained.
    fn start_after(&self, n: u64) -> Option<u64> {
        if n == 0 {
            Some(0)
        } else {
            self.end_of(n)
        }
    }
}

/// How [`Feed::since`] finds the bytes it answers.
enum Plan {
    /// The byte range, from the index.
    Range(u64, u64),
    /// Read from `base` (a checkpoint), skip `skip` lines, answer the next `take`.
    Scan { base: u64, skip: u64, take: u64 },
}

/// The observer's view of `events.jsonl`: where each event's line ends in the file (the lines
/// themselves stay on disk), and how many of them are flushed. `notify` publishes what was flushed;
/// readers never read past it.
///
/// The index is chunked ([`FEED_CHUNK`] events a chunk) and bounded: the newest [`FEED_RETAIN`]
/// chunks are kept (16 MiB), plus a file checkpoint every [`FEED_STRIDE`] events (8 bytes per 1 Ki
/// events, about 2.9 MB over 372 M events). The engine's push is O(1) under the lock: a new chunk
/// or checkpoint segment is allocated before the lock is taken, and once `retain` chunks exist the
/// oldest is recycled, so no offset is ever copied. The only growth under the lock is the outer
/// list of checkpoint segments (one pointer per 64 Mi events, amortized). A `since` older than the
/// retained range reads the file from the checkpoint before it (fewer than `stride` lines
/// skipped); the file is the record, and the answer is the same bytes. Readers take the lock only
/// for the lookup, never across the file read.
pub struct Feed {
    path: PathBuf,
    /// The index's geometry (fixed; also in [`Index`]), read by the engine's push without a lock.
    chunk: u64,
    retain: u64,
    stride: u64,
    index: RwLock<Index>,
    /// Bytes read by file scans (tests).
    #[cfg(test)]
    scanned: std::sync::atomic::AtomicU64,
    /// `(events flushed, game closed and final written)`.
    tx: watch::Sender<(u64, bool)>,
}

impl Feed {
    /// A feed over the event log at `path` (empty so far).
    pub fn new(path: &Path) -> Arc<Feed> {
        Feed::with_geometry(path, FEED_CHUNK, FEED_RETAIN, FEED_STRIDE)
    }

    /// A feed with `chunk` events per index chunk, `retain` chunks kept, a checkpoint every
    /// `stride` events (tests: small ones).
    fn with_geometry(path: &Path, chunk: usize, retain: usize, stride: usize) -> Arc<Feed> {
        assert!(
            chunk > 0 && retain > 0 && stride > 0,
            "a feed index needs a chunk, one retained and a stride"
        );
        Arc::new(Feed {
            path: path.to_path_buf(),
            chunk: chunk as u64,
            retain: retain as u64,
            stride: stride as u64,
            #[cfg(test)]
            scanned: std::sync::atomic::AtomicU64::new(0),
            index: RwLock::new(Index {
                chunk,
                stride,
                chunks: VecDeque::with_capacity(retain),
                first: 0,
                bases: Vec::new(),
                len: 0,
                pos: 0,
            }),
            tx: watch::channel((0, false)).0,
        })
    }

    fn push(&self, len: u64, end: u64) {
        // only the engine's thread pushes, so `len` (the events pushed before this one) tells
        // whether this push opens a chunk, and whether that chunk is new or recycled
        let (chunk, retain) = (self.chunk, self.retain);
        let opens = len.is_multiple_of(chunk);
        let fresh = (opens && len / chunk < retain).then(|| Vec::with_capacity(chunk as usize));
        let checkpoint = len.is_multiple_of(self.stride);
        let segment = (checkpoint && (len / self.stride).is_multiple_of(BASES_SEG as u64))
            .then(|| Vec::with_capacity(BASES_SEG));
        let mut ix = self.index.write().unwrap_or_else(|p| p.into_inner());
        if checkpoint {
            let base = ix.pos;
            if let Some(seg) = segment {
                ix.bases.push(seg);
            }
            if let Some(seg) = ix.bases.last_mut() {
                seg.push(base);
            }
        }
        if opens {
            let mut c = match fresh {
                Some(c) => c,
                None => {
                    ix.first += 1;
                    ix.chunks.pop_front().unwrap_or_default()
                }
            };
            c.clear();
            ix.chunks.push_back(c);
        }
        if let Some(c) = ix.chunks.back_mut() {
            c.push(end);
        }
        ix.len += 1;
        ix.pos = end;
    }

    /// Publish every event written so far (call after the event log is flushed), and whether the
    /// record is final.
    pub fn notify(&self, done: bool) {
        let n = self.index.read().unwrap_or_else(|p| p.into_inner()).len;
        self.tx.send_if_modified(|cur| {
            let changed = *cur != (n, done);
            *cur = (n, done);
            changed
        });
    }

    /// The published events numbered after `since` (event `n` is line `n`), at most `max`, as JSON
    /// lines; and how many that is.
    pub fn since(&self, since: u64, max: usize) -> io::Result<(Bytes, u64)> {
        let published = self.tx.borrow().0;
        let (from, to) = (since.min(published), since.saturating_add(max as u64).min(published));
        if from >= to {
            return Ok((Bytes::new(), 0));
        }
        let plan = {
            let ix = self.index.read().unwrap_or_else(|p| p.into_inner());
            match (ix.start_after(from), ix.end_of(to)) {
                (Some(start), Some(end)) => Plan::Range(start, end),
                _ => {
                    let stride = ix.stride as u64;
                    Plan::Scan {
                        base: ix.base(from / stride),
                        skip: from % stride,
                        take: to - from,
                    }
                }
            }
        };
        let buf = match plan {
            Plan::Range(start, end) => {
                let mut buf = vec![0; (end - start) as usize];
                File::open(&self.path)?.read_exact_at(&mut buf, start)?;
                buf
            }
            Plan::Scan { base, skip, take } => {
                let (buf, _read) = scan(&self.path, base, skip, take)?;
                #[cfg(test)]
                self.scanned.fetch_add(_read, std::sync::atomic::Ordering::Relaxed);
                buf
            }
        };
        Ok((buf.into(), to - from))
    }

    /// Watch `(published, done)`.
    pub fn subscribe(&self) -> watch::Receiver<(u64, bool)> {
        self.tx.subscribe()
    }
}

/// From `base` in `path`, skip `skip` lines and answer the next `take` (each with its newline); a
/// line missing or torn is `UnexpectedEof`. Also answers the bytes consumed (skipped and taken).
fn scan(path: &Path, base: u64, skip: u64, take: u64) -> io::Result<(Vec<u8>, u64)> {
    let mut f = File::open(path)?;
    io::Seek::seek(&mut f, io::SeekFrom::Start(base))?;
    let mut r = io::BufReader::with_capacity(64 * 1024, f);
    let mut line = Vec::new();
    let mut out = Vec::new();
    let mut read = 0;
    for i in 0..skip + take {
        let into = if i < skip {
            line.clear();
            &mut line
        } else {
            &mut out
        };
        let before = into.len();
        let n = io::BufRead::read_until(&mut r, b'\n', into)?;
        read += n as u64;
        if n == 0 || into[before + n - 1] != b'\n' {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "events.jsonl ends before a published event",
            ));
        }
    }
    Ok((out, read))
}

/// A buffered writer over a [`Backing`]: the event log's lines are buffered and flushed after every
/// request the engine served; `sync` makes them durable before `final.json` is published.
struct Buffered {
    inner: Box<dyn Backing>,
    buf: Vec<u8>,
}

impl Buffered {
    fn flush(&mut self) -> io::Result<()> {
        if !self.buf.is_empty() {
            let r = self.inner.write_all(&self.buf);
            self.buf.clear();
            r?;
        }
        Ok(())
    }
}

/// The event log (`events.jsonl`, buffered, flushed after every request the engine served, fsynced
/// before the final state is published) and the feed.
pub struct EventLog {
    path: PathBuf,
    w: Buffered,
    feed: Arc<Feed>,
    pos: u64,
    /// Events written.
    n: u64,
    error: Option<DurabilityError>,
}

impl EventLog {
    /// Create `events.jsonl` (empty or missing) and its feed.
    pub fn create(path: &Path) -> Result<(Self, Arc<Feed>), DurabilityError> {
        let f = create_log(path)?;
        Ok(Self::with_backing(path, Box::new(f)))
    }

    /// The log over `backing` (tests: a backing that fails).
    pub fn with_backing(path: &Path, backing: Box<dyn Backing>) -> (Self, Arc<Feed>) {
        let feed = Feed::new(path);
        let log = EventLog {
            path: path.to_path_buf(),
            w: Buffered { inner: backing, buf: Vec::with_capacity(64 * 1024) },
            feed: feed.clone(),
            pos: 0,
            n: 0,
            error: None,
        };
        (log, feed)
    }

    fn note(&mut self, op: &'static str, e: io::Error) {
        if self.error.is_none() {
            self.error = Some(DurabilityError { path: self.path.clone(), op, source: e });
        }
    }

    /// Write one event and add it to the feed.
    pub fn event(&mut self, e: &Event) {
        let mut line = match serde_json::to_vec(e) {
            Ok(l) => l,
            Err(err) => {
                self.note("encode", io::Error::other(err));
                return;
            }
        };
        line.push(b'\n');
        self.w.buf.extend_from_slice(&line);
        if self.w.buf.len() >= 64 * 1024 &&
            let Err(err) = self.w.flush()
        {
            self.note("write", err);
        }
        self.pos += line.len() as u64;
        self.feed.push(self.n, self.pos);
        self.n += 1;
    }

    fn first_error(&self) -> Result<(), String> {
        self.error.as_ref().map_or(Ok(()), |e| Err(e.to_string()))
    }

    /// Flush to the file; the first write error so far, if any.
    pub fn flush(&mut self) -> Result<(), String> {
        if let Err(err) = self.w.flush() {
            self.note("write", err);
        }
        self.first_error()
    }

    /// Flush and fsync: every event so far is on disk, or the first error.
    pub fn sync(&mut self) -> Result<(), String> {
        self.flush()?;
        if let Err(err) = self.w.inner.sync() {
            self.note("fsync", err);
        }
        self.first_error()
    }
}

/// The first error any sink hit; the engine's thread checks it after every request and stops on
/// one.
pub type Fatal = Arc<Mutex<Option<String>>>;

/// Write `bytes` to `path` durably and atomically: a temporary file beside it (never through a
/// symlink), written, fsynced, renamed over `path`, the directory fsynced. On failure the temporary
/// is removed and nothing is published.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), DurabilityError> {
    let tmp = path.with_extension("json.tmp");
    let result = (|| {
        let mut f = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(&tmp)
            .map_err(fail(&tmp, "create"))?;
        io::Write::write_all(&mut f, bytes).map_err(fail(&tmp, "write"))?;
        f.sync_all().map_err(fail(&tmp, "fsync"))?;
        drop(f);
        std::fs::rename(&tmp, path).map_err(fail(path, "rename"))?;
        sync_dir(&parent(path))
    })();
    if result.is_err() &&
        let Err(e) = std::fs::remove_file(&tmp) &&
        e.kind() != io::ErrorKind::NotFound
    {
        tracing::warn!("the temporary {} could not be removed: {e}", tmp.display());
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A feed with `chunk`-event chunks, `retain` kept, a checkpoint every `stride`, over `n`
    /// events written to a file in `d` (event `i`'s line is `{"n":i,...}` padded to vary its
    /// length); the file's lines.
    fn feed_over(
        d: &Path,
        (chunk, retain, stride): (usize, usize, usize),
        n: u64,
    ) -> (Arc<Feed>, Vec<Vec<u8>>) {
        std::fs::create_dir_all(d).unwrap();
        let path = d.join("events.jsonl");
        let feed = Feed::with_geometry(&path, chunk, retain, stride);
        let mut file = Vec::new();
        let mut lines = Vec::new();
        for i in 1..=n {
            let line = format!("{{\"n\":{i},\"pad\":\"{}\"}}\n", "x".repeat((i % 7) as usize))
                .into_bytes();
            file.extend_from_slice(&line);
            feed.push(i - 1, file.len() as u64);
            lines.push(line);
        }
        std::fs::write(&path, &file).unwrap();
        feed.notify(false);
        (feed, lines)
    }

    /// Every `since(s, max)` answers exactly lines `s+1..=min(s+max, n)`.
    fn every_page_matches(feed: &Feed, lines: &[Vec<u8>]) {
        let n = lines.len() as u64;
        for since in 0..=n + 2 {
            for max in 0..=n as usize + 2 {
                let (b, k) = feed.since(since, max).unwrap();
                let from = since.min(n) as usize;
                let to = (since.saturating_add(max as u64)).min(n) as usize;
                assert_eq!(k as usize, to.saturating_sub(from), "since {since} max {max}");
                let want: Vec<u8> = lines[from..to.max(from)].concat();
                assert_eq!(&b[..], &want[..], "since {since} max {max}");
            }
        }
    }

    #[test]
    fn the_feed_reads_across_chunks() {
        let d = std::env::temp_dir().join(format!("osw-feed-chunks-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let (feed, lines) = feed_over(&d, (4, 1000, 4), 23);
        {
            let ix = feed.index.read().unwrap();
            assert_eq!((ix.chunks.len(), ix.first, ix.checkpoints(), ix.len), (6, 0, 6, 23));
        }
        every_page_matches(&feed, &lines);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_since_older_than_the_retained_index_reads_the_file_from_a_checkpoint() {
        let d = std::env::temp_dir().join(format!("osw-feed-retain-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let (feed, lines) = feed_over(&d, (4, 2, 3), 23);
        {
            let ix = feed.index.read().unwrap();
            // events 17..=23 are retained (chunks 4 and 5); 1..=16 come from the file, from a
            // checkpoint every 3 events
            assert_eq!((ix.chunks.len(), ix.first, ix.checkpoints()), (2, 4, 8));
            assert!(ix.end_of(16).is_none() && ix.end_of(17).is_some());
            assert!(ix.chunks.iter().all(|c| c.capacity() == 4), "recycled, never regrown");
        }
        every_page_matches(&feed, &lines);
        // a file shorter than what was published is an error, not a short page
        std::fs::write(d.join("events.jsonl"), lines[..3].concat()).unwrap();
        assert_eq!(feed.since(1, 5).unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
        // ... and so is one cut mid-line
        let mut torn = lines[..4].concat();
        torn.extend_from_slice(&lines[4][..5]);
        std::fs::write(d.join("events.jsonl"), torn).unwrap();
        let e = feed.since(1, 5).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::UnexpectedEof);
        assert_eq!(feed.since(1, 3).unwrap().1, 3, "the whole lines before the cut still read");
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn one_retained_chunk_still_answers_every_page() {
        let d = std::env::temp_dir().join(format!("osw-feed-retain1-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let (feed, lines) = feed_over(&d, (4, 1, 2), 23);
        {
            let ix = feed.index.read().unwrap();
            assert_eq!((ix.chunks.len(), ix.first), (1, 5));
            assert!(ix.end_of(20).is_none() && ix.end_of(21).is_some());
        }
        every_page_matches(&feed, &lines);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn events_written_through_the_event_log_index_by_their_count() {
        let d = std::env::temp_dir().join(format!("osw-feed-log-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let path = d.join("events.jsonl");
        let feed = Feed::with_geometry(&path, 4, 2, 3);
        let mut log = EventLog {
            path: path.clone(),
            w: Buffered { inner: Box::new(create_log(&path).unwrap()), buf: Vec::new() },
            feed: feed.clone(),
            pos: 0,
            n: 0,
            error: None,
        };
        for n in 1..=37 {
            log.event(&Event {
                n,
                seq: n,
                t: 0,
                actor: "arena".into(),
                kind: "task.post".into(),
                data: json!({"pad": "y".repeat((n % 5) as usize)}),
                reason: None,
            });
        }
        log.flush().unwrap();
        feed.notify(true);
        assert_eq!(log.n, 37);
        {
            let ix = feed.index.read().unwrap();
            assert_eq!((ix.len, ix.chunks.len(), ix.first, ix.checkpoints()), (37, 2, 8, 13));
            assert_eq!(ix.pos, log.pos);
        }
        let file = std::fs::read(&path).unwrap();
        let lines: Vec<Vec<u8>> =
            file.split_inclusive(|&b| b == b'\n').map(<[u8]>::to_vec).collect();
        assert_eq!(lines.len(), 37);
        every_page_matches(&feed, &lines);
        assert_eq!(*feed.subscribe().borrow(), (37, true));
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// What `/events/stream` from 0 reads (its 512-event batches) from a run past the retained
    /// index, in bytes of the file scanned, for a checkpoint every `stride` events.
    fn stream_from_zero_scans(d: &Path, stride: usize) -> (u64, u64) {
        let (feed, lines) = feed_over(d, (4096, 1, stride), 20_000);
        let mut next = 0;
        while next < 20_000 {
            let (b, n) = feed.since(next, 512).unwrap();
            assert_eq!(&b[..], &lines[next as usize..(next + n) as usize].concat()[..]);
            next += n;
        }
        let file: u64 = lines.iter().map(|l| l.len() as u64).sum();
        (feed.scanned.load(Ordering::Relaxed), file)
    }

    #[test]
    fn a_stream_from_zero_past_the_retained_index_reads_the_file_about_once() {
        let d = std::env::temp_dir().join(format!("osw-feed-stream-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        // 20 000 events, 4096-event chunks, one kept: events 1..=16 384 are only in the file
        let (scanned, file) = stream_from_zero_scans(&d, FEED_STRIDE);
        assert!(scanned <= 2 * file, "scanned {scanned} bytes of a {file}-byte file");
        // checkpoints only at chunk starts (the first P7 commit) scan several times the file
        let (coarse, _) = stream_from_zero_scans(&d.join("coarse"), 4096);
        assert!(coarse > 3 * file, "chunk-spaced checkpoints scanned only {coarse} of {file}");
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// `cargo test -p openswarm-world --release -- --ignored feed_push`: 5M pushes allocate an
    /// index buffer only at chunk boundaries (none once `FEED_RETAIN` chunks exist: the oldest
    /// is recycled), and no chunk ever regrows (so nothing is copied under the lock).
    #[test]
    #[ignore = "benchmark"]
    fn feed_push_allocates_only_at_chunk_boundaries() {
        const N: u64 = 5_000_000;
        let feed = Feed::new(Path::new("/nonexistent/events.jsonl"));
        let mut buffers = std::collections::BTreeSet::new();
        let (mut slowest, t) = (std::time::Duration::ZERO, std::time::Instant::now());
        for i in 0..N {
            let p = std::time::Instant::now();
            feed.push(i, (i + 1) * 100);
            slowest = slowest.max(p.elapsed());
            if i % FEED_CHUNK as u64 == 0 {
                let ix = feed.index.read().unwrap();
                let c = ix.chunks.back().unwrap();
                assert_eq!(c.capacity(), FEED_CHUNK, "a chunk is allocated once, at its size");
                buffers.insert(c.as_ptr() as usize);
            }
        }
        let took = t.elapsed();
        let started = N.div_ceil(FEED_CHUNK as u64);
        eprintln!(
            "{N} pushes in {took:?} ({:.1} ns/push, slowest {slowest:?}), {} index buffers for {started} chunks",
            took.as_nanos() as f64 / N as f64,
            buffers.len()
        );
        assert_eq!(buffers.len(), FEED_RETAIN, "chunks past the retained ones reuse a buffer");
        let ix = feed.index.read().unwrap();
        assert!(ix.chunks.iter().all(|c| c.capacity() == FEED_CHUNK), "no chunk regrew");
        assert_eq!(
            (ix.chunks.len(), ix.checkpoints() as u64, ix.len),
            (FEED_RETAIN, N.div_ceil(FEED_STRIDE as u64), N)
        );
        assert_eq!(ix.end_of(N), Some(N * 100));
        assert_eq!(
            ix.end_of(N - (FEED_RETAIN * FEED_CHUNK) as u64),
            None,
            "older events are in the file"
        );
    }

    /// A backing that fails on the `n`th call of `op` (`write` or `fsync`), counting calls.
    pub(crate) struct Faulty {
        pub fail_write_at: Option<usize>,
        pub fail_sync_at: Option<usize>,
        pub writes: Arc<AtomicUsize>,
        pub syncs: Arc<AtomicUsize>,
        pub written: Arc<Mutex<Vec<u8>>>,
    }

    impl Backing for Faulty {
        fn write_all(&mut self, bytes: &[u8]) -> io::Result<()> {
            let n = self.writes.fetch_add(1, Ordering::SeqCst) + 1;
            if self.fail_write_at == Some(n) {
                return Err(io::Error::new(io::ErrorKind::StorageFull, "injected: no space left"));
            }
            self.written.lock().unwrap().extend_from_slice(bytes);
            Ok(())
        }

        fn sync(&mut self) -> io::Result<()> {
            let n = self.syncs.fetch_add(1, Ordering::SeqCst) + 1;
            if self.fail_sync_at == Some(n) {
                return Err(io::Error::other("injected: fsync failed (EIO)"));
            }
            Ok(())
        }
    }

    fn input(seq: u64) -> Input {
        Input {
            seq,
            t: 1000 + seq as i64,
            k: "act".into(),
            agent: Some("agent-1".into()),
            body: Some(json!({"a": "ping"})),
            why: None,
            req: None,
        }
    }

    #[test]
    fn every_input_is_written_then_fsynced_and_a_failure_is_named() {
        let writes = Arc::new(AtomicUsize::new(0));
        let syncs = Arc::new(AtomicUsize::new(0));
        let written = Arc::new(Mutex::new(Vec::new()));
        let f = Faulty {
            fail_write_at: None,
            fail_sync_at: Some(2),
            writes: writes.clone(),
            syncs: syncs.clone(),
            written: written.clone(),
        };
        let mut log = FileInputLog::with_backing(Path::new("/run/inputs.jsonl"), Box::new(f));
        let ack = log.append(&input(1)).unwrap();
        assert_eq!((writes.load(Ordering::SeqCst), syncs.load(Ordering::SeqCst)), (1, 1));
        assert_eq!(ack.seq, 1);
        assert!(ack.digest.starts_with("sha256:") && ack.digest.len() == 7 + 64, "{}", ack.digest);
        let e = log.append(&input(2)).unwrap_err();
        assert_eq!(e.to_string(), "fsync /run/inputs.jsonl: injected: fsync failed (EIO)");
        assert_eq!(e.op, "fsync");
        assert!(std::error::Error::source(&e).is_some());
        let syncs = Arc::new(AtomicUsize::new(0));
        let f = Faulty {
            fail_write_at: Some(1),
            fail_sync_at: None,
            writes: Arc::default(),
            syncs: syncs.clone(),
            written,
        };
        let mut log = FileInputLog::with_backing(Path::new("/run/inputs.jsonl"), Box::new(f));
        let e = log.append(&input(3)).unwrap_err();
        assert_eq!(e.op, "write");
        assert_eq!(e.source.kind(), io::ErrorKind::StorageFull);
        assert_eq!(syncs.load(Ordering::SeqCst), 0, "no fsync after a failed write");
    }

    #[test]
    fn the_event_log_syncs_before_the_final_state_and_reports_the_first_failure() {
        let written = Arc::new(Mutex::new(Vec::new()));
        let f = Faulty {
            fail_write_at: None,
            fail_sync_at: Some(1),
            writes: Arc::default(),
            syncs: Arc::default(),
            written: written.clone(),
        };
        let (mut log, feed) = EventLog::with_backing(Path::new("/run/events.jsonl"), Box::new(f));
        let e = Event {
            n: 1,
            seq: 1,
            t: 0,
            actor: "arena".into(),
            kind: "task.post".into(),
            data: json!({}),
            reason: None,
        };
        log.event(&e);
        assert!(log.flush().is_ok());
        assert!(!written.lock().unwrap().is_empty());
        let err = log.sync().unwrap_err();
        assert_eq!(err, "fsync /run/events.jsonl: injected: fsync failed (EIO)");
        // the error sticks
        assert_eq!(log.flush().unwrap_err(), err);
        feed.notify(false);
        assert_eq!(*feed.subscribe().borrow(), (1, false));
    }

    #[test]
    fn create_log_and_write_atomic_refuse_symlinks_and_old_records() {
        let d = std::env::temp_dir().join(format!("osw-log-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let p = d.join("inputs.jsonl");
        create_log(&p).unwrap();
        std::fs::write(&p, "{}\n").unwrap();
        let e = create_log(&p).unwrap_err();
        assert_eq!(e.source.kind(), io::ErrorKind::AlreadyExists);
        std::os::unix::fs::symlink(&p, d.join("link.jsonl")).unwrap();
        let e = create_log(&d.join("link.jsonl")).unwrap_err();
        assert_eq!((e.op, e.source.raw_os_error()), ("create", Some(libc::ELOOP)));
        write_atomic(&d.join("final.json"), b"{}\n").unwrap();
        assert_eq!(std::fs::read(d.join("final.json")).unwrap(), b"{}\n");
        assert!(!d.join("final.json.tmp").exists());
        std::fs::create_dir(d.join("blocked.json")).unwrap();
        let e = write_atomic(&d.join("blocked.json"), b"{}").unwrap_err();
        assert_eq!(e.op, "rename");
        assert!(!d.join("blocked.json.tmp").exists(), "the temporary is removed on failure");
        std::fs::remove_dir_all(&d).unwrap();
    }
}
