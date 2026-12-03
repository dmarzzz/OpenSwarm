//! The run's record files and how they are followed: a polling tail per JSONL file that hands out
//! only complete lines, and a reader for the small JSON documents.
//!
//! Every file the collector opens is named here; it opens nothing else in the run directory and
//! never writes to any of them. Files are opened read-only with `O_NOFOLLOW`, so a symlink planted
//! in place of a record is refused rather than followed.
//!
//! Two layouts ([`Layout`]). On a development run the records sit at the run directory's root. On
//! a native host every service's record is private to its own user and the collector reads only
//! the approved projections under `public/` (LIVE_API N1 to N5, `run-record.md`): the lifecycle
//! helper's `public/lifecycle.jsonl`, the controller's `public/plan.json` and `public/seal.json`,
//! the world's `public/world/{events,stats}.jsonl` and `final.json`, the Witness's
//! `public/world/actions.jsonl`, the gateway's `public/calls.jsonl` (and, read by
//! [`crate::calls`], its `public/bodies.jsonl`) and the edge's `public/access.jsonl`. A record the
//! native layout has no projection for ([`Source::path`] `None`) is never looked for.

use std::{
    fs::{File, OpenOptions},
    io::{self, Read as _, Seek as _, SeekFrom},
    os::unix::fs::OpenOptionsExt as _,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// One line longer than this is dropped (counted, never emitted): no record line comes near it.
pub const MAX_LINE: usize = 1 << 20;
/// At most this many bytes are read from one file per poll, so one hot file cannot starve the
/// others or grow memory without bound.
pub const READ_CHUNK: usize = 4 << 20;

/// Where a run's records are: at the run directory's root (development), or as approved
/// projections under `public/` (a native host). Decided once from the directory ([`Layout::of`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Layout {
    /// The development run directory.
    #[default]
    Dev,
    /// A native host's `public/` directory.
    Native,
}

impl Layout {
    /// Native when the run has a `public/` directory (registration creates it before any service
    /// starts), else development.
    pub fn of(run: &Path) -> Layout {
        if run.join(PUBLIC).is_dir() {
            Layout::Native
        } else {
            Layout::Dev
        }
    }

    /// The wire name.
    pub fn as_str(self) -> &'static str {
        match self {
            Layout::Dev => "dev",
            Layout::Native => "native",
        }
    }
}

/// The native projections directory.
pub const PUBLIC: &str = "public";

/// A JSONL record file. The order of the variants is the fixed tie-break between files whose
/// lines carry the same source time (SPEC §4, as ruled): plan, lifecycle, services, timings,
/// facts, inputs, events, stats, access, spend, calls. The host probes of `probes.jsonl`, not in
/// that list, come after the facts.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Source {
    /// `public/lifecycle.jsonl` (N1, native only): one line per root receipt, with the helper's
    /// wall clock, the participant and the fact without guest text.
    Lifecycle,
    /// `services.jsonl` (P3): host service transitions.
    Services,
    /// `timings.jsonl`: host and guest phase durations; `atMs` only after P2.
    Timings,
    /// `facts.jsonl`: guest facts relayed by the host, each stamped `atMs` on arrival.
    Facts,
    /// `probes.jsonl`: every probe; only its host probes are read (the guest ones are in facts).
    Probes,
    /// `inputs.jsonl`: the sequencer's input log.
    Inputs,
    /// `events.jsonl`: the world's event log, `t` in game ms.
    Events,
    /// `world/state.jsonl` (native `public/world/state.jsonl`): the world state record, snapshots
    /// and diffs keyed by move, `t` the server's clock. Only a run that records world state has
    /// it.
    State,
    /// `stats.jsonl`: the world server's 0.5 Hz stats.
    Stats,
    /// `access.jsonl`: one line per edge request.
    Access,
    /// `spend.jsonl`: one line per settled or refused model call.
    Spend,
    /// `calls.jsonl` (P5): one `dispatched` line per admitted model call.
    Calls,
    /// `final.json`: the world's final state, one document.
    Final,
    /// `replay.json` appearing: the host replay has run (`run.phase replay`).
    Replay,
    /// `manifest.json` with `replay.json`: the seal, one document, always last.
    Manifest,
}

