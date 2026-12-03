//! One run's built log as the provider sees it: `live/stream.jsonl` capped at the collector's
//! commit point, `live/cursor.json`.
//!
//! **The cursor cap.** The collector appends a batch to the stream, then replaces the cursor.
//! Bytes past the cursor's `streamBytes` are a batch whose cursor was never written; a collector
//! restart truncates them. The index therefore reads the cursor first and never looks past its
//! `streamBytes` or its `seq`, so an uncommitted line is never served.
//!
//! **Batch times.** Each cursor that commits new seqs says when its batch was appended
//! (`appendedAt`); the index keeps that time for the seqs it committed (the last
//! [`BATCHES_KEPT`] batches), so a delivery's lag is measured from the collector's append, never
//! from an event's `t`. Two batches committed between two refreshes share the later time.
//!
//! **Only the head of the cursor is read.** `seq`, `streamBytes`, `appendedAt` and `host`; its
//! `pipeline` (the collector's private state) is skipped unparsed into any value, and a change to
//! its contents, its mode or its held lines does not matter here.
//!
//! **Rebuilds.** Removing `live/` makes the collector rebuild the stream from the records: a new
//! stream file (another inode) or a cursor behind the index resets the index.
//!
//! **One file.** The index keeps the `stream.jsonl` it indexed open and serves every read from
//! it, so a path replaced after indexing (by a rebuild, or by anything else) can never put other
//! bytes under indexed offsets. A refresh that finds another file there resets the index.

use std::{
    collections::VecDeque,
    fs::File,
    io,
    os::unix::fs::{FileExt as _, MetadataExt as _},
    path::{Path, PathBuf},
};

use bytes::Bytes;
use openswarm_collector::{
    collector::{CURSOR, LIVE_DIR, STREAM},
    event::Event,
    reduce::Reducer,
};
use serde::Deserialize;
use serde_json::Value;

use crate::files::{self, Version};

/// The cursor's schema.
pub const CURSOR_SCHEMA: &str = "openswarm.collector-cursor/1";
/// The most bytes read from the stream in one step while indexing.
const READ_CHUNK: u64 = 4 << 20;
/// The committed batches whose append time is kept.
pub const BATCHES_KEPT: usize = 1_024;

/// What the provider reads of `cursor.json`.
#[derive(Debug, Deserialize)]
struct CursorHead {
    schema: String,
    seq: u64,
    #[serde(rename = "streamBytes")]
    stream_bytes: u64,
    #[serde(rename = "appendedAt", default)]
    appended_at: Option<i64>,
    host: Option<String>,
    /// The pipeline's state; only its `rid` is read here.
    #[serde(default)]
    pipeline: CursorPipeline,
}

/// The one field of the cursor's pipeline state the provider reads.
#[derive(Debug, Default, Deserialize)]
struct CursorPipeline {
    #[serde(default)]
    rid: Option<String>,
}

/// Why the log cannot be served.
#[derive(Debug, thiserror::Error)]
pub enum LogError {
    /// Reading a file failed.
    #[error("{0}")]
    Io(#[from] io::Error),
    /// The collector's files are inconsistent (another schema, a missing seq).
    #[error("{0}")]
    Corrupt(String),
}

/// The index of one run's committed stream.
#[derive(Debug)]
pub struct Log {
    runs: PathBuf,
    /// The run directory's name under `runs`.
    rid: String,
    cursor: Option<Version>,
    stream: Option<(u64, u64)>,
    file: Option<File>,
    host: String,
    /// The rid the collector put on every event, from its cursor; the directory's name until it
    /// says (and for a run collected before rids were minted).
    run_rid: Option<String>,
    /// `offsets[i]` is where seq `i + 1` starts; `offsets[head]` is the end of the last line.
    offsets: Vec<u64>,
    /// The committed byte count the cursor last said.
    committed: u64,
    /// The committed seq the cursor last said.
    committed_seq: u64,
    /// `(seqFrom, seqTo, appendedAt)` of the last committed batches, oldest first.
    batches: VecDeque<(u64, u64, i64)>,
}

impl Log {
    /// An empty index for `<runs>/<rid>/live/`.
    pub fn new(runs: &Path, rid: &str) -> Log {
        Log {
            runs: runs.to_path_buf(),
            rid: rid.to_string(),
            cursor: None,
            stream: None,
            file: None,
            host: "local".into(),
            run_rid: None,
            offsets: vec![0],
            committed: 0,
            committed_seq: 0,
            batches: VecDeque::new(),
        }
    }

