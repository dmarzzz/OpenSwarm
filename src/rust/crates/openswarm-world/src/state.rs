//! The world state record: `world/state.jsonl` in a development run directory, `state.jsonl` in
//! the native record directory (`public/world/`, beside the other N3 projections). The file and
//! its line shape are owned by `src/docs/reference/run-record.md`.
//!
//! A world that keeps a state record answers `state` (a snapshot, the whole state as a JSON
//! object) and may answer a diff with every accepted action (a merge patch, RFC 7396). The run
//! records state when the engine config carries a `state` object (`{every, maxBytes}`, written by
//! `openswarm run` from the spec's `[world] state` keys); without it nothing here exists and the
//! world server behaves as before. [`StateRecord`] decides on the engine's thread what to keep:
//!
//! - a snapshot after the open (`n` 0), after every [`Options::every`]-th accepted action, and at
//!   the close (before the Witness seals and `final.json` is written);
//! - after every accepted action, before any snapshot at the same move, the diff the world answered
//!   with it, when it answers one.
//!
//! The engine's thread only moves the answer into a bounded queue ([`QUEUE`] items); a writer
//! thread digests (sha256 of the canonical JSON), serializes and appends each line, so no state is
//! encoded on the sequencer's per-event path (the way the observer feed's checkpoints are kept off
//! it). A full queue never blocks: the line is dropped, a `skipped: "queue-full"` line takes its
//! place once there is room, and the next accepted action takes a snapshot so readers can start
//! again. A snapshot over [`Options::max_bytes`] or a diff over [`MAX_DIFF`] is recorded as
//! skipped, never written. A write failure is logged and ends the record; it never fails the run.

use std::{
    fs::File,
    io::{self, BufWriter, Write as _},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc::{self, Receiver, SyncSender, TryRecvError, TrySendError},
        Arc,
    },
    thread::JoinHandle,
};

use openswarm_engine::{py::json_size, Engine, State, StateAnswer};
use openswarm_proto::state_digest;
use openswarm_world_transport::MAX_DIFF;
use serde_json::{Map, Value};

/// The record's file name.
pub const FILE: &str = "state.jsonl";
/// The development run directory's subdirectory that holds [`FILE`].
pub const DEV_DIR: &str = "world";
/// Accepted actions between two snapshots, by default.
pub const DEFAULT_EVERY: u64 = 1024;
/// The largest snapshot kept, by default: 256 KiB of compact JSON.
pub const DEFAULT_MAX_BYTES: usize = 256 * 1024;
/// Lines waiting for the writer at most; past it a line is skipped rather than block the engine.
pub const QUEUE: usize = 256;

/// What the run asked for: the engine config's `state` object.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Options {
    /// A snapshot every this many accepted actions (1 to 1,000,000).
    pub every: u64,
    /// The largest snapshot kept, in bytes of compact JSON (1 KiB to 256 KiB).
    pub max_bytes: usize,
}

impl Options {
    /// The options a config asks for: `None` without a `state` object (the run records no world
    /// state). A missing or out-of-range key takes its default; the planner validates the spec,
    /// so this only guards a hand-written `world.json`.
    pub fn from_config(config: &Map<String, Value>) -> Option<Options> {
        let s = config.get("state")?.as_object()?;
        let every = s.get("every").and_then(Value::as_u64).filter(|e| (1..=1_000_000).contains(e));
        let max = s
            .get("maxBytes")
            .and_then(Value::as_u64)
            .filter(|m| (1024..=DEFAULT_MAX_BYTES as u64).contains(m));
        Some(Options {
            every: every.unwrap_or(DEFAULT_EVERY),
            max_bytes: max.map_or(DEFAULT_MAX_BYTES, |m| m as usize),
        })
    }
}

/// Where the line was taken.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Point {
    Open,
    Move,
    Close,
}

impl Point {
    fn as_str(self) -> &'static str {
        match self {
            Point::Open => "open",
            Point::Move => "move",
            Point::Close => "close",
        }
    }
}

/// One line for the writer.
struct Item {
    n: u64,
    snapshot: bool,
    point: Point,
    t: i64,
    g: i64,
    answer: StateAnswer,
}