impl Source {
    /// Every JSONL source, in tie-break order.
    pub const JSONL: [Source; 12] = [
        Source::Lifecycle,
        Source::Services,
        Source::Timings,
        Source::Facts,
        Source::Probes,
        Source::Inputs,
        Source::Events,
        Source::State,
        Source::Stats,
        Source::Access,
        Source::Spend,
        Source::Calls,
    ];

    /// The file name in the development run directory (the base name, for the native layout).
    pub fn file(self) -> &'static str {
        match self {
            Source::Lifecycle => "lifecycle.jsonl",
            Source::Services => "services.jsonl",
            Source::Facts => "facts.jsonl",
            Source::Timings => "timings.jsonl",
            Source::Probes => "probes.jsonl",
            Source::Inputs => "inputs.jsonl",
            Source::Events => "events.jsonl",
            Source::State => "state.jsonl",
            Source::Calls => "calls.jsonl",
            Source::Spend => "spend.jsonl",
            Source::Access => "access.jsonl",
            Source::Stats => "stats.jsonl",
            Source::Final => FINAL,
            Source::Replay => REPLAY,
            Source::Manifest => MANIFEST,
        }
    }

    /// Where this source is read in `run` under `layout`; `None` when the layout has no such
    /// record (development runs have no `lifecycle.jsonl`; a native `public/` has no services,
    /// timings, facts, probes or spend file: the lifecycle lines and `calls.jsonl` carry them).
    pub fn path(self, run: &Path, layout: Layout) -> Option<PathBuf> {
        match layout {
            Layout::Dev => match self {
                Source::Lifecycle => None,
                Source::State => Some(run.join("world").join(self.file())),
                _ => Some(run.join(self.file())),
            },
            Layout::Native => {
                let public = run.join(PUBLIC);
                let rel = match self {
                    Source::Lifecycle => "lifecycle.jsonl",
                    Source::Inputs => "world/actions.jsonl",
                    Source::Events => "world/events.jsonl",
                    Source::State => "world/state.jsonl",
                    Source::Stats => "world/stats.jsonl",
                    Source::Final => "world/final.json",
                    Source::Calls => "calls.jsonl",
                    Source::Access => "access.jsonl",
                    // the seal document is the native run's replay verdict and manifest in one
                    Source::Replay | Source::Manifest => SEAL,
                    Source::Services |
                    Source::Timings |
                    Source::Facts |
                    Source::Probes |
                    Source::Spend => return None,
                };
                Some(public.join(rel))
            }
        }
    }

    /// The sources a layout expects, for the coverage document: every source with a path except
    /// the world state record, which only a run that records world state has (the coverage lists
    /// it when it is present).
    pub fn expected(layout: Layout) -> Vec<Source> {
        let all = [
            Source::Lifecycle,
            Source::Services,
            Source::Timings,
            Source::Facts,
            Source::Probes,
            Source::Inputs,
            Source::Events,
            Source::Stats,
            Source::Access,
            Source::Spend,
            Source::Calls,
            Source::Final,
            Source::Replay,
            Source::Manifest,
        ];
        all.into_iter().filter(|s| s.path(Path::new("."), layout).is_some()).collect()
    }

    /// The wire name of the source, for the coverage document.
    pub fn as_str(self) -> &'static str {
        match self {
            Source::Lifecycle => "lifecycle",
            Source::Services => "services",
            Source::Timings => "timings",
            Source::Facts => "facts",
            Source::Probes => "probes",
            Source::Inputs => "inputs",
            Source::Events => "events",
            Source::State => "state",
            Source::Stats => "stats",
            Source::Access => "access",
            Source::Spend => "spend",
            Source::Calls => "calls",
            Source::Final => "final",
            Source::Replay => "replay",
            Source::Manifest => "manifest",
        }
    }
}

