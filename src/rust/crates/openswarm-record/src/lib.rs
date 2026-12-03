//! openswarm-record: the run directory (SPEC §3.8), from the first file the orchestrator writes to
//! the sealed manifest, and the replay that checks it.
//!
//! Everything here reads and writes files; the orchestrator (`openswarm run`) owns the processes
//! and calls this crate for the record, as do `openswarm replay` and `openswarm report`, the
//! Witness (`openswarm-witness`) and the replica (`openswarm-recovery`). The crate calls
//! `openswarm-engine` and `openswarm-world-transport` to replay a world, `openswarm-json` for
//! strict parsing and `openswarm-proto` for the record types.
//!
//! ```text
//!   run directory ──safe::open (no follow, one link, bounded)──► strict::lines ──► inputs
//!     ──► registry::resolve (the pinned world, never the recorded argv) ──► a fresh Engine
//!     ──► compare with events.jsonl and final.json byte for byte ──► replay.json
//!   terminal files ──publish::publish (temp, fsync, rename, dir fsync)──► digest ──► manifest.json
//! ```
//!
//! The record's file names are [`files`]. How a world is started and recorded in `world.json` is
//! [`world`]; the recording format and its versioned readers [`mod@format`]; the trusted world
//! registry [`registry`]; the replay [`replay`] over safe reads [`safe`] and strict JSON [`strict`]
//! (which re-exports [`openswarm_json`]); the sealed-file policy for secrets and configuration
//! [`sealed`]; the digests the manifest carries [`digest`]; durable publication and the completion
//! checks [`publish`]; the gateway's ledger seam [`ledger`]; the one-page `report.md` [`report`]
//! and the probe counts it shares with the terminal [`probes`];
//! the machine a run ran on, read at the seal, [`host`].
//! [`read_json`] and [`read_jsonl`] are the lenient readers the report uses; replay never uses
//! them. [`run_id`] mints `<name>-<UTC stamp>`. The boundary error is [`RecordError`].
//!
//! Trust and invariants. A record is evidence, not instruction: nothing in it is executed, least of
//! all `world.json`'s `argv`; a replay gets its world from the registry by name and refuses one it
//! does not pin. Every file is opened no-follow and judged on its descriptor (a regular file, one
//! link, under its bound, unchanged while read); a planted symlink or FIFO is a refusal, and all
//! reads of one replay share one byte budget ([`safe::MAX_EVIDENCE_BYTES`]). A JSON document is at
//! most [`MAX_DOC`] bytes and a JSON line at most [`MAX_LINE`]; a torn last line is a truncated
//! record and is refused on the replay path. Terminal files are published through a verified
//! parent-directory descriptor, never through the path again. A run does not complete until the
//! gateway's ledger reconciles (or the spec recorded `no-model-calls`) and every file's digest is
//! in `manifest.json`.
#![warn(missing_docs)]

pub mod digest;
pub mod error;
pub mod format;
pub mod host;
pub mod ledger;
pub mod probes;
pub mod publish;
pub mod registry;
pub mod replay;
pub mod report;
pub mod rid;
pub mod safe;
pub mod sealed;
pub mod strict;
pub mod world;

pub use error::RecordError;

use std::{
    io::{BufRead, BufReader, Read},
    path::Path,
};

use anyhow::{bail, Context, Result};
use serde::de::DeserializeOwned;

/// The record files, by name (SPEC §3.8).
pub mod files {
    /// The spec as given.
    pub const SPEC: &str = "spec.toml";
    /// The resolved engine config (+ `clock.epochMs`).
    pub const CONFIG: &str = "config.json";
    /// How the world program was started (argv, where it came from, the sha256 of its source).
    pub const WORLD: &str = "world.json";
    /// The input log.
    pub const INPUTS: &str = "inputs.jsonl";
    /// The event stream.
    pub const EVENTS: &str = "events.jsonl";
    /// The final state.
    pub const FINAL: &str = "final.json";
    /// The world state record, when the run records one: snapshots and diffs keyed by the world's
    /// move number (`openswarm-world`'s `state` module). The replay compares its snapshot digests.
    pub const STATE: &str = "world/state.jsonl";
    /// One line per model call.
    pub const SPEND: &str = "spend.jsonl";
    /// One line per settled model call with its request and reply bodies, when the run records
    /// them (`[gateway] record_bodies`); digested by the seal like every other record, with no
    /// line-count reconciliation. Append-only: a reader tolerates a torn last line.
    pub const BODIES: &str = "bodies.jsonl";
    /// World server metrics every 2 s.
    pub const STATS: &str = "stats.jsonl";
    /// One line per edge request.
    pub const ACCESS: &str = "access.jsonl";
    /// One line per agent connection opened, closed or refused at the edge (the edge's
    /// `CONNECTIONS_FILE`).
    pub const CONNECTIONS: &str = "connections.jsonl";
    /// Every fact from every guest.
    pub const FACTS: &str = "facts.jsonl";
    /// Every confinement probe.
    pub const PROBES: &str = "probes.jsonl";
    /// Start, ready, runner and stop times per agent.
    pub const TIMINGS: &str = "timings.jsonl";
    /// The replay verdict.
    pub const REPLAY: &str = "replay.json";
    /// Versions, digests, the outcome, the sha256 of every other file.
    pub const MANIFEST: &str = "manifest.json";
    /// The one-page report.
    pub const REPORT: &str = "report.md";
}

/// The longest record file read whole (a JSON document; JSON-lines files are read line by line).
pub const MAX_DOC: u64 = 64 << 20;
/// The longest line read from a JSON-lines record.
pub const MAX_LINE: usize = 1 << 20;