/// The engine thread's side of the record. See the module docs.
pub struct StateRecord {
    opts: Options,
    tx: Option<SyncSender<Item>>,
    pending: Arc<AtomicUsize>,
    writer: Option<JoinHandle<()>>,
    /// The open snapshot was asked for (a world that answered none turns the record off).
    opened: bool,
    closed: bool,
    moves: u64,
    /// A line was dropped: the next accepted action takes a snapshot.
    rebase: bool,
    /// The first line dropped since the last one that went through: `(n, snapshot, t, g)`.
    dropped: Option<(u64, bool, i64, i64)>,
}

impl StateRecord {
    /// A record writing to `path` (created by the writer on its first line, so a world without a
    /// state record leaves no file).
    pub fn new(path: PathBuf, opts: Options) -> StateRecord {
        let (tx, rx) = mpsc::sync_channel(QUEUE);
        let pending = Arc::new(AtomicUsize::new(0));
        let p = pending.clone();
        let writer = std::thread::Builder::new()
            .name("world-state".into())
            .spawn(move || write_lines(&path, &rx, &p, opts))
            .map_err(|e| tracing::warn!("world state: no writer thread: {e}"))
            .ok();
        let tx = writer.as_ref().map(|_| tx);
        StateRecord {
            opts,
            tx,
            pending,
            writer,
            opened: false,
            closed: false,
            moves: 0,
            rebase: false,
            dropped: None,
        }
    }

    /// The path a run records its world state at: `<out>/world/state.jsonl` on development (where
    /// `record` is the run directory itself), `<record>/state.jsonl` on native.
    pub fn path(out: &Path, record: &Path) -> PathBuf {
        if record == out {
            out.join(DEV_DIR).join(FILE)
        } else {
            record.join(FILE)
        }
    }

    /// Right after the game opened, before anything else reaches the world (a timer due at the
    /// open fires later, as in the replay): the open snapshot, `n` 0. A world that answers none
    /// keeps no state record, and nothing more is asked of it. `t` is the server's clock now.
    pub fn after_open(&mut self, eng: &mut Engine, t: i64) {
        if self.tx.is_none() || self.opened || eng.opened().is_none() {
            return;
        }
        self.opened = true;
        let answer = eng.world_state(self.opts.max_bytes);
        if answer == StateAnswer::None {
            // the run asked for the record (the config's `state`) and the world keeps none: say
            // so, since nothing else does (no file is the same as a run that never asked)
            tracing::warn!(
                world = %eng.info().name,
                "world state: the config asks for a state record but the world answers no state \
                 (no state()); no state.jsonl is written"
            );
            self.finish();
            return;
        }
        self.offer(Item { n: 0, snapshot: true, point: Point::Open, t, g: eng.now(), answer });
    }

    /// Once the game has closed (an operator's close, the time limit, a world failure), before
    /// the final state is read and the Witness seals: the close snapshot, once. Cheap when nothing
    /// changed; the sequencer calls it on every turn.
    pub fn at_close(&mut self, eng: &mut Engine, t: i64) {
        if self.tx.is_none() || !self.opened || self.closed || eng.state() != State::Closed {
            return;
        }
        self.closed = true;
        self.moves = eng.moves();
        let answer = eng.world_state(self.opts.max_bytes);
        if answer != StateAnswer::None {
            let n = self.moves;
            self.offer(Item { n, snapshot: true, point: Point::Close, t, g: eng.now(), answer });
        }
    }

    /// After an action was applied: a snapshot or the world's diff when it was a move.
    pub fn after_act(&mut self, eng: &mut Engine, t: i64) {
        if self.tx.is_none() || !self.opened || self.closed {
            return;
        }
        let n = eng.moves();
        if n == self.moves {
            return;
        }
        self.moves = n;
        let diff = eng.take_diff();
        let room = self.pending.load(Ordering::Relaxed) < QUEUE / 2;
        // the diff first, on every move: a snapshot after it that is skipped (too large, or the
        // queue full) then loses nothing, and only a skipped diff leaves a move unknown
        if diff != StateAnswer::None {
            self.offer(Item {
                n,
                snapshot: false,
                point: Point::Move,
                t,
                g: eng.now(),
                answer: diff,
            });
        }
        if n.is_multiple_of(self.opts.every) || (self.rebase && room) {
            self.rebase = false;
            let answer = eng.world_state(self.opts.max_bytes);
            if answer != StateAnswer::None {
                self.offer(Item { n, snapshot: true, point: Point::Move, t, g: eng.now(), answer });
            }
        }
    }

