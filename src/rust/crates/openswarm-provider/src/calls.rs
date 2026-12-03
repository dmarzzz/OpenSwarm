//! One run's call bodies (`GET /v1/runs/{rid}/calls/{call}`, SPEC §3 and §9.2), served from what
//! the collector projected into `<run>/live/calls/` ([`openswarm_collector::calls`]): one
//! `<call>.json` per call, the gateway's `bodies.jsonl` line unchanged, and `stopped.json` once
//! recording stopped. The provider never opens `bodies.jsonl` to answer this route.
//!
//! The collector creates `live/calls/` only when the plan's `gateway.recordBodies` is `true`
//! (and removes it, empty, when such a run sealed without recording any), so the directory's
//! existence is the run's answer to "are bodies recorded".

use std::{io, path::Path};

use openswarm_collector::{
    calls::{CALLS_DIR, MAX_LINE, STOPPED},
    collector::LIVE_DIR,
};
use serde_json::Value;

use crate::files;

/// The model-body record a sealed run's bundle may copy (written by `openswarm-gateway`).
pub const BODIES: &str = openswarm_collector::calls::BODIES;

/// What a lookup found.
#[derive(Debug, PartialEq, Eq)]
pub enum Found {
    /// The run does not record call bodies (no `live/calls/`).
    NotRecorded,
    /// No file for that call yet.
    NotYet,
    /// No file for that call, and recording stopped (the reason).
    Stopped(String),
    /// The call's line, with its newline.
    Line(Vec<u8>),
}

/// Look `call` up in `<runs>/<rid>/live/calls/`.
pub fn get(runs: &Path, rid: &str, call: u64) -> io::Result<Found> {
    let name = format!("{call}.json");
    match files::read_capped_under(runs, &[rid, LIVE_DIR, CALLS_DIR, &name], MAX_LINE as u64 + 1) {
        Ok(b) => return Ok(Found::Line(b)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    if let Some((stop, _)) = files::read_json::<Value>(runs, &[rid, LIVE_DIR, CALLS_DIR, STOPPED])?
    {
        let why = stop["stopped"].as_str().unwrap_or("unknown").to_string();
        return Ok(Found::Stopped(why));
    }
    Ok(if files::is_dir_under(runs, &[rid, LIVE_DIR, CALLS_DIR])? {
        Found::NotYet
    } else {
        Found::NotRecorded
    })
}

/// A call number as the route takes it: decimal digits, no sign, no leading zero except `0`.
pub fn parse_call(s: &str) -> Option<u64> {
    let canonical =
        !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) && (s == "0" || !s.starts_with('0'));
    canonical.then(|| s.parse().ok()).flatten()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn call_numbers_are_canonical() {
        assert_eq!(parse_call("0"), Some(0));
        assert_eq!(parse_call("12"), Some(12));
        assert_eq!(parse_call("18446744073709551615"), Some(u64::MAX));
        for bad in ["", "+1", "-1", "01", "00", "1e3", " 1", "1 ", "x2", "18446744073709551616"] {
            assert_eq!(parse_call(bad), None, "{bad:?}");
        }
    }
}