/// The plan's path under a layout.
pub fn plan_path(run: &Path, layout: Layout) -> PathBuf {
    match layout {
        Layout::Dev => run.join(PLAN),
        Layout::Native => run.join(PUBLIC).join(PLAN),
    }
}

/// `plan.json` (P1).
pub const PLAN: &str = "plan.json";
/// `config.json`: the world config the orchestrator resolved.
pub const CONFIG: &str = "config.json";
/// `gateway.json`: read for mode, models and caps only; its `key_file` is never copied.
pub const GATEWAY: &str = "gateway.json";
/// `spec.toml`: the swarm spec as written.
pub const SPEC: &str = "spec.toml";
/// `final.json`.
pub const FINAL: &str = "final.json";
/// `replay.json`: the host replay's verdict.
pub const REPLAY: &str = "replay.json";
/// `manifest.json`: written last, at seal.
pub const MANIFEST: &str = "manifest.json";
/// `public/seal.json` (N2, native): the controller's end document, `openswarm.seal/1`.
pub const SEAL: &str = "seal.json";
/// `public/seal.json`'s schema.
pub const SEAL_SCHEMA: &str = "openswarm.seal/1";

/// Open a record read-only, refusing a symlink.
pub fn open_record(path: &Path) -> io::Result<File> {
    OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW).open(path)
}

/// A whole small document, or `None` while it is absent. A document that does not parse yet (being
/// written) is also `None`; the next poll reads it again. Bounded at [`MAX_LINE`].
pub fn read_doc(path: &Path) -> Option<Vec<u8>> {
    let f = open_record(path).ok()?;
    let mut buf = Vec::new();
    f.take(MAX_LINE as u64 + 1).read_to_end(&mut buf).ok()?;
    (buf.len() <= MAX_LINE).then_some(buf)
}

/// The seal as one value, `{manifest, replay, strict}`, or `None` while the manifest is absent or
/// unparsable. `strict` says the manifest also passed the strict parser (no duplicate keys,
/// bounded depth): only then is its file table trusted for the run digest.
///
/// On the native layout the one document is `public/seal.json`: its `outcome`, `wallMs`, `rid` and
/// `files` stand as the manifest (with `endedAtMs` its `atMs`), its `verdict` as the replay. Its
/// `files` is the controller's table of every other `public/` file ([`seal_files`]), so the run
/// digest is computed from it by the development rule; `strict` is true only when the seal has
/// such a table and passed the strict parser. A seal without one (written before the table
/// existed) keeps `strict` false and the run digest null.
pub fn read_seal(run: &Path, layout: Layout) -> Option<Value> {
    match layout {
        Layout::Dev => {
            let raw = read_doc(&run.join(MANIFEST))?;
            let manifest: Value = serde_json::from_slice(&raw).ok()?;
            let strict = openswarm_json::parse(&raw).is_ok();
            let replay = read_json(&run.join(REPLAY)).unwrap_or(Value::Null);
            Some(serde_json::json!({"manifest": manifest, "replay": replay, "strict": strict}))
        }
        Layout::Native => {
            let raw = read_doc(&Source::Manifest.path(run, layout)?)?;
            let seal: Value = serde_json::from_slice(&raw).ok()?;
            if seal["schema"] != SEAL_SCHEMA || !seal["atMs"].is_i64() {
                return None;
            }
            let mut manifest = serde_json::json!({
                "outcome": seal["outcome"],
                "wallMs": seal["wallMs"],
                "endedAtMs": seal["atMs"],
                "rid": seal["rid"],
                "verdict": seal["verdict"],
            });
            let has_table = seal["files"].is_object();
            if has_table {
                manifest["files"] = seal["files"].clone();
            }
            let strict = has_table && openswarm_json::parse(&raw).is_ok();
            let replay = serde_json::json!({"match": seal["verdict"]["match"]});
            Some(serde_json::json!({"manifest": manifest, "replay": replay, "strict": strict}))
        }
    }
}

