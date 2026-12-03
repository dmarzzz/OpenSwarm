# 0004. Tamper-evident run records: checkpoints now, an anchor next

Status: pending approval (2026-10-16; tracked in issue #9). Do not build from this or its roadmap until #9 is approved.

## Context
Every check on a run's record runs on the run host, from bytes the run host holds: the replay proves events follow
from inputs, the Witness verdict pins the score logs' digests at the end, and the export's `manifest.json` is
computed after download. Anyone with write access to the record before the export (an agent that escaped its VM,
any agent on the `process` profile, or an operator-side agent with root on the run host) can rewrite it
consistently and pass all of them. The Witness already keeps a running SHA-256 of `inputs`, `events` and
`world-transcript` at every fsync, but it never leaves the host. Issue #3 proposes Witness-signed heads posted to an
external anchor. The collector, which would be the natural reader, does not run on native hosts yet and will read
only `public/` (LIVE_API N5).

## Decision
1. The Witness answers a new read verb, `extents`: `{bytes, count, sha256}` for each score log, from the digests it
   already keeps.
2. A new checkpointer on the run host (its own role, group read on the record directories, its own capped cgroup)
   reads only new bytes and new files every second, chains them per file, and appends one
   `openswarm.checkpoint.v1` line to `evidence/checkpoints.jsonl`: `{rid, seq, host_unix_ms, prev, witness,
   files, dirs, sealed, root}`, with `root` the SHA-256 of the line's canonical JSON and `prev` the previous root.
3. The controller's existing 10 s poll copies every new line to `runs/<rid>/checkpoints.jsonl` with its own receive
   time, and hands each root to `Anchor::post(rid, seq, root)`, a no-op until an anchor is configured.
4. Verify, at export and in `openswarm compare`, recomputes every chain from the exported bytes, checks the Witness
   extents, the links and the sequence, and reports the first divergence. A missing checkpoint fails.

On by default (`[checkpoint] enabled = true`, `every_ms = 1000`). Nothing is added to an agent's path.

## Consequences
- Any edit, cut, reorder or rollback of bytes a checkpoint covered is detected, live or after the fact, for every
  attacker on the run host. The score logs are hashed at write time; other logs within 1 s; everything is off the
  host within about 11 s.
- Not covered: edits on the controller and runs never reported (the anchor closes both next), and a corrupted
  writer (V2b), which only the guest boundary prevents today and only a remote sequencer with attestation would
  survive.
- Cost: about 0.5 ms of checkpointer CPU per MB of record and about 1.5 KB per checkpoint (inferred; the overhead
  test is the measurement).
- Next: post the run start, every root and the seal to an append-only anchor, signed by the Witness (issue #3
  stage A).

Full ADR, with the threat model, data types, figures and tests: `artifacts/tamper-evident-records-adr/`. Shipping
plan: `src/rust/docs/roadmap/0004-tamper-evident-records/` (`artifacts/roadmap-0004-tamper-evident-records/`).
Analysis: `artifacts/log-tamper-evidence/`.