    /// The last seq that is committed and indexed.
    pub fn head(&self) -> u64 {
        self.offsets.len() as u64 - 1
    }

    /// The host name the collector put on every event (`local` until a cursor says).
    pub fn host(&self) -> &str {
        &self.host
    }

    /// The run directory's name.
    pub fn rid(&self) -> &str {
        &self.rid
    }

    /// The rid on the stream's events: the collector's, else the directory's name.
    pub fn run_rid(&self) -> &str {
        self.run_rid.as_deref().unwrap_or(&self.rid)
    }

    fn reset(&mut self) {
        self.offsets = vec![0];
        self.stream = None;
        self.file = None;
        self.committed = 0;
        self.committed_seq = 0;
        self.batches.clear();
    }

    fn open_stream(&self) -> io::Result<File> {
        files::open_under(&self.runs, &[&self.rid, LIVE_DIR, STREAM])
    }

    /// Re-read the cursor when it changed and index every committed line not yet indexed.
    /// Returns the head. A missing cursor is an empty log.
    pub fn refresh(&mut self) -> Result<u64, LogError> {
        let rel = [self.rid.as_str(), LIVE_DIR, CURSOR];
        let ver = files::stat_version(&self.runs, &rel)?;
        if ver.is_none() {
            self.reset();
            self.cursor = None;
            return Ok(0);
        }
        if ver != self.cursor {
            let Some((c, v)) = files::read_json::<CursorHead>(&self.runs, &rel)? else {
                self.reset();
                self.cursor = None;
                return Ok(0);
            };
            if c.schema != CURSOR_SCHEMA {
                return Err(LogError::Corrupt(format!("{CURSOR} is not {CURSOR_SCHEMA}")));
            }
            if c.seq < self.head() || c.stream_bytes < self.committed {
                self.reset();
            }
            if c.seq > self.committed_seq &&
                let Some(at) = c.appended_at
            {
                if self.batches.len() == BATCHES_KEPT {
                    self.batches.pop_front();
                }
                self.batches.push_back((self.committed_seq + 1, c.seq, at));
            }
            self.committed = c.stream_bytes;
            self.committed_seq = c.seq;
            if let Some(h) = c.host {
                self.host = h;
            }
            if c.pipeline.rid.is_some() {
                self.run_rid = c.pipeline.rid;
            }
            self.cursor = Some(v);
        }
        if self.head() < self.committed_seq {
            self.index()?;
        }
        Ok(self.head())
    }

    fn index(&mut self) -> Result<(), LogError> {
        let f = match self.open_stream() {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                self.reset();
                return Ok(());
            }
            Err(e) => return Err(e.into()),
        };
        let m = f.metadata()?;
        let id = (m.dev(), m.ino());
        if self.stream.is_some_and(|s| s != id) {
            let (seq, bytes) = (self.committed_seq, self.committed);
            self.reset();
            (self.committed_seq, self.committed) = (seq, bytes);
        }
        if self.stream.is_none() {
            self.stream = Some(id);
            self.file = Some(f);
        }
        let Some(f) = &self.file else { return Ok(()) };
        // never past the commit point, nor past what the file holds
        let end = self.committed.min(m.len());
        let mut at = *self.offsets.last().unwrap_or(&0);
        while at < end && self.head() < self.committed_seq {
            let n = (end - at).min(READ_CHUNK);
            let mut buf = vec![0; n as usize];
            f.read_exact_at(&mut buf, at)?;
            let mut start = 0;
            let mut progressed = false;
            while let Some(nl) = buf[start..].iter().position(|&b| b == b'\n') {
                let line = &buf[start..start + nl];
                let want = self.head() + 1;
                if seq_of(line) != Some(want) {
                    return Err(LogError::Corrupt(format!(
                        "{STREAM}: the line at byte {} is not seq {want}",
                        at + start as u64
                    )));
                }
                start += nl + 1;
                self.offsets.push(at + start as u64);
                progressed = true;
                if self.head() == self.committed_seq {
                    break;
                }
            }
            if !progressed {
                if n == READ_CHUNK {
                    return Err(LogError::Corrupt(format!(
                        "{STREAM}: the line at byte {at} is longer than {READ_CHUNK} bytes"
                    )));
                }
                if end == self.committed {
                    return Err(LogError::Corrupt(format!(
                        "{STREAM}: the commit point cuts the line at byte {at}"
                    )));
                }
                // the file is still shorter than its commit point: wait for it
                break;
            }
            at += start as u64;
        }
        Ok(())
    }