/// A JSON document from the run directory, at most [`MAX_DOC`] bytes. A lenient read for the
/// report; replay reads through [`safe`] and [`strict`].
pub fn read_json<T: DeserializeOwned>(path: &Path) -> Result<T> {
    let f = std::fs::File::open(path).with_context(|| format!("{}", path.display()))?;
    let mut raw = Vec::new();
    f.take(MAX_DOC + 1).read_to_end(&mut raw)?;
    if raw.len() as u64 > MAX_DOC {
        bail!("{}: larger than {MAX_DOC} bytes", path.display());
    }
    serde_json::from_slice(&raw).with_context(|| format!("{}", path.display()))
}

/// This process's effective user id (for checks that a directory is the caller's own).
pub fn effective_uid() -> u32 {
    rustix::process::geteuid().as_raw()
}

/// Every line of a JSON-lines record (missing file: none). A line that does not parse is an error,
/// except a torn last line (no newline: a write cut off by a stop), which is skipped. A lenient
/// read for the report; replay refuses a torn line ([`strict::lines`]).
pub fn read_jsonl<T: DeserializeOwned>(path: &Path) -> Result<Vec<T>> {
    let f = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).with_context(|| format!("{}", path.display())),
    };
    let mut r = BufReader::new(f);
    let mut out = Vec::new();
    let mut line = Vec::new();
    for n in 1.. {
        line.clear();
        let got = (&mut r).take(MAX_LINE as u64 + 1).read_until(b'\n', &mut line)?;
        if got == 0 {
            break;
        }
        if line.last() != Some(&b'\n') {
            if line.len() > MAX_LINE {
                bail!("{}:{n}: a line over {MAX_LINE} bytes", path.display());
            }
            break;
        }
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        out.push(serde_json::from_slice(&line).with_context(|| format!("{}:{n}", path.display()))?);
    }
    Ok(out)
}

/// Why the run's call-body recording stopped (`cap`, `write-error`, `queue-full`): the `stopped`
/// of [`files::BODIES`]'s last line when that line is the gateway's stop line
/// (`{"call": null, "stopped": …}`); `None` when the file is absent or recording never stopped.
/// Reads at most the file's last 4 KiB.
pub fn bodies_stopped(run: &Path) -> Option<String> {
    use std::io::{Seek, SeekFrom};
    let mut f = std::fs::File::open(run.join(files::BODIES)).ok()?;
    let len = f.metadata().ok()?.len();
    f.seek(SeekFrom::Start(len.saturating_sub(4096))).ok()?;
    let mut tail = Vec::new();
    f.take(4096).read_to_end(&mut tail).ok()?;
    let body = tail.strip_suffix(b"\n")?;
    let line = body.iter().rposition(|&b| b == b'\n').map_or(body, |i| &body[i + 1..]);
    let v: serde_json::Value = serde_json::from_slice(line).ok()?;
    if !v["call"].is_null() {
        return None;
    }
    v["stopped"].as_str().map(String::from)
}

/// A run id: `<name>-<UTC stamp>`, e.g. `market-8-20261013t120000z`, safe as a directory and
/// sandbox name.
pub fn run_id(name: &str, unix_s: u64) -> Result<String> {
    if name.is_empty() ||
        name.len() > 48 ||
        !name.bytes().all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c)) ||
        name.starts_with('.')
    {
        bail!("spec name {name:?}: 1..=48 of [A-Za-z0-9._-], not starting with '.'");
    }
    let (d, s) = (unix_s / 86_400, unix_s % 86_400);
    let (y, m, day) = civil(d as i64);
    Ok(format!("{name}-{y:04}{m:02}{day:02}t{:02}{:02}{:02}z", s / 3600, s / 60 % 60, s % 60))
}

/// Days since 1970-01-01 → (year, month, day), proleptic Gregorian (H. Hinnant's algorithm).
pub fn civil(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_ids() {
        assert_eq!(run_id("market-8", 0).unwrap(), "market-8-19700101t000000z");
        // 2026-10-13 12:34:56 UTC
        assert_eq!(run_id("m", 1_791_894_896).unwrap(), "m-20261013t123456z");
        assert_eq!(run_id("leap", 951_782_400).unwrap(), "leap-20000229t000000z");
        assert!(run_id("a b", 0).is_err());
        assert!(run_id("../x", 0).is_err());
        assert!(run_id("", 0).is_err());
        assert!(run_id(&"x".repeat(49), 0).is_err());
    }

    #[test]
    fn jsonl_skips_a_torn_last_line_only() {
        let dir = std::env::temp_dir().join(format!("osr-jsonl-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("x.jsonl");
        std::fs::write(&p, "{\"a\":1}\n\n{\"a\":2}\n{\"a\":").unwrap();
        let v: Vec<serde_json::Value> = read_jsonl(&p).unwrap();
        assert_eq!(v.len(), 2);
        std::fs::write(&p, "{\"a\":1}\nnope\n").unwrap();
        assert!(read_jsonl::<serde_json::Value>(&p).is_err());
        assert!(read_jsonl::<serde_json::Value>(&dir.join("missing")).unwrap().is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn bodies_stopped_is_the_stop_lines_reason() {
        let dir = std::env::temp_dir().join(format!("osr-bodies-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(bodies_stopped(&dir), None, "no file");
        let p = dir.join(files::BODIES);
        std::fs::write(&p, "{\"call\":2,\"x\":1}\n").unwrap();
        assert_eq!(bodies_stopped(&dir), None, "never stopped");
        std::fs::write(&p, "{\"call\":2}\n{\"call\":null,\"stopped\":\"cap\",\"t\":1}\n").unwrap();
        assert_eq!(bodies_stopped(&dir).as_deref(), Some("cap"));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
