//! One run's world state record projected into `<run>/live/state/`, so the provider answers
//! `GET /v1/runs/{rid}/state?at={n}` (LIVE_API §3) without opening a producer record. The record is
//! the world server's `world/state.jsonl` (on a native host `public/world/state.jsonl`, the N3
//! projection beside `events.jsonl`); its line shape is owned by
//! `src/docs/reference/run-record.md`. The `world.state` event comes from the same lines through
//! the pipeline ([`crate::fold`]); this module only projects.
//!
//! **Layout.** `live/state/` (0700) exists once the record does. In it, 0600:
//!
//! - **`state.jsonl`**: every record line that parses and is in shape, in order, with its newline.
//!   A line is copied byte for byte unless the stream's scrub ([`crate::event::scrub_value`]) would
//!   change its `state`: then the scrubbed state is written and the line says `"scrubbed": true`
//!   (its `digest` stays the record's, so it no longer matches).
//! - **`snapshots.jsonl`**: one `{"n", "offset"}` line per snapshot that holds a state, `offset`
//!   being where its line starts in `state.jsonl`. A reader looks up the last snapshot at or before
//!   a move here, then reads `state.jsonl` forward from it. Written after the line it points to.
//! - **`.state.json`**: the tail's position and both files' lengths, so a restarted collector cuts
//!   anything written after its last save and continues; never served.
//!
//! **Tail.** As [`crate::calls`]: complete lines only, at most [`READ_BUDGET`] a poll while live,
//! the whole rest once sealed; a line over [`MAX_LINE`] or out of shape is skipped and counted.
//! Another file at the path, or one shorter than the offset, starts the projection over.

use std::{
    fs::{self, File, OpenOptions},
    io::{self, BufRead as _, BufReader, Read as _, Seek as _, SeekFrom, Write as _},
    os::unix::fs::{MetadataExt as _, OpenOptionsExt as _},
    path::Path,
};

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

pub use openswarm_json::merge_patch;

use crate::{
    collector,
    event::scrub_value,
    perf::open_regular,
    source::{Layout, Source},
};

/// The directory under `live/`.
pub const DIR: &str = "state";
/// The projected lines.
pub const LINES: &str = "state.jsonl";
/// The snapshot index.
pub const SNAPSHOTS: &str = "snapshots.jsonl";
const POS: &str = ".state.json";
/// The longest record line taken: a 256 KiB snapshot with room for escaping.
pub const MAX_LINE: usize = 1 << 20;
/// About how many bytes one poll reads while the run is live.
pub const READ_BUDGET: u64 = 8 << 20;

/// The tail's position and the outputs' lengths, saved in `.state.json`.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Pos {
    ino: Option<u64>,
    offset: u64,
    lines_len: u64,
    snapshots_len: u64,
    last_n: u64,
    /// Lines skipped: out of shape, or over [`MAX_LINE`].
    skipped: u64,
}

/// The projection of one run's world state record.
#[derive(Debug, Default)]
pub struct WorldState {
    pos: Pos,
    loaded: bool,
}

/// A record line as the projection checks it.
#[derive(Deserialize)]
struct Head {
    n: u64,
    kind: String,
    #[serde(default)]
    state: Option<Value>,
}