    /// The byte span of seqs `from..=to`, clamped to the head; `None` when empty.
    fn span(&self, from: u64, to: u64) -> Option<(u64, u64)> {
        let to = to.min(self.head());
        (from > 0 && from <= to)
            .then(|| (self.offsets[from as usize - 1], self.offsets[to as usize]))
    }

    /// The size in bytes of seqs `from..=to`, clamped to the head.
    pub fn len_of(&self, from: u64, to: u64) -> u64 {
        self.span(from, to).map_or(0, |(a, b)| b - a)
    }

    /// Read seqs `from..=to` (clamped to the head) into `buf`, which must be
    /// [`Log::len_of`] bytes long.
    pub fn read_into(&self, from: u64, to: u64, buf: &mut [u8]) -> io::Result<()> {
        let Some((a, b)) = self.span(from, to) else { return Ok(()) };
        if buf.len() as u64 != b - a {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "buffer length"));
        }
        let f = self.file.as_ref().ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
        f.read_exact_at(buf, a)
    }

    /// When the batch that committed `seq` was appended (unix ms), while it is kept.
    pub fn appended_at(&self, seq: u64) -> Option<i64> {
        let i = self.batches.partition_point(|b| b.1 < seq);
        self.batches.get(i).filter(|b| b.0 <= seq).map(|b| b.2)
    }

    /// The raw lines of seqs `from..=to` (each ending in `\n`), clamped to the head.
    pub fn read(&self, from: u64, to: u64) -> io::Result<Bytes> {
        let mut buf = vec![0; self.len_of(from, to) as usize];
        self.read_into(from, to, &mut buf)?;
        Ok(buf.into())
    }

    /// The events of seqs `from..=to`, parsed.
    pub fn events(&self, from: u64, to: u64) -> Result<Vec<Event>, LogError> {
        let raw = self.read(from, to)?;
        raw.split(|&b| b == b'\n')
            .filter(|l| !l.is_empty())
            .map(|l| {
                serde_json::from_slice::<Value>(l)
                    .ok()
                    .and_then(|v| Event::from_json(&v))
                    .ok_or_else(|| LogError::Corrupt(format!("{STREAM}: a line is not an event")))
            })
            .collect()
    }

    /// The snapshot (SPEC §5.4) reduced from seqs 1 to `head`, with the collector's reducer.
    pub fn snapshot_at(&self, head: u64) -> Result<Value, LogError> {
        let mut r = Reducer::new(self.run_rid(), &self.host);
        const STEP: u64 = 4_096;
        let mut from = 1;
        while from <= head {
            let to = (from + STEP - 1).min(head);
            for e in self.events(from, to)? {
                r.apply(&e);
            }
            from = to + 1;
        }
        Ok(r.snapshot().to_json())
    }
}

/// The `seq` a stream line starts with: the collector writes `{"seq":N,` first.
pub fn seq_of(line: &[u8]) -> Option<u64> {
    let rest = line.strip_prefix(b"{\"seq\":")?;
    let n = rest.iter().take_while(|b| b.is_ascii_digit()).count();
    if n == 0 || rest.get(n) != Some(&b',') {
        return None;
    }
    std::str::from_utf8(&rest[..n]).ok()?.parse().ok()
}

/// The `kind` of a stream line: `,"kind":"…"` right after the seq, else parsed.
pub fn kind_of(line: &[u8]) -> Option<String> {
    let i = line.iter().position(|&b| b == b',')?;
    if let Some(rest) = line[i..].strip_prefix(b",\"kind\":\"") &&
        let Some(end) = rest.iter().position(|&b| b == b'"' || b == b'\\') &&
        rest[end] == b'"'
    {
        return std::str::from_utf8(&rest[..end]).ok().map(String::from);
    }
    let v: Value = serde_json::from_slice(line).ok()?;
    v["kind"].as_str().map(String::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_heads() {
        assert_eq!(seq_of(br#"{"seq":12,"kind":"probe"}"#), Some(12));
        assert_eq!(seq_of(br#"{"kind":"probe","seq":12}"#), None);
        assert_eq!(seq_of(br#"{"seq":12}"#), None);
        assert_eq!(kind_of(br#"{"seq":1,"kind":"run.plan","t":3}"#).as_deref(), Some("run.plan"));
        assert_eq!(kind_of(br#"{"seq":1,"t":3,"kind":"x"}"#).as_deref(), Some("x"));
    }
}
