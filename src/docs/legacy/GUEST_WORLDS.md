> **Legacy.** This page describes the retired Python runtime under `src/openswarm/`, kept as the
> compatibility reference and the record of what the Rust runtime had to match. Its commands and paths are
> not the current product's. The current equivalent: [`RUST_WORLD_GUESTS.md`](../RUST_WORLD_GUESTS.md) and [`WORLD_DRIVES.md`](../WORLD_DRIVES.md).

# Guest world boundary

This is an incremental development seam, separate from the built-in one-box
command. Commit `20c257d` passed the actual Linux fixture through dedicated
no-NIC guests: four inputs, nine events, exact independent replay and a durable
acknowledgment before final publication. Infinite loops, oversized frames,
forged control data, orphan children and nondeterministic finals were refused;
all eight sequential VMs/cohorts and the host fence were removed. The internal
receipt is `.runs/linux-world/attempt-01.json` with the sealed recording retained
beside it. This proves those fixture cases, not all untrusted bundles. Host
source `af4c2f3` also passed the separate-role Linux fixture on that same pinned
image: world UID65010, recorder UID65013 and scorer UID65014 agreed on four
inputs, nine events and an identical replay acknowledgment. Both no-NIC guests
and all three service cohorts were removed; fresh readback found no VMM, nft
table or populated service parent. Receipt `.runs/linux-world/roles-01.json`,
recording `roles-recording-01/` and host evidence `roles-evidence-01/` retain the
result. Mixed participant/world execution remains open before M4 is complete.

CLI integration `b0a344a` adds `openswarm world-pack SOURCE --name guest-market
--entry task:GuestMarket --output world.json`. Packing validates and hashes
source bytes without importing them, and refuses to overwrite an existing file.
The worker operator installs the immutable bundle and pinned world image
manifest at root-owned paths, then configures both `world_bundle` and
`world_manifest` in its worker profile. `openswarm run HOST --world bundle`
selects only that configured pair; the remote request cannot supply paths or
source. The default remains the trusted built-in market. Bundle runs reserve
two additional world/replay guests and accept at most 780 world seconds, leaving
120 seconds inside the pinned 900-second workload bound. The world workloads
activate after participant preflight, and the world opens before runner launch.
See `CONTROL.md` for full worker setup and the minimal guest-market example.

`guestworld.bundle` reads a flat directory of at most 32 Python files without
importing them. One file is at most 64 KiB. A canonical JSON blob contains the
manifest and sources, is at most 512 KiB, and is named by SHA-256. The manifest
has exactly `name`, `entry` (`module:Class`), and `api: 1`. There is no tar/zip
extraction, dependency installation, guest-selected host path, Dockerfile build,
or host process fallback. This deliberately narrow first format does not claim
OpenEnv environment packaging compatibility.

The confined Python worker imports the bundle only inside a dedicated no-NIC
guest. It reuses the pinned deterministic Engine and Task API. The whole worker
is untrusted once it imports the task. The task may define game rules and scores;
replay establishes reproducibility of those rules, not their scientific validity.
The trusted host never deserializes Python objects or imports a bundle module.

PID1 accepts bounded `WORLDPUT` chunks into one root-owned file, changes it to
read-only, and gives the fixed worker a read-only fd. `WORLDSTART` uses the same
exclusive uid1000 cohort, confinement proof, lifetime timer and kill machinery
as agent episodes. No agent episode may overlap. PID1 verifies that only loopback
exists. The worker receives requests on stdin and sends length-framed untrusted
data on fd3; fd4 is the bundle. Its stdout/stderr remain diagnostic text.
`WORLDSTEP` has a five-second pipe deadline, 32 KiB request bound and 1 MiB reply
bound. `WORLDREAD` returns at most 4096 bytes per root envelope. A timeout,
oversized frame or broken pipe poisons the world and kills the cohort. Runtime
identity, confinement and death facts come from PID1, never the world response.

`GuestWorld(bundle, config, transport.exchange, guest_identity=transport.identity)`
is the host adapter. `initialize()` produces the waiting projection; `apply()`
accepts exact ordered `open`, `act`, `tick`, and `close` inputs with host-assigned
sequence/time/agent. Identity is the existing infrastructure `box/agent` identity.
Every complete reply is validated before publication: matching request and bundle
digests, input, cursors, bounded events, all participant views and final scores.
The adapter refuses a second opening, unknown identities, nonfinite/duplicate
JSON, oversized messages, and gaps. Cancellation poisons ambiguous delivery;
there is no automatic retry of a transition.

Views, rules and final projections are computed on one fixed schedule after each
input. Client reads use the validated cached views and never call arbitrary task
code. This prevents an unlogged view call from altering future authoritative
state. It also means countdown text updates only on logged transitions; the
integrating sequencer must provide explicit bounded clock ticks when needed.
Each reply permits at most 512 events, 8 KiB per event, 64 KiB per agent view and
64 KiB final data, inside the 1 MiB aggregate reply. The transcript is at most
64 MiB and 10,000 requests. Large projections fail rather than truncate silently.
Cached mailboxes contain at most 256 messages per agent (2048 characters each);
the task configuration must set a smaller inbox/message budget when needed.
Wake metadata contains at most 1024 agent/team/topic cursor triples.

After closure, `verify_with(fresh_guest_world)` replays the exact ordered input
transcript through a distinct provider identity with the same bundle and config.
It compares every complete projection, event and final result. Only this produces
a verified result. An accepted live final projection is explicitly unverified.
The caller must persist the transcript via its recorder, retain the bundle and
base-image digests, and independently retain both runtime teardown receipts.
Replay matching alone does not prove confinement or completion of orchestration.