impl WorldState {
    /// One poll of the run `dir` into `<live>/state/`. `sealed`: the run's seal exists, so the
    /// record has its last line. Without `tail` (a run with live off, before its seal) nothing is
    /// read. Returns how many lines were projected.
    pub fn step(&mut self, dir: &Path, live: &Path, sealed: bool, tail: bool) -> io::Result<usize> {
        if !tail {
            return Ok(0);
        }
        let Some(path) = Source::State.path(dir, Layout::of(dir)) else { return Ok(0) };
        let f = match open_regular(&path) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(0),
            Err(e) => return Err(e),
        };
        let out = live.join(DIR);
        collector::private_dir(&out)?;
        if !self.loaded {
            self.loaded = true;
            if let Ok(b) = fs::read(out.join(POS)) &&
                let Ok(p) = serde_json::from_slice(&b)
            {
                self.pos = p;
            }
            // anything written after the last save is cut: it is projected again
            cut(&out.join(LINES), self.pos.lines_len)?;
            cut(&out.join(SNAPSHOTS), self.pos.snapshots_len)?;
        }
        let m = f.metadata()?;
        if self.pos.ino != Some(m.ino()) || m.len() < self.pos.offset {
            self.pos = Pos { ino: Some(m.ino()), ..Pos::default() };
            cut(&out.join(LINES), 0)?;
            cut(&out.join(SNAPSHOTS), 0)?;
        }
        if m.len() == self.pos.offset {
            return Ok(0);
        }
        let mut lines = append(&out.join(LINES))?;
        let mut index = append(&out.join(SNAPSHOTS))?;
        let mut n = 0;
        loop {
            let before = self.pos.offset;
            let mut r = f.try_clone()?;
            r.seek(SeekFrom::Start(before))?;
            n += self.read(r, m.len(), &mut lines, &mut index)?;
            if !sealed || self.pos.offset == before || self.pos.offset >= m.len() {
                break;
            }
        }
        lines.flush()?;
        index.flush()?;
        collector::replace(&out.join(POS), |w| {
            serde_json::to_writer(&mut *w, &self.pos).map_err(io::Error::from)
        })?;
        Ok(n)
    }

    /// Take the complete lines from the tail's offset up to `len`.
    fn read(
        &mut self,
        f: File,
        len: u64,
        lines: &mut impl io::Write,
        index: &mut impl io::Write,
    ) -> io::Result<usize> {
        let mut r = BufReader::with_capacity(1 << 20, f.take(len - self.pos.offset));
        let (mut buf, mut written, mut read) = (Vec::new(), 0, 0u64);
        while read < READ_BUDGET {
            buf.clear();
            let got = (&mut r).take(MAX_LINE as u64 + 1).read_until(b'\n', &mut buf)?;
            if got == 0 {
                break;
            }
            if buf.last() != Some(&b'\n') {
                if buf.len() <= MAX_LINE {
                    break; // torn: taken once its newline is there
                }
                let Some(skipped) = skip_line(&mut r)? else { break };
                self.pos.offset += got as u64 + skipped;
                read += got as u64 + skipped;
                self.pos.skipped += 1;
                continue;
            }
            self.pos.offset += got as u64;
            read += got as u64;
            if self.take(&buf, lines, index)? {
                written += 1;
            } else {
                self.pos.skipped += 1;
            }
        }
        Ok(written)
    }

    /// One complete line: projected when it is in shape. Whether it was.
    fn take(
        &mut self,
        line: &[u8],
        lines: &mut impl io::Write,
        index: &mut impl io::Write,
    ) -> io::Result<bool> {
        let line = line.trim_ascii();
        let Ok(Value::Object(mut v)) = openswarm_json::parse(line) else { return Ok(false) };
        let Ok(head) = serde_json::from_value::<Head>(Value::Object(v.clone())) else {
            return Ok(false);
        };
        let shape = matches!(head.kind.as_str(), "snapshot" | "diff") &&
            head.n >= self.pos.last_n &&
            matches!(head.state, None | Some(Value::Null | Value::Object(_)));
        if !shape {
            return Ok(false);
        }
        self.pos.last_n = head.n;
        let offset = self.pos.lines_len;
        let text = match v.get("state") {
            Some(s @ Value::Object(_)) => {
                let mut clean = s.clone();
                scrub_value(&mut clean);
                if clean == *s {
                    None
                } else {
                    v.insert("state".into(), clean);
                    v.insert("scrubbed".into(), true.into());
                    Some(serde_json::to_vec(&Value::Object(v)).map_err(io::Error::from)?)
                }
            }
            _ => None,
        };
        let text = text.as_deref().unwrap_or(line);
        lines.write_all(text)?;
        lines.write_all(b"\n")?;
        self.pos.lines_len += text.len() as u64 + 1;
        if head.kind == "snapshot" && matches!(head.state, Some(Value::Object(_))) {
            let entry = json!({"n": head.n, "offset": offset}).to_string() + "\n";
            index.write_all(entry.as_bytes())?;
            self.pos.snapshots_len += entry.len() as u64;
        }
        Ok(true)
    }
}