    fn offer(&mut self, item: Item) {
        let Some(tx) = &self.tx else { return };
        if let Some((n, snapshot, t, g)) = self.dropped {
            let why = StateAnswer::Skipped { why: "queue-full".into(), bytes: None };
            let marker = Item { n, snapshot, point: Point::Move, t, g, answer: why };
            match tx.try_send(marker) {
                Ok(()) => {
                    self.pending.fetch_add(1, Ordering::Relaxed);
                    self.dropped = None;
                }
                Err(TrySendError::Full(_)) => {
                    self.rebase = true;
                    return;
                }
                Err(TrySendError::Disconnected(_)) => return self.off(),
            }
        }
        let (n, snapshot, t, g) = (item.n, item.snapshot, item.t, item.g);
        match tx.try_send(item) {
            Ok(()) => {
                self.pending.fetch_add(1, Ordering::Relaxed);
            }
            Err(TrySendError::Full(_)) => {
                self.dropped = Some((n, snapshot, t, g));
                self.rebase = true;
            }
            Err(TrySendError::Disconnected(_)) => self.off(),
        }
    }

    /// The writer is gone (it logged why): record nothing more.
    fn off(&mut self) {
        self.tx = None;
    }

    /// Write out what is queued and close the file (fsynced). Called before `final.json` is
    /// published, so a finished run's record is whole; idempotent.
    pub fn finish(&mut self) {
        self.tx = None;
        if let Some(w) = self.writer.take() &&
            w.join().is_err()
        {
            tracing::warn!("world state: the writer thread panicked");
        }
    }
}

impl Drop for StateRecord {
    fn drop(&mut self) {
        self.finish();
    }
}

/// The writer thread: one line per item, flushed whenever the queue runs dry, fsynced at the end.
fn write_lines(path: &Path, rx: &Receiver<Item>, pending: &AtomicUsize, opts: Options) {
    let mut out: Option<BufWriter<File>> = None;
    let mut line = Vec::with_capacity(4096);
    loop {
        let item = match rx.try_recv() {
            Ok(i) => i,
            Err(TryRecvError::Empty) => {
                if let Some(w) = out.as_mut() &&
                    let Err(e) = w.flush()
                {
                    return tracing::warn!("world state: {}: {e}", path.display());
                }
                match rx.recv() {
                    Ok(i) => i,
                    Err(_) => break,
                }
            }
            Err(TryRecvError::Disconnected) => break,
        };
        pending.fetch_sub(1, Ordering::Relaxed);
        if out.is_none() {
            match create(path) {
                Ok(f) => out = Some(BufWriter::with_capacity(64 << 10, f)),
                Err(e) => return tracing::warn!("world state: {}: {e}", path.display()),
            }
        }
        line.clear();
        encode(item, opts, &mut line);
        if let Some(w) = out.as_mut() &&
            let Err(e) = w.write_all(&line)
        {
            return tracing::warn!("world state: {}: {e}", path.display());
        }
    }
    if let Some(mut w) = out &&
        let Err(e) = w.flush().and_then(|()| w.get_ref().sync_all())
    {
        tracing::warn!("world state: {}: {e}", path.display());
    }
}

/// The file, as every record file is opened ([`crate::log::create_log`]: created if missing, never
/// through a symlink, refused if it already holds anything), its directory made on development.
fn create(path: &Path) -> io::Result<File> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    crate::log::create_log(path).map_err(|e| io::Error::other(e.to_string()))
}

