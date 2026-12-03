//! One run's call bodies as files (SPEC §9.2): the gateway's `bodies.jsonl`, one JSON line per
//! settled call, projected into `<run>/live/calls/` so the provider serves them without opening
//! a producer record. It is not an event source: nothing of it enters the stream. On a native run
//! the file read is the gateway's byte copy under `public/` ([`bodies_path`]), never the private
//! record.
//!
//! **Layout.** `live/calls/` (0700) exists only when the plan's `gateway.recordBodies` is `true`:
//! it is created once the plan says so, and removed again (empty) if the run seals without a
//! `bodies.jsonl`. In it, 0600, each replaced atomically (written beside, then renamed):
//!
//! - **`<call>.json`**: the line of call `<call>` (canonical decimal), unchanged, with its newline.
//!   A call's first complete line that parses is kept; a later line for the same call is ignored,
//!   as the provider's index did.
//! - **`stopped.json`**: the gateway's `{"call": null, "stopped": "<why>", …}` line, unchanged,
//!   once it appears: no line for a later call will come. Past [`MAX_CALLS`] files the collector
//!   stops itself and writes `{"call": null, "stopped": "collector-cap"}`.
//! - **`.state.json`**: the tail's position (inode, offset, files written), so a restarted
//!   collector continues where it stopped; never served.
//!
//! **Tail.** A poll reads the bytes appended since the last one, at most [`READ_BUDGET`] per poll
//! but always at least one whole line; once the run is sealed, the whole rest in one step. Only
//! complete (newline-terminated) lines are taken: a torn last line waits for its newline. A line
//! that does not parse, or has no numeric `call`, is skipped; one longer than [`MAX_LINE`] is
//! skipped unread. Another file at the path (another inode), or one shorter than the offset, starts
//! the tail over from 0.

use std::{
    fs::{self, File},
    io::{self, BufRead as _, BufReader, Read as _, Seek as _, SeekFrom},
    os::unix::fs::MetadataExt as _,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::{
    collector,
    perf::open_regular,
    plan,
    source::{Layout, PUBLIC},
};

/// The record, in the run directory (written by `openswarm-gateway`).
pub const BODIES: &str = "bodies.jsonl";

/// Where `run`'s bodies are read under `layout`: the record at the root on a development run, the
/// gateway's byte copy `public/bodies.jsonl` on a native one (LIVE_API N4), so the collector opens
/// nothing outside `public/` there. The second value is the name the seal's file table digests it
/// under (`bodies.jsonl`, `public/bodies.jsonl`).
pub fn bodies_path(run: &Path, layout: Layout) -> (PathBuf, &'static str) {
    match layout {
        Layout::Dev => (run.join(BODIES), BODIES),
        Layout::Native => (run.join(PUBLIC).join(BODIES), PUBLIC_BODIES),
    }
}

/// The native copy's name in the seal's file table and the bundle's `records`.
pub const PUBLIC_BODIES: &str = "public/bodies.jsonl";
/// The directory under `live/`.
pub const CALLS_DIR: &str = "calls";
/// The stop marker in it.
pub const STOPPED: &str = "stopped.json";
const STATE: &str = ".state.json";
/// The longest line taken: two capped sides of 1 MiB each, escaped as JSON strings.
pub const MAX_LINE: usize = 16 << 20;
/// The most call files one run gets.
pub const MAX_CALLS: u64 = 5_000_000;
/// About how many bytes one poll reads.
pub const READ_BUDGET: u64 = 8 << 20;

/// The tail's position, saved in `.state.json`.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct State {
    ino: Option<u64>,
    offset: u64,
    written: u64,
    stopped: bool,
}

/// The projection of one run's `bodies.jsonl`.
#[derive(Debug, Default)]
pub struct Calls {
    /// The plan's `gateway.recordBodies`, once read.
    record: Option<bool>,
    state: State,
    loaded: bool,
}

/// What indexing reads of a line.
#[derive(Deserialize)]
struct Head {
    call: Option<u64>,
    #[serde(default)]
    stopped: Option<String>,
}