/// At most this many files enter a native seal's file table ([`seal_files`]); registration fixes
/// about ten, so more means something other than the producers wrote into `public/`.
pub const MAX_SEAL_FILES: usize = 256;

/// The native seal's file table (#8 A8): `{"public/<name>": "sha256:<hex>"}` over every regular
/// file of `public/` and of its subdirectories one level down (`public/world/`), except
/// `public/seal.json` itself and names starting with `.`. Names are relative to the run directory,
/// so they equal the bundle's `record/<name>` members. A symlink or other non-regular entry is
/// left out, as the bundle leaves it out.
///
/// The controller computes it at the seal, after every producer stopped, and writes it into
/// `public/seal.json` as `files`; the collector then derives the run digest from that one
/// document with [`crate::normalize::files_digest`], the development rule, so a collector on the
/// host and one reading a copy of `public/` elsewhere agree. Each file is hashed in 64 KiB chunks
/// through `O_NOFOLLOW`, so memory stays bounded whatever the file sizes.
///
/// The caller must run it only after the producers stopped: a file still growing makes the table
/// name bytes no copy will hold.
///
/// # Errors
///
/// A directory or file that cannot be read, a name that is not UTF-8, or more than
/// [`MAX_SEAL_FILES`] files. The caller then writes no table (a null digest, never a wrong one).
pub fn seal_files(public: &Path) -> io::Result<serde_json::Map<String, Value>> {
    use sha2::{Digest as _, Sha256};
    let mut found = Vec::new();
    let mut dirs = vec![(public.to_path_buf(), PUBLIC.to_string(), 0u8)];
    while let Some((dir, prefix, depth)) = dirs.pop() {
        for entry in std::fs::read_dir(&dir)? {
            let entry = entry?;
            let name = entry.file_name().into_string().map_err(|n| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("a name that is not UTF-8: {n:?}"),
                )
            })?;
            if name.starts_with('.') {
                continue;
            }
            let rel = format!("{prefix}/{name}");
            // `file_type` does not follow a symlink
            let ty = entry.file_type()?;
            if ty.is_dir() && depth == 0 {
                dirs.push((entry.path(), rel, depth + 1));
            } else if ty.is_file() && !(depth == 0 && name == SEAL) {
                found.push((rel, entry.path()));
            }
            if found.len() > MAX_SEAL_FILES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("more than {MAX_SEAL_FILES} files under {PUBLIC}/"),
                ));
            }
        }
    }
    found.sort();
    let mut table = serde_json::Map::new();
    let mut buf = vec![0u8; 64 << 10];
    for (rel, path) in found {
        // non-blocking, so a FIFO swapped in after the listing cannot stall the seal; it is then
        // refused as not a regular file
        let mut f = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&path)?;
        if !f.metadata()?.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{rel} is not a regular file"),
            ));
        }
        let mut h = Sha256::new();
        loop {
            let n = f.read(&mut buf)?;
            if n == 0 {
                break;
            }
            h.update(&buf[..n]);
        }
        table.insert(rel, format!("sha256:{}", hex::encode(h.finalize())).into());
    }
    Ok(table)
}

/// The first complete line of a JSONL record, parsed; `None` while there is none.
pub fn first_line(path: &Path) -> Option<Value> {
    let f = open_record(path).ok()?;
    let mut buf = Vec::new();
    f.take(MAX_LINE as u64 + 1).read_to_end(&mut buf).ok()?;
    let nl = buf.iter().position(|&b| b == b'\n')?;
    serde_json::from_slice(&buf[..nl]).ok()
}

/// A JSON document, or `None` while absent or unparsable.
pub fn read_json(path: &Path) -> Option<Value> {
    serde_json::from_slice(&read_doc(path)?).ok()
}