/// The state at a move, rebuilt from a snapshot and the diffs after it.
#[derive(Debug, Clone, PartialEq)]
pub struct Rebuilt {
    /// The move of the last line applied: the move the answer resolved to.
    pub n: u64,
    /// The game ms of the last line applied.
    pub g: i64,
    /// The world server's clock (unix ms) of the last line applied.
    pub t: i64,
    /// The snapshot it started from.
    pub base: u64,
    /// The diffs applied after it.
    pub diffs: u64,
    /// The state.
    pub state: Value,
    /// `sha256:<hex>` over the canonical JSON of [`Rebuilt::state`] as returned
    /// ([`openswarm_proto::state_digest`]).
    pub digest: String,
    /// A line applied was scrubbed (see the module docs).
    pub scrubbed: bool,
}

/// Why a state could not be rebuilt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Missing {
    /// No snapshot at or before the move.
    NotYet,
    /// A line between the snapshot and the move was skipped (`skipped`, the reason); the next
    /// snapshot after it is where the record starts again.
    Gap(String),
    /// More than `max` bytes would have to be read from the snapshot to the move.
    TooFar,
}

/// The offset of the last snapshot at or before `at` (the last snapshot when `at` is `None`), from
/// `snapshots.jsonl`'s bytes. A torn or malformed line is ignored.
pub fn snapshot_before(index: &[u8], at: Option<u64>) -> Option<(u64, u64)> {
    let mut best = None;
    for l in index.split(|b| *b == b'\n') {
        let Ok(v) = serde_json::from_slice::<Value>(l) else { continue };
        let (Some(n), Some(off)) = (v["n"].as_u64(), v["offset"].as_u64()) else { continue };
        if at.is_none_or(|a| n <= a) {
            best = Some((n, off));
        } else {
            break;
        }
    }
    best
}

/// Rebuild the state at move `at` (every line when `None`) by reading `state.jsonl` forward from a
/// snapshot's line (`r` positioned there), applying each diff up to the move, reading at most
/// `max` bytes.
pub fn rebuild(
    r: impl io::BufRead,
    at: Option<u64>,
    max: u64,
) -> io::Result<Result<Rebuilt, Missing>> {
    let mut r = r.take(max);
    let mut buf = Vec::new();
    let mut out: Option<Rebuilt> = None;
    loop {
        buf.clear();
        if r.read_until(b'\n', &mut buf)? == 0 {
            break;
        }
        if buf.last() != Some(&b'\n') {
            if r.limit() == 0 {
                return Ok(Err(Missing::TooFar));
            }
            break; // a torn last line: not projected yet
        }
        let Ok(Value::Object(v)) = serde_json::from_slice::<Value>(&buf) else { continue };
        let n = v.get("n").and_then(Value::as_u64).unwrap_or(0);
        if at.is_some_and(|a| n > a) {
            break;
        }
        let scrubbed = v.get("scrubbed") == Some(&Value::Bool(true));
        let snapshot = v.get("kind").and_then(Value::as_str) == Some("snapshot");
        let g = v.get("g").and_then(Value::as_i64).unwrap_or(0);
        let t = v.get("t").and_then(Value::as_i64).unwrap_or(0);
        match (v.get("state"), out.as_mut()) {
            (Some(Value::Object(s)), o) if snapshot => {
                let scrubbed = scrubbed || o.as_ref().is_some_and(|o| o.scrubbed);
                out = Some(Rebuilt {
                    n,
                    g,
                    t,
                    base: n,
                    diffs: 0,
                    state: Value::Object(s.clone()),
                    digest: String::new(),
                    scrubbed,
                });
            }
            (Some(d @ Value::Object(_)), Some(o)) => {
                merge_patch(&mut o.state, d);
                (o.n, o.g, o.t) = (n, g, t);
                o.diffs += 1;
                o.scrubbed |= scrubbed;
            }
            // a skipped snapshot: the diff at its move was written before it, so nothing is lost
            _ if snapshot => {}
            (_, None) => {}
            (_, Some(_)) => {
                let why = v.get("skipped").and_then(Value::as_str).unwrap_or("skipped");
                return Ok(Err(Missing::Gap(why.to_string())));
            }
        }
    }
    if let Some(o) = out.as_mut() {
        o.digest = openswarm_proto::state_digest(&o.state);
    }
    Ok(out.ok_or(Missing::NotYet))
}

/// Open `path` for appending (created 0600 or group-readable, never through a symlink).
fn append(path: &Path) -> io::Result<io::BufWriter<File>> {
    let f = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(collector::file_mode())
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    Ok(io::BufWriter::with_capacity(256 << 10, f))
}