impl Calls {
    /// One poll of the run `dir` into `<live>/calls/`. `sealed`: the run's manifest exists, so
    /// `bodies.jsonl` has its last line. Without `tail` (a run with live off, before its seal)
    /// only the directory is made: nothing reads the record. Returns how many call files were
    /// written.
    pub fn step(&mut self, dir: &Path, live: &Path, sealed: bool, tail: bool) -> io::Result<usize> {
        let record = match self.record {
            Some(r) => r,
            None => {
                let Some(p) = plan::read(dir, Layout::of(dir)) else { return Ok(0) };
                let r = p.v["gateway"]["recordBodies"].as_bool() == Some(true);
                self.record = Some(r);
                r
            }
        };
        if !record {
            return Ok(0);
        }
        let out = live.join(CALLS_DIR);
        if !self.loaded {
            self.loaded = true;
            if let Ok(b) = fs::read(out.join(STATE)) &&
                let Ok(s) = serde_json::from_slice(&b)
            {
                self.state = s;
            }
        }
        collector::private_dir(&out)?;
        if !tail || self.state.stopped {
            return Ok(0);
        }
        let f = match open_regular(&bodies_path(dir, Layout::of(dir)).0) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                if sealed {
                    // the run recorded no bodies after all: the directory says nothing is coming
                    let _ = fs::remove_file(out.join(STATE));
                    let _ = fs::remove_dir(&out);
                }
                return Ok(0);
            }
            Err(e) => return Err(e),
        };
        let m = f.metadata()?;
        if self.state.ino != Some(m.ino()) || m.len() < self.state.offset {
            self.state = State { ino: Some(m.ino()), ..State::default() };
        }
        if m.len() == self.state.offset {
            return Ok(0);
        }
        // live, one budget a poll; sealed, the whole rest at once (a `--once` build ends here)
        let mut n = 0;
        loop {
            let before = self.state.offset;
            let mut f = f.try_clone()?;
            f.seek(SeekFrom::Start(before))?;
            n += self.read(f, m.len(), &out)?;
            if !sealed ||
                self.state.stopped ||
                self.state.offset == before ||
                self.state.offset >= m.len()
            {
                break;
            }
        }
        collector::replace(&out.join(STATE), |w| {
            serde_json::to_writer(&mut *w, &self.state).map_err(io::Error::from)
        })?;
        Ok(n)
    }

    /// Take the complete lines from the tail's offset up to `len`.
    fn read(&mut self, f: File, len: u64, out: &Path) -> io::Result<usize> {
        let mut r = BufReader::with_capacity(1 << 20, f.take(len - self.state.offset));
        let (mut buf, mut written, mut read) = (Vec::new(), 0, 0u64);
        while read < READ_BUDGET {
            buf.clear();
            let n = (&mut r).take(MAX_LINE as u64 + 1).read_until(b'\n', &mut buf)?;
            if n == 0 {
                break;
            }
            if buf.last() != Some(&b'\n') {
                if buf.len() <= MAX_LINE {
                    // torn: taken once its newline is there
                    break;
                }
                // over the cap: skip to its newline, or wait at the cap's end for more of it
                let Some(skipped) = skip_line(&mut r)? else { break };
                self.state.offset += n as u64 + skipped;
                read += n as u64 + skipped;
                continue;
            }
            self.state.offset += n as u64;
            read += n as u64;
            if self.take(&buf, out)? {
                written += 1;
            }
            if self.state.stopped {
                break;
            }
        }
        Ok(written)
    }

    /// One complete line: a call's file, or the stop marker. Whether a call file was written.
    fn take(&mut self, line: &[u8], out: &Path) -> io::Result<bool> {
        let Ok(head) = serde_json::from_slice::<Head>(line.trim_ascii()) else { return Ok(false) };
        match (head.call, head.stopped) {
            (Some(call), _) => {
                let path = out.join(format!("{call}.json"));
                if fs::symlink_metadata(&path).is_ok() {
                    return Ok(false);
                }
                if self.state.written >= MAX_CALLS {
                    let cap = json!({"call": Value::Null, "stopped": "collector-cap"});
                    self.stop(out, (cap.to_string() + "\n").as_bytes())?;
                    return Ok(false);
                }
                collector::replace(&path, |w| w.write_all(line))?;
                self.state.written += 1;
                Ok(true)
            }
            (None, Some(_)) => {
                self.stop(out, line)?;
                Ok(false)
            }
            (None, None) => Ok(false),
        }
    }

    fn stop(&mut self, out: &Path, line: &[u8]) -> io::Result<()> {
        collector::replace(&out.join(STOPPED), |w| w.write_all(line))?;
        self.state.stopped = true;
        Ok(())
    }
}

/// Read past the rest of an over-long line: the bytes skipped, newline included, or `None` when
/// the data ends first (the line is not complete yet; it is read again next poll).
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

#[cfg(test)]
mod tests {
    use super::*;

    struct Dir(std::path::PathBuf);

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn run(test: &str, record: Option<bool>) -> Dir {
        let d = std::env::temp_dir()
            .join(format!("osw-collector-calls-{test}-{}", std::process::id()))
            .join("run");
        let _ = fs::remove_dir_all(d.parent().unwrap());
        fs::create_dir_all(d.join("live")).unwrap();
        let mut plan =
            json!({"schema": "openswarm.plan/1", "agents": [], "gateway": {"mode": "mock"}});
        if let Some(r) = record {
            plan["gateway"]["recordBodies"] = r.into();
        }
        fs::write(d.join("plan.json"), plan.to_string()).unwrap();
        Dir(d)
    }