/// Re-read the line at byte `off`, `len` bytes long, of a record: how held lines come back after a
/// restart without their text ever being written into the collector's own files.
pub fn read_at(path: &Path, off: u64, len: usize) -> io::Result<Vec<u8>> {
    if len > MAX_LINE {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "a held line over the line cap"));
    }
    let mut f = open_record(path)?;
    f.seek(SeekFrom::Start(off))?;
    let mut buf = vec![0; len];
    f.read_exact(&mut buf)?;
    Ok(buf)
}

/// One complete line from a tail: its 0-based index in its file and its bytes, without the
/// newline.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RawLine {
    /// 0-based line number in the file.
    pub idx: u64,
    /// The byte offset of its first byte in the file.
    pub off: u64,
    /// The line, without its newline.
    pub bytes: Vec<u8>,
}

/// A polling tail of one append-only file. `offset` is always at a line boundary: the bytes of a
/// torn last line stay in `partial` until its newline arrives. A restart resumes at `offset` and
/// `next_idx`, so no line is read twice or skipped.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Tail {
    /// Bytes consumed up to the end of the last complete line.
    pub offset: u64,
    /// The index the next complete line gets.
    pub next_idx: u64,
    /// Lines dropped for exceeding [`MAX_LINE`].
    pub oversized: u64,
    #[serde(skip)]
    partial: Vec<u8>,
    #[serde(skip)]
    skipping: bool,
    #[serde(skip)]
    file: Option<File>,
    /// Bytes the last poll read.
    #[serde(skip)]
    pub last_read: usize,
}

