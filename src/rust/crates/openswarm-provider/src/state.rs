//! One run's world state at a move (`GET /v1/runs/{rid}/state?at={n}`, LIVE_API §3), rebuilt from
//! what the collector projected into `<run>/live/state/` ([`openswarm_collector::world_state`]):
//! the last snapshot at or before the move, with the diffs after it applied. The provider never
//! opens the world's record to answer this route.
//!
//! The collector creates `live/state/` only once the run has a world state record, so the
//! directory's existence is the run's answer to "is world state recorded".

use std::{
    io::{self, BufReader, Seek as _, SeekFrom},
    path::Path,
};

use openswarm_collector::{
    collector::LIVE_DIR,
    world_state::{rebuild, snapshot_before, Missing, Rebuilt, DIR, LINES, SNAPSHOTS},
};

use crate::files;

/// The largest snapshot index read: one short line per snapshot.
pub const MAX_INDEX: u64 = 64 << 20;
/// The most bytes read from a snapshot's line forward to the move asked for: 1,024 moves of
/// diffs at their 64 KiB cap, which the default snapshot spacing never exceeds.
pub const MAX_READ: u64 = 64 << 20;

/// What a lookup found.
#[derive(Debug, PartialEq)]
pub enum Found {
    /// The run records no world state (no `live/state/`).
    NotRecorded,
    /// The state at that move could not be rebuilt.
    Missing(Missing),
    /// The state.
    State(Rebuilt),
}

/// The state of run directory `dir` under `runs` at move `at` (the newest when `None`).
pub fn get(runs: &Path, dir: &str, at: Option<u64>) -> io::Result<Found> {
    let index = match files::read_capped_under(runs, &[dir, LIVE_DIR, DIR, SNAPSHOTS], MAX_INDEX) {
        Ok(b) => b,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Ok(if files::is_dir_under(runs, &[dir, LIVE_DIR, DIR])? {
                Found::Missing(Missing::NotYet)
            } else {
                Found::NotRecorded
            });
        }
        Err(e) => return Err(e),
    };
    let Some((_, offset)) = snapshot_before(&index, at) else {
        return Ok(Found::Missing(Missing::NotYet));
    };
    let mut f = files::open_under(runs, &[dir, LIVE_DIR, DIR, LINES])?;
    f.seek(SeekFrom::Start(offset))?;
    Ok(match rebuild(BufReader::with_capacity(256 << 10, f), at, MAX_READ)? {
        Ok(r) => Found::State(r),
        Err(m) => Found::Missing(m),
    })
}

/// A move as the route takes it: decimal digits, no sign, no leading zero except `0`.
pub fn parse_at(s: &str) -> Option<u64> {
    crate::calls::parse_call(s)
}