    fn line(call: u64, reply: &str) -> String {
        json!({"call": call, "request": "r", "agent": "local/agent-1", "model": "m",
            "route": "/v1/responses", "t": 1, "requestBody": {"input": "p"},
            "responseBody": reply, "status": 200,
            "truncated": {"request": false, "response": false}})
        .to_string() +
            "\n"
    }

    fn calls(d: &Dir) -> std::path::PathBuf {
        d.0.join("live/calls")
    }

    #[test]
    fn lines_become_files_as_the_record_grows_and_a_torn_line_waits() {
        let d = run("grow", Some(true));
        let mut c = Calls::default();
        assert_eq!(c.step(&d.0, &d.0.join("live"), false, true).unwrap(), 0);
        assert!(calls(&d).is_dir(), "the plan says the run records bodies");
        let first = line(2, "one") + &line(4, "two");
        fs::write(d.0.join(BODIES), &first).unwrap();
        assert_eq!(c.step(&d.0, &d.0.join("live"), false, true).unwrap(), 2);
        assert_eq!(fs::read_to_string(calls(&d).join("4.json")).unwrap(), line(4, "two"));
        let six = line(6, &"x".repeat(3 << 20));
        let (head, tail) = six.split_at(100);
        fs::write(d.0.join(BODIES), first.clone() + head).unwrap();
        assert_eq!(c.step(&d.0, &d.0.join("live"), false, true).unwrap(), 0, "torn");
        assert!(!calls(&d).join("6.json").exists());
        fs::write(d.0.join(BODIES), first.clone() + head + tail).unwrap();
        assert_eq!(c.step(&d.0, &d.0.join("live"), false, true).unwrap(), 1);
        assert_eq!(fs::read_to_string(calls(&d).join("6.json")).unwrap(), six);
        // a restart continues from the saved offset
        let mut again = Calls::default();
        fs::write(d.0.join(BODIES), first + &six + &line(7, "s")).unwrap();
        assert_eq!(again.step(&d.0, &d.0.join("live"), false, true).unwrap(), 1);
        use std::os::unix::fs::PermissionsExt as _;
        let mode = fs::metadata(calls(&d).join("7.json")).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn a_corrupt_line_is_skipped_and_a_stop_line_is_kept() {
        let d = run("stop", Some(true));
        let text = line(2, "one") + "{\"call\":3,\"request\":\"to\n" + &line(4, "two");
        let stop = json!({"call": null, "stopped": "cap", "t": 9}).to_string() + "\n";
        fs::write(d.0.join(BODIES), text + &stop + &line(9, "late")).unwrap();
        let mut c = Calls::default();
        assert_eq!(c.step(&d.0, &d.0.join("live"), true, true).unwrap(), 2);
        assert!(!calls(&d).join("3.json").exists(), "never projected");
        assert_eq!(fs::read_to_string(calls(&d).join(STOPPED)).unwrap(), stop);
        assert!(!calls(&d).join("9.json").exists(), "nothing after the stop");
    }

    #[test]
    fn a_line_over_the_cap_is_skipped() {
        let d = run("long", Some(true));
        let big = line(2, &"x".repeat(MAX_LINE + 10));
        fs::write(d.0.join(BODIES), big + &line(3, "ok")).unwrap();
        let mut c = Calls::default();
        for _ in 0..3 {
            c.step(&d.0, &d.0.join("live"), true, true).unwrap();
        }
        assert!(!calls(&d).join("2.json").exists());
        assert!(calls(&d).join("3.json").exists());
    }

    #[test]
    fn no_directory_unless_the_plan_records_bodies() {
        for (test, record) in [("off", Some(false)), ("unset", None)] {
            let d = run(test, record);
            fs::write(d.0.join(BODIES), line(2, "one")).unwrap();
            assert_eq!(Calls::default().step(&d.0, &d.0.join("live"), true, true).unwrap(), 0);
            assert!(!calls(&d).exists(), "{test}");
        }
        // recorded, but the run sealed without the file: nothing will come
        let d = run("nofile", Some(true));
        let mut c = Calls::default();
        c.step(&d.0, &d.0.join("live"), false, true).unwrap();
        assert!(calls(&d).is_dir());
        c.step(&d.0, &d.0.join("live"), true, true).unwrap();
        assert!(!calls(&d).exists());
    }
}