impl Tail {
    /// Read whatever complete lines have been appended since the last poll. A missing file is not
    /// an error (it may not exist yet). With `at_end`, a final line without its newline is taken
    /// as complete once the read reached the end of the file: the producer has finished. A poll
    /// reads at most [`READ_CHUNK`] bytes; [`Tail::last_read`] says how many it read.
    pub fn poll(&mut self, path: &Path, at_end: bool) -> io::Result<Vec<RawLine>> {
        if self.file.is_none() {
            match open_record(path) {
                Ok(mut f) => {
                    f.seek(SeekFrom::Start(self.offset))?;
                    self.file = Some(f);
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
                Err(e) => return Err(e),
            }
        }
        let Some(f) = self.file.as_mut() else { return Ok(Vec::new()) };
        let mut chunk = Vec::new();
        f.by_ref().take(READ_CHUNK as u64).read_to_end(&mut chunk)?;
        self.last_read = chunk.len();
        let mut out = Vec::new();
        let mut rest = chunk.as_slice();
        while let Some(nl) = rest.iter().position(|&b| b == b'\n') {
            let (head, tail) = rest.split_at(nl);
            self.take_line(head, &mut out);
            rest = &tail[1..];
        }
        self.push_partial(rest);
        if at_end && chunk.len() < READ_CHUNK && !self.partial.is_empty() {
            let last = std::mem::take(&mut self.partial);
            self.take_line_unterminated(&last, &mut out);
        }
        Ok(out)
    }

    fn push_partial(&mut self, bytes: &[u8]) {
        if self.skipping {
            self.offset += bytes.len() as u64;
            return;
        }
        self.partial.extend_from_slice(bytes);
        if self.partial.len() > MAX_LINE {
            self.offset += self.partial.len() as u64;
            self.partial.clear();
            self.skipping = true;
        }
    }

    fn take_line(&mut self, head: &[u8], out: &mut Vec<RawLine>) {
        if self.skipping {
            self.skipping = false;
            self.offset += head.len() as u64 + 1;
            self.oversized += 1;
            self.next_idx += 1;
            return;
        }
        let mut line = std::mem::take(&mut self.partial);
        line.extend_from_slice(head);
        let off = self.offset;
        self.offset += line.len() as u64 + 1;
        self.emit(line, off, out);
    }

    fn take_line_unterminated(&mut self, line: &[u8], out: &mut Vec<RawLine>) {
        let off = self.offset;
        self.offset += line.len() as u64;
        self.emit(line.to_vec(), off, out);
    }

    fn emit(&mut self, line: Vec<u8>, off: u64, out: &mut Vec<RawLine>) {
        let idx = self.next_idx;
        self.next_idx += 1;
        if line.len() > MAX_LINE {
            self.oversized += 1;
        } else if !line.iter().all(u8::is_ascii_whitespace) {
            out.push(RawLine { idx, off, bytes: line });
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;

    use super::*;

    fn dir(name: &str) -> std::path::PathBuf {
        let d =
            std::env::temp_dir().join(format!("osw-collector-src-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn a_torn_line_waits_for_its_newline() {
        let d = dir("torn");
        let p = d.join("x.jsonl");
        let mut t = Tail::default();
        assert!(t.poll(&p, false).unwrap().is_empty(), "absent is empty, not an error");
        let mut f = File::create(&p).unwrap();
        f.write_all(b"{\"a\":1}\n{\"a\":").unwrap();
        let got = t.poll(&p, false).unwrap();
        assert_eq!(got, [RawLine { idx: 0, off: 0, bytes: b"{\"a\":1}".to_vec() }]);
        assert_eq!(t.offset, 8);
        assert!(t.poll(&p, false).unwrap().is_empty());
        f.write_all(b"2}\n").unwrap();
        let got = t.poll(&p, false).unwrap();
        assert_eq!(got, [RawLine { idx: 1, off: 8, bytes: b"{\"a\":2}".to_vec() }]);
        assert_eq!(t.offset, 16);
        // a restart resumes at the line boundary
        let mut r = Tail { offset: 8, next_idx: 1, ..Tail::default() };
        assert_eq!(r.poll(&p, false).unwrap()[0].idx, 1);
        // at the end an unterminated last line is complete
        f.write_all(b"{\"a\":3}").unwrap();
        assert!(t.poll(&p, false).unwrap().is_empty());
        assert_eq!(t.poll(&p, true).unwrap()[0].bytes, b"{\"a\":3}");
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// The seal's table: every regular file of `public/` and one level down, named from the run
    /// directory; never the seal itself, a dot file, a symlink, a FIFO or anything deeper.
    #[test]
    fn the_seal_table_digests_public_files_only() {
        use sha2::{Digest as _, Sha256};
        let d = dir("seal-files");
        let p = d.join(PUBLIC);
        std::fs::create_dir_all(p.join("world/deeper")).unwrap();
        std::fs::write(p.join("plan.json"), b"{}\n").unwrap();
        std::fs::write(p.join(SEAL), b"{}\n").unwrap();
        std::fs::write(p.join(".plan.json.tmp"), b"x").unwrap();
        std::fs::write(p.join("world/events.jsonl"), b"").unwrap();
        std::fs::write(p.join("world/deeper/x.json"), b"x").unwrap();
        std::fs::write(d.join("secret"), b"x").unwrap();
        std::os::unix::fs::symlink(d.join("secret"), p.join("world/link.json")).unwrap();
        let made = std::process::Command::new("mkfifo").arg(p.join("world/fifo")).status();
        assert!(made.unwrap().success(), "mkfifo");
        let sha = |b: &[u8]| format!("sha256:{}", hex::encode(Sha256::digest(b)));
        let got = seal_files(&p).unwrap();
        assert_eq!(
            Value::Object(got),
            serde_json::json!({
                "public/plan.json": sha(b"{}\n"),
                "public/world/events.jsonl": sha(b""),
            })
        );
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_symlink_is_refused() {
        let d = dir("link");
        std::fs::write(d.join("real"), b"{}\n").unwrap();
        std::os::unix::fs::symlink(d.join("real"), d.join("x.jsonl")).unwrap();
        assert!(Tail::default().poll(&d.join("x.jsonl"), false).is_err());
        assert!(read_doc(&d.join("x.jsonl")).is_none());
        std::fs::remove_dir_all(&d).unwrap();
    }
}
