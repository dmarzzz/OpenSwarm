> **Legacy.** This page describes the retired Python runtime under `src/openswarm/`, kept as the
> compatibility reference and the record of what the Rust runtime had to match. Its commands and paths are
> not the current product's. The current equivalent: the Witness: [`RUST_RECORDING.md`](../RUST_RECORDING.md) and [`openswarm-witness`](../../rust/crates/openswarm-witness/README.md).

# Independent replicas and verified recovery

`openswarm.replica_worker` runs a read-only follower in a separate process. It
obtains ordered inputs and source event bytes through the local world RPC and
applies the original records through the existing pure `Replica`. Only the
sequencer assigns input sequence, agent identity and time. A follower never
reissues actions, advances its own clock, or becomes a leader.

## Capability and committed source

World launch access records accept an optional `replication` boolean, default
false. Agent scope and `administrative: true` do not imply replication. A
replication-only UID has no agent or administrative operations. The existing
Unix RPC checks the caller's kernel UID before reading its request; the client
also checks the source's kernel UID and socket ownership.

The two operations are `replication_head()` and
`replication_page(source_id, stream, offset, stop, limit)`. `stream` is exactly
`inputs` or `events`; no operation accepts a filename. Reads use the journal's
original open descriptors, so replacing a pathname does not redirect a read.
Each page contains at most 192 KiB of complete canonical JSONL frames, represented
as base64 inside the bounded RPC response. A larger individual frame causes a
refusal. Offsets must be complete-frame boundaries.

The journal persists a random 256-bit source identity and configuration digest
in the exclusive `replication-source.json`. It tracks byte offsets, record counts
and SHA-256 digests for both streams. A head becomes available only after input
and event fsync succeeds. Sequencer locking serializes mutation, head capture
and page reads. A failed sequencer refuses replication, including a mutation
whose input reached disk but whose event barrier failed.

A head contains the exact configuration, source identity, both stream offsets,
counts and digests, and a materialization digest at that authoritative input.
Pages may be read while the source continues appending: the follower remains
anchored to its captured head and verifies its complete prefix before accepting
a newer one. A different source identity, even with identical configuration and
records, is refused.

## Durable checkpoints

`DurableReplica` uses a private owner-only directory and mode-0600 files, with
an exclusive `flock` for one follower owner. The supervisor must provision its
parent directory. Initialization fsyncs its files, directory, and parent entry.
The evidence budget is 64 MiB, with at most 1,024 immutable checkpoints and at
most 8 MiB per checkpoint. Exhaustion fails closed; there is no silent pruning.

After downloading an anchored prefix, the follower fsyncs its input and event
files, verifies their exact counts/digests, replays contiguous original inputs,
and compares every generated event byte. It also compares the source's
materialization digest. The materialization includes every public/private agent
view at the last authoritative time, scores/final projection, full retained
inboxes, action/message buckets, input/event counters, last input and timer
heap. These private observations remain in replica-owned evidence.

Only then does it publish `checkpoint-<input-count>-<input-sha256>.json` through
a fsynced staging file, no-overwrite hard link, and directory fsync. A repeated
unchanged head reuses the verified checkpoint. A publication error poisons the
follower; the previous checkpoint remains available.

Recovery is explicitly **verified prefix replay**, not fast state deserialization.
It validates the saved configuration and checkpoint, reconstructs a fresh
built-in engine by replaying the saved input prefix, compares exact source event
bytes and the saved materialization, and only then discards unpublished local
tails. No pickle, arbitrary import, guest output, or restored implementation
object is trusted. This method covers all 14 built-in worlds, including task
state and RNG behavior reconstructed by the original inputs.

A crash before checkpoint publication may leave a partial or complete extra
input suffix. Recovery truncates only that unpublished suffix, so it neither
skips an input nor issues an action again at the source. A crash between hard-link
publication and staging-name removal is handled only when both known names
refer to the same private owned inode. Corrupt checkpointed prefixes are refused,
not repaired. This is application crash recovery; tests do not claim hardware
power-loss simulation.

## Worker launch

The trusted supervisor launches `python -m openswarm.replica_worker` under the
replica UID and writes one bounded JSON line to stdin:

```json
{
  "protocol": "openswarm.replication.v1",
  "socket": "/owned/world/world.sock",
  "source_uid": 65010,
  "replica_dir": "/owned/replica/run",
  "world": {"task": "market", "agents": ["box/a", "box/b"], "seed": 42, "durationS": 60},
  "restore": false,
  "follow": true,
  "max_seconds": 120
}
```

The world process needs the matching access entry:

```json
{"uid": 65014, "agents": [], "administrative": false, "replication": true}
```

`restore: true` replays an existing owned checkpoint before contacting the
source. `follow: false` captures one current head and exits; `follow: true`
polls until the replicated engine closes or the launch timeout expires
(maximum one hour). Readiness, checkpoint and terminal results use bounded JSON
lines on stdout. Source loss, cancellation, gap, digest mismatch or divergence
fails closed. Offline recovery from the previous checkpoint is still possible.

This interface currently covers local Unix sockets and explicitly provisioned
service UIDs. Cross-box transport, source-process restart, consensus, failover,
automatic promotion, and incremental engine deserialization are not implemented.
A closed engine checkpoint is not the recorder's completed-run certificate;
final recording/scoring still requires the governed completed evidence path.

## Verification

`tests/test_replication.py` covers all 14 worlds; multiple bounded pages;
concurrent source append; separate replication privilege; partial append and
cancelled-copy recovery; event/input/state/configuration corruption; source loss;
exclusive follower ownership; no-overwrite and interrupted checkpoint publication;
and a real local replica subprocess restart. Existing sequencer, journal, service
and recorder checks run alongside it.

`python -m openswarm.replication_smoke` is the explicit Linux-root proof against
the provisioned service-test accounts. The October 13, 2026 receipt is
`.runs/linux-replication/attempt-03.json`, with source hashes and the copied source
journal/replica evidence in `world-03/` and `replica-03/` alongside it. The first
two successful attempts are retained; the third includes the final initialization
durability barriers and malformed-checkpoint-name refusal. It verified source UID 65010 and follower
UID 65014, no supplementary groups, no effective/permitted/inheritable/ambient
capabilities, and `NoNewPrivs=1` from `/proc`. The inherited bounding set and host
`Seccomp=0` are reported; this does not claim a guest or host seccomp sandbox.

The actual proof fsynced a partial follower input and killed that process with
SIGKILL, restored in a fresh worker, caught up, and reproduced 3 inputs and 9
events with one accepted action counted once. Admin/agent scopes could not read
replication; the follower could not administer/mutate the source or directly
read its private journal. Source loss returned `RunClosed`; offline checkpoint
replay still matched. All 13 child processes exited. No HTTP, model calls or
guests were involved. Receipt SHA-256:
`3ddfc24cb1c899329998bde6b5fdcd17da31513d562d48e4406852da9708e1b6`.