`WorldRecording(root, bundle, config, live_guest_identity, transport.exchange)`
wraps the live exchange. It fsyncs a request and its authoritative input before
guest dispatch, then validates and records the complete response and events.
The whole directory is limited by the existing 64 MiB Journal budget. A missing
response, fsync failure, cancellation or exceeded budget permanently poisons the
recording. `seal()` writes `world-recording.json`, which hashes the bundle,
config, ordered input/event logs and exact request/response transcript. A seal
means a complete world recording; it is not an accepted score or cleanup proof.

`GuestWorldSequencer(recording, replay_factory)` supplies the Edge/WorldService
async interface: open, act, tick, cached view/rules/messages, bounded waits and
finish. It assigns sequence numbers and monotonic time under one lock. Only due
timers produce logged ticks. The host separately enforces per-agent action
count/rate/burst limits. It does not change the historical built-in Engine.
Built-in incremental replication endpoints are explicitly unavailable for this
guest transcript format; it makes no replica protocol compatibility claim.

`finish()` seals the live recording and asks the trusted factory for a fresh
owned replay guest. `verify_recording(root, fresh)` independently opens bounded
regular files, validates their sealed hashes, replays only in that guest, and
matches every byte of the canonical request/response sequence plus inputs,
events and final state. Its acknowledgment binds the recording hash, bundle,
two distinct guest identities, counts and final hash. Only `accept_ack()` then
atomically publishes `arena-final.json`. A replay mismatch or failed final fsync
leaves no accepted final. The acknowledgment is an internal trusted service
message, not a signature. The separate host transport authenticates its sender
with kernel Unix-socket credentials; guest JSON cannot invoke it.
The recording root and its ancestors are operator-selected trusted directories;
leaf and root symlinks, hardlinked files and public/group-writable entries are
refused. This reader is not an arbitrary guest filesystem ingestion API.

The fixed `guest-world` service variant runs the world, recorder and scorer as
UIDs 65010, 65013 and 65014. A root broker permits the world UID to exchange only
with its owned live guest and the scorer UID only with the distinct replay guest.
It accepts bounded world JSON, not arbitrary runtime commands. The world must
receive the recorder's durable request acknowledgment before guest dispatch and
its response acknowledgment before updating cached state. The recorder alone
owns the files; the scorer's group grants read access. Only the scorer UID may
send the final acknowledgment to the recorder. Both the recorder and world
independently check that acknowledgment against the sealed recording and pinned
guest identities. The world cannot choose a replay VM or publish a final itself.

Private RPC authenticates peer UID before parsing, bounds connections, frames
and deadlines, and drains dispatched work after disconnect or repeated shutdown
cancellation. The Linux role fixture verifies real kernel identities, shared
read-only file ownership, rejection of an ungranted UID's acknowledgment, exact
replay and full teardown. Disconnect/cancellation cases have local contract
tests; their native fault injection remains a separate gate.
Health and ticker calls before `open()` do not initialize or dispatch to a
world guest. The orchestrator may prepare guests and test the participant edge
first, then activate the two finite world workloads immediately before opening.
The pinned workload limit remains 900 seconds; orchestration must reserve
bounded replay and teardown time within that limit.

The replay factory retains every provider/transport handle before awaiting
startup. It must return a fresh no-NIC guest with the same immutable image and
bundle, and own teardown after acknowledgment. A disconnected finish caller
leaves one retained terminal task; the supervisor must await `drain()` before
killing world/replay cohorts or closing the recorder. Merely cancelling the
caller neither abandons replay nor publishes an early result.

`WorldTransport.close()` drains a dispatched root operation, then kills the full
cohort before collecting diagnostic output. Collection and scratch wiping use
the existing root-only bounded mechanisms. The orchestrator still owns removal
of both VMMs and fences. Capacity must reserve the additional world/replay guest
memory. `inspect_guest_world_capacity(agent_count)` reserves two additional
768 MiB VMM hard caps alongside all participant guests, the aggregate service
budget, proxy/mock/Postgres and the explicit host reserve. Fifty participants
plus both world guests require 47.75 GiB under that admission policy. The
two-world-guest fixture uses `inspect_capacity(2)` because it launches no agent
VMs; this does not certify mixed-run capacity or scheduling.

The live fixture retains matching event/final hashes, UID/cgroup/no-NIC facts,
stateful cached-read checks and cleanup. Cancellation and missing recorder writes
currently have contract tests; they still need mixed-run fault evidence.
The dedicated sequencer/recorder/scorer adapter is connected to the optional
configured-bundle command path. The installed Mac CLI at `58be238` completed
mixed attempt 04 on the Linux worker: three Nanocodex guests, separate live and
replay world guests, nine actual mock-proxy calls, three actions and one trade.
All three world roles agreed on five inputs, seventeen events and the final
recording hash. All five VMMs, owned network and service cohorts were removed;
35 retained regular files matched remote SHA-256 values. Evidence is under
`.runs/linux-world/mixed-04-*`. The run used the guarded LiteLLM POST patch and
trusted mock `Connection: close` configuration; attempts 01 through 03 remain
retained failures. This proves the bounded mock journey on that frozen core,
not real-provider behavior, mixed fifty-agent density, or subsequent provider
changes. Built-in pure replay and historical fixtures remain unchanged.

Predecessor source: private lab checkout
`78814b6c9e2af9045028f7bf620c9e0e97f82875`,
`implementation/lab/harness/tasks/{bundle.py,taskhost.py,labtask.py,BUNDLES.md}`.
The taskhost/SDK last changed at `f123e8a5bb94870fdeb5150b27d2f09874833d45`;
bundle staging last changed at `3b026d7ad1b4fc5adf741626fa65377ffe69de1c`.
This seam retains the Task interface and fresh replay idea, and replaces its
console parser, unbounded response queue, archive extraction, partial effect
application and process/container alternatives.