/// Cut `path` to `len` bytes when it is longer (a file that does not exist is left so).
fn cut(path: &Path, len: u64) -> io::Result<()> {
    match OpenOptions::new().write(true).custom_flags(libc::O_NOFOLLOW).open(path) {
        Ok(f) if f.metadata()?.len() > len => f.set_len(len),
        Ok(_) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

/// Read past the rest of an over-long line: the bytes skipped, newline included, or `None` when
/// the data ends first.
fn skip_line(r: &mut impl io::BufRead) -> io::Result<Option<u64>> {
    let mut skipped = 0u64;
    loop {
        let chunk = r.fill_buf()?;
        if chunk.is_empty() {
            return Ok(None);
        }
        if let Some(i) = chunk.iter().position(|&b| b == b'\n') {
            r.consume(i + 1);
            return Ok(Some(skipped + i as u64 + 1));
        }
        let n = chunk.len();
        r.consume(n);
        skipped += n as u64;
    }
}

/// A state record line, for tests and tools: `{n, kind, t, g, state, digest}` (a snapshot adds
/// `point`). The digest is not computed here.
pub fn line(n: u64, snapshot: bool, state: Value) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("n".into(), n.into());
    m.insert("kind".into(), if snapshot { "snapshot" } else { "diff" }.into());
    m.insert("t".into(), (1_000 + n as i64).into());
    m.insert("g".into(), (n as i64).into());
    m.insert("state".into(), state);
    m.insert("digest".into(), format!("sha256:{}", "0".repeat(64)).into());
    if snapshot {
        m.insert("point".into(), if n == 0 { "open" } else { "move" }.into());
    }
    m
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Dir(std::path::PathBuf);

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn run(test: &str) -> Dir {
        let d = std::env::temp_dir()
            .join(format!("osw-collector-state-{test}-{}", std::process::id()))
            .join("run");
        let _ = fs::remove_dir_all(d.parent().unwrap());
        fs::create_dir_all(d.join("live")).unwrap();
        fs::create_dir_all(d.join("world")).unwrap();
        Dir(d)
    }

    fn text(lines: &[Map<String, Value>]) -> String {
        lines.iter().map(|l| Value::Object(l.clone()).to_string() + "\n").collect()
    }

    /// The board of a 3x3 game after each of its moves: (snapshot or diff, the line's state).
    fn game() -> Vec<Map<String, Value>> {
        vec![
            line(0, true, json!({"rows": {"0": "...", "1": "...", "2": "..."}, "turn": "x"})),
            line(1, false, json!({"rows": {"1": ".x."}, "turn": "o"})),
            line(2, false, json!({"rows": {"0": "o.."}, "turn": "x"})),
            line(3, true, json!({"rows": {"0": "o..", "1": ".x.", "2": "x.."}, "turn": "o"})),
            line(4, false, json!({"rows": {"2": "x.o"}, "turn": "x"})),
        ]
    }

    fn at(d: &Dir, n: Option<u64>) -> Result<Rebuilt, Missing> {
        let out = d.0.join("live").join(DIR);
        let index = fs::read(out.join(SNAPSHOTS)).unwrap();
        let Some((_, off)) = snapshot_before(&index, n) else { return Err(Missing::NotYet) };
        let mut f = File::open(out.join(LINES)).unwrap();
        f.seek(SeekFrom::Start(off)).unwrap();
        rebuild(BufReader::new(f), n, 1 << 20).unwrap()
    }

    #[test]
    fn every_move_rebuilds_from_the_snapshot_before_it() {
        let d = run("moves");
        let record = text(&game());
        fs::write(d.0.join("world/state.jsonl"), &record).unwrap();
        let mut s = WorldState::default();
        assert_eq!(s.step(&d.0, &d.0.join("live"), false, true).unwrap(), 5);
        assert_eq!(fs::read_to_string(d.0.join("live/state/state.jsonl")).unwrap(), record);
        let want = [
            (0, json!({"0": "...", "1": "...", "2": "..."}), "x"),
            (1, json!({"0": "...", "1": ".x.", "2": "..."}), "o"),
            (2, json!({"0": "o..", "1": ".x.", "2": "..."}), "x"),
            (3, json!({"0": "o..", "1": ".x.", "2": "x.."}), "o"),
            (4, json!({"0": "o..", "1": ".x.", "2": "x.o"}), "x"),
        ];
        for (n, rows, turn) in want {
            let r = at(&d, Some(n)).unwrap();
            assert_eq!((r.n, &r.state["rows"], r.state["turn"].as_str()), (n, &rows, Some(turn)));
            assert_eq!(
                r.digest,
                openswarm_proto::state_digest(&r.state),
                "over the state returned"
            );
            assert_eq!((r.g, r.t), (n as i64, 1_000 + n as i64), "from the last line applied");
        }
        assert_eq!(at(&d, Some(99)).unwrap().n, 4);
        assert_eq!(at(&d, None).unwrap().state["rows"]["2"], "x.o");
    }

    #[test]
    fn a_skipped_line_is_a_gap_until_the_next_snapshot_and_restarts_continue() {
        let d = run("gap");
        let mut lines = game();
        let mut skip = line(2, false, Value::Null);
        skip.insert("digest".into(), Value::Null);
        skip.insert("skipped".into(), "queue-full".into());
        lines[2] = skip;
        let (head, rest) = lines.split_at(2);
        fs::write(d.0.join("world/state.jsonl"), text(head)).unwrap();
        let mut s = WorldState::default();
        s.step(&d.0, &d.0.join("live"), false, true).unwrap();
        // a restarted projection continues from its saved position
        fs::write(d.0.join("world/state.jsonl"), text(head) + &text(rest)).unwrap();
        let mut again = WorldState::default();
        assert_eq!(again.step(&d.0, &d.0.join("live"), true, true).unwrap(), 3);
        assert_eq!(at(&d, Some(1)).unwrap().state["rows"]["1"], ".x.");
        assert_eq!(at(&d, Some(2)), Err(Missing::Gap("queue-full".into())));
        assert_eq!(at(&d, Some(3)).unwrap().state["rows"]["2"], "x..");
        assert_eq!(at(&d, Some(4)).unwrap().state["rows"]["2"], "x.o");
    }

    #[test]
    fn a_skipped_snapshot_after_its_diff_is_no_gap() {
        let d = run("skipped-snapshot");
        let mut lines = game();
        // move 3: its diff, then the snapshot the world server could not keep
        let mut skip = line(3, true, Value::Null);
        skip.insert("digest".into(), Value::Null);
        skip.insert("skipped".into(), "too-large".into());
        lines.splice(3..4, [line(3, false, json!({"rows": {"2": "x.."}, "turn": "o"})), skip]);
        fs::write(d.0.join("world/state.jsonl"), text(&lines)).unwrap();
        let mut s = WorldState::default();
        s.step(&d.0, &d.0.join("live"), false, true).unwrap();
        let r = at(&d, Some(3)).unwrap();
        assert_eq!((r.n, r.base, r.diffs, &r.state["rows"]["2"]), (3, 0, 3, &json!("x..")));
        assert_eq!((r.g, r.t), (3, 1_003), "from the diff, the last line applied");
        assert_eq!(at(&d, Some(4)).unwrap().state["rows"]["2"], "x.o");
    }

    #[test]
    fn out_of_shape_lines_are_skipped_and_a_state_the_scrub_changes_is_marked() {
        let d = run("shape");
        let mut lines = game();
        lines[0].insert("state".into(), json!({"note": "see /Users/someone/key.pem", "turn": "x"}));
        let text = text(&lines) + "{\"n\": 1, \"kind\": \"nonsense\"}\nnot json\n";
        fs::write(d.0.join("world/state.jsonl"), text).unwrap();
        let mut s = WorldState::default();
        assert_eq!(s.step(&d.0, &d.0.join("live"), true, true).unwrap(), 5);
        let r = at(&d, Some(0)).unwrap();
        assert!(r.scrubbed);
        assert!(!r.state["note"].as_str().unwrap().contains("/Users"), "{}", r.state);
        assert!(at(&d, Some(2)).unwrap().scrubbed, "rebuilt from a scrubbed snapshot");
    }

    #[test]
    fn no_record_no_directory() {
        let d = run("none");
        let mut s = WorldState::default();
        assert_eq!(s.step(&d.0, &d.0.join("live"), true, true).unwrap(), 0);
        assert!(!d.0.join("live").join(DIR).exists());
    }
}
