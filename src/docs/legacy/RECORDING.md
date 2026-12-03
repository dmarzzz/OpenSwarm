> **Legacy.** This page describes the retired Python runtime under `src/openswarm/`, kept as the
> compatibility reference and the record of what the Rust runtime had to match. Its commands and paths are
> not the current product's. The current equivalent: [`RUST_RECORDING.md`](../RUST_RECORDING.md) and [The run record](../reference/run-record.md).

# Live world recording

Run a recorder as a separate process with access to the host-owned world journal:

```sh
openswarm record /srv/openswarm/runs/game-1 /srv/openswarm/records/game-1
```

The source journal must already exist. The recorder copies configuration, run
metadata, ordered inputs, events and the final state. It copies growing files
while the world runs, syncing copied bytes. The default polling interval is
250 ms. The default deadline is one hour; `--timeout` changes it up to one day.

For separate Unix users, the supervisor can assign the world process the
recorder's read group and set the worker's `record_gid` launch field. Journal
directories then use mode `0750` and files `0640` with that group; only the world
owner can write. The default remains owner-only `0700`/`0600`. The recorder's own
copy remains private. No other service group membership is implied.

Restart the same command to resume a partial copy. Existing bytes must match the
source prefix. Truncation, changed prefixes, unsafe file types, oversized data
and another recorder holding the destination lock cause failure. Each file and
the aggregate world recording are bounded to 64 MiB. Reads refuse symlinks and
non-regular files without blocking on FIFOs. Both directory hierarchies are
trusted host paths selected by the operator. This command is not a guest file
collector and must not receive a guest-controlled directory.

An acknowledgement appears in `recorder.json` only after all five files match
the source byte for byte and an independent engine reproduces every event and
the complete final state. The acknowledgement contains sizes and SHA-256 hashes
plus input and event counts. Its publication is synced and cannot replace an
existing record. On timeout or interruption, partial evidence remains available
for resumption and there is no successful acknowledgement.

The orchestrator must wait for this acknowledgement before releasing the source
journal. World replay does not prove model accounting, guest teardown or delivery
to another machine. Those need separate receipts. The current recorder reads a
local host-owned directory; authenticated shipping across hosts remains a
separate integration gate.

Call `openswarm.recorder.verify_acknowledgement(destination)` before relying on
an earlier receipt. It recomputes the file hashes and replay so a receipt cannot
silently validate bytes modified after it was written.

Tests launch the recorder in its own Python process while the sequencer is
running, then close the world and verify the copied record. Failure tests cover
resume, changed bytes, replay mismatch, lock contention, symlinks, FIFOs, byte
limits and failed acknowledgement persistence.