/// One line: `{"n", "kind", "t", "g", "state", "digest"}`, with `point` on a snapshot, and
/// `skipped` (and `bytes` when known) instead of a state.
fn encode(item: Item, opts: Options, out: &mut Vec<u8>) {
    let kind = if item.snapshot { "snapshot" } else { "diff" };
    let cap = if item.snapshot { opts.max_bytes } else { MAX_DIFF };
    let answer = match item.answer {
        StateAnswer::Value(v) => match json_size(&v) {
            n if n > cap => StateAnswer::Skipped { why: "too-large".into(), bytes: Some(n as u64) },
            _ => StateAnswer::Value(v),
        },
        other => other,
    };
    let mut m = Map::new();
    m.insert("n".into(), item.n.into());
    m.insert("kind".into(), kind.into());
    m.insert("t".into(), item.t.into());
    m.insert("g".into(), item.g.into());
    match answer {
        StateAnswer::Value(v) => {
            let digest = digest(&v);
            m.insert("state".into(), v);
            m.insert("digest".into(), digest.into());
        }
        StateAnswer::Skipped { why, bytes } => {
            m.insert("state".into(), Value::Null);
            m.insert("digest".into(), Value::Null);
            m.insert("skipped".into(), why.into());
            if let Some(b) = bytes {
                m.insert("bytes".into(), b.into());
            }
        }
        StateAnswer::None => return,
    }
    if item.snapshot {
        m.insert("point".into(), item.point.as_str().into());
    }
    if serde_json::to_writer(&mut *out, &Value::Object(m)).is_ok() {
        out.push(b'\n');
    } else {
        out.clear();
    }
}

/// `sha256:<hex>` of the state's canonical JSON (sorted keys, no spaces, as Python's
/// `json.dumps(sort_keys=True, separators=(",", ":"))`), the digest the replay check compares.
pub fn digest(state: &Value) -> String {
    state_digest(state)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest as _, Sha256};

    #[test]
    fn options_come_from_the_config_with_defaults_and_bounds() {
        let none = Map::new();
        assert_eq!(Options::from_config(&none), None);
        let mut c = Map::new();
        c.insert("state".into(), serde_json::json!({}));
        assert_eq!(
            Options::from_config(&c),
            Some(Options { every: DEFAULT_EVERY, max_bytes: DEFAULT_MAX_BYTES })
        );
        c.insert("state".into(), serde_json::json!({"every": 3, "maxBytes": 2048}));
        assert_eq!(Options::from_config(&c), Some(Options { every: 3, max_bytes: 2048 }));
        c.insert("state".into(), serde_json::json!({"every": 0, "maxBytes": 1 << 30}));
        assert_eq!(
            Options::from_config(&c),
            Some(Options { every: DEFAULT_EVERY, max_bytes: DEFAULT_MAX_BYTES })
        );
    }

    #[test]
    fn a_line_carries_its_digest_or_why_it_was_skipped() {
        let opts = Options { every: 4, max_bytes: 1024 };
        let mut out = Vec::new();
        let state = serde_json::json!({"rows": {"0": "x.."}, "turn": "o"});
        let item =
            |snapshot, answer| Item { n: 3, snapshot, point: Point::Move, t: 10, g: 4, answer };
        encode(item(true, StateAnswer::Value(state.clone())), opts, &mut out);
        let v: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(v["kind"], "snapshot");
        assert_eq!(v["point"], "move");
        assert_eq!(v["state"], state);
        assert_eq!(
            v["digest"],
            "sha256:".to_string() +
                &hex::encode(Sha256::digest(br#"{"rows":{"0":"x.."},"turn":"o"}"#))
        );
        let keys: Vec<&String> = v.as_object().unwrap().keys().collect();
        assert_eq!(keys, ["n", "kind", "t", "g", "state", "digest", "point"]);

        out.clear();
        let big = serde_json::json!({"x": "y".repeat(2000)});
        encode(item(true, StateAnswer::Value(big)), opts, &mut out);
        let v: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!((v["state"].clone(), v["skipped"].clone()), (Value::Null, "too-large".into()));
        assert_eq!(v["bytes"], 2008);

        out.clear();
        encode(item(false, StateAnswer::Value(serde_json::json!({"turn": "x"}))), opts, &mut out);
        let v: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(v["kind"], "diff");
        assert!(v.get("point").is_none(), "only snapshots say where they were taken");
    }
}
