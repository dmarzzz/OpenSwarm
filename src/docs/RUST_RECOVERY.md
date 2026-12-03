# Single-host read-only replica recovery (M6)

Status: the `openswarm-recovery` crate is integrated; complete native service
integration and acceptance remain open in [ROADMAP.md](ROADMAP.md). The contract
below preserves proposal revision 2, C13 at `8ac9df7` against C2 `af94e7d`;
its historical code anchors do not establish current acceptance.
This implements a bounded part of the checkpoint and replica clause of
[RUST_MIGRATION.md](RUST_MIGRATION.md#m6-public-contracts-and-installed-cutover-candidate),
using `src/openswarm/replication.py` and `tests/test_replication.py` as the behavior
reference. It grants no promotion, input submission, clock ownership, helper
access, or two-box transport. Native world isolation and the authoritative record
remain C7's [Witness](RUST_WORLD_GUESTS.md); strict recording validation remains C2's
shared contract.

## Boundary and ownership

Add one adapter crate, `openswarm-recovery`. It owns a replica's private files and
bounded synchronous recovery operation; it starts no process, task, socket or VM.
The caller supplies registered source/spec/configuration/world identities, a
read-only source adapter, and a fresh `Box<dyn openswarm_engine::World>` factory.
Native composition supplies an already admitted fresh verification guest;
portable tests explicitly supply trusted worlds. A record never supplies
executable argv, module names or filesystem paths. Checkpoints are verification
projections, never serialized implementation objects, executable state or scores.

Each sync starts a fresh replay world and replays the complete frozen prefix.
Reapplying inputs to this disposable reducer never resubmits actions to the live
source. Repeated sync of the same head is a verified no-op, with no second
checkpoint. A restore does not claim the source is currently live: only a
successful new source exchange establishes that. The public replica/snapshot
handles expose immutable checkpoint/status values, not their internal Engine or
source adapter; they provide no `act`, `head`, `page`, clock or publication route.
`Replica` does not implement `CommittedSource`.

This slice reconstructs exact prefix events and scalar engine progress for all
fourteen worlds. It does **not** serialize the legacy replica's private agent
views, standings, RNG, timer heap or rate-limit buckets. Open checkpoints require
no World calls beyond replay. Closed checkpoints additionally verify the already
sealed final document. Native service wiring and its acceptance evidence are a
separate integration gate, not a capability established by portable source mocks.

## Versioned bytes and bounds

Use C2's extracted `openswarm-json` strict parser (no duplicate keys, trailing
data, excessive nesting/nodes or non-finite numbers), followed by exact typed
fields with unknown fields and out-of-range field values refused. Documents and
record frames use `openswarm_proto::canonical`, UTF-8, followed by one LF; hashes
cover those exact bytes. SHA-256 values are 64 lowercase hex characters, without
a prefix. No new JSON parser or second input/event shape validator is introduced.

Hard caps match or tighten the legacy reader and C2: page and complete frame
192 KiB; configuration 1 MiB; final document 1 MiB; checkpoint 8 MiB; 1,024
checkpoints; 100,000 input frames; 1,000,000 event frames; all replica files
together 64 MiB, including pending publication. A frozen-head response containing
a final document is bounded by the 8 MiB checkpoint cap before parsing. A caller
may reduce caps, never remove them. Oversized evidence refuses recovery even if
another recording reader accepts larger records.

`Head` has exactly these fields:

```text
schema: "openswarm.replica-head.v1"
record_format: { name: "openswarm-run", version: 1 }
source_id: sha256
spec_sha256: sha256
config_sha256: sha256
world_sha256: sha256
through_t: nonnegative i64
inputs: { bytes: u64, count: u64, sha256: sha256 }
events: { bytes: u64, count: u64, sha256: sha256 }
materialized_sha256: sha256
```

Use `openswarm_record::format::RecordFormat`, require its current declaration,
and refuse a name/version mismatch. Source, spec, exact configuration bytes and
world digest are caller-pinned, never learned from the first network reply. The
nested Head binds every checkpoint to these same pins and recording format.

`through_t` is the last completed transition time on the same axis as `Input.t`,
at least the last input time and nondecreasing across accepted heads. Do not add
a duration-plus-60-seconds allowance. Arithmetic is checked, and Engine validates
the transition against the pinned configuration. Event times use the engine's
game-relative axis; compare them to `through_t - opened`, not directly to the
absolute input axis. A never-opened prefix has time zero. Replay advances only
to explicit `through_t`, never automatically to the deadline; this includes
timer-only progress. Empty streams have zero bytes/count and SHA-256 of empty
bytes. `head_sha256` hashes the complete canonical Head document; event/time
progress changes this identity even if the input count stays fixed.

`FrozenHead` contains exactly `head: Head` and `materialized: Projection`. Its
projection is a declaration to verify, not trusted state. `Projection` has exactly:

```text
state: "waiting" | "open" | "closed"
seq: u64
cursor: u64
now: nonnegative i64 (engine-relative time)
opened: null | nonnegative i64
next_timer: null | nonnegative i64
final: null | JSON final document
```

The scalar fields come only from pure Engine getters. Waiting/open projections
have `final: null`; closed projections carry the final document previously
produced and sealed through C7's explicit seal protocol. Projection creation must
not call `view`, `standings` or `final_state` on the live World. During verification,
a fresh replay reaches the frozen boundary, then a closed prefix invokes
`Engine::final_state()` exactly once and compares that document to `final` (and,
for a completed fixture/run, `final.json`). Failure or any additional input/event
during this final call refuses recovery. No final call occurs for an open prefix.
C7 owns the live seal call's transcript and the final-verdict transcript check;
C13 does not claim to reproduce unrelated live read calls. Both input and event
streams are compared in full for every checkpoint, regardless of projection.
The canonical projection digest must match `Head.materialized_sha256`.

`Page` has exactly `source_id`, `head_sha256`, `stream` (`inputs` or `events`),
`offset`, `next`, and raw bytes in the typed API. A transport uses a separately
bounded encoding. Offsets are byte offsets; `next = offset + data.len()`, data is
nonempty while `offset < Head.stream.bytes`, frames are complete and LF-terminated,
and a page never extends past the frozen head. A source may advance concurrently
but must serve that immutable prefix or refuse. No implicit retry or replacement
head is allowed within a sync.

`Checkpoint` has exactly:

```text
schema: "openswarm.replica-checkpoint.v1"
generation: u64 (starts at 1)
previous_sha256: null | sha256
recovery: "verified-prefix-replay"
head: Head
materialized: Projection
```

Its name is `checkpoint-<generation as 20 decimal digits>-<checkpoint sha256>.json`.
Generations and previous digests form a contiguous immutable local chain. Private
input/final evidence stays in mode-0600 files and never enters public diagnostics.

## Typed API seams and authoritative producer

Proposed public surface (names may change without changing this contract):

```rust,ignore
trait CommittedSource {
    fn head(&mut self, context: &Context) -> Result<FrozenHead, SourceError>;
    fn page(&mut self, request: &PageRequest, context: &Context)
        -> Result<Page, SourceError>;
}
trait FreshWorld {
    fn create(&mut self, context: &Context)
        -> Result<Box<dyn openswarm_engine::World>, WorldError>;
}
Replica::create(directory, pins, pinned_config, limits)
Replica::restore(directory, pins, pinned_config, fresh_world, context)
Replica::sync(&mut self, source, fresh_world, context) -> Result<Checkpoint, Error>
```

`Context` contains one absolute deadline and a caller-owned cancellation flag.
Check it before/after source/world exchanges, page append, replay operations and
publication barriers. Adapters enforce that same deadline on blocking transport
and world calls. Filesystem fsync cannot be forcibly cancelled; no wall-clock
completion claim covers a stuck kernel/filesystem. There are no detached tasks.
The caller owns bounded guest teardown after success, refusal or cancellation.
Each replay attempt needs a fresh admitted verifier; a guest already consumed by
C7's final-verdict replay is not silently reused or restarted. Unavailable fresh
verification capacity is a refusal.

**C2 prerequisite:** extract and export bounded pure byte validators as
`openswarm_record::strict::inputs(raw)` and `strict::events(raw, input_count)`.
The existing path-based replay functions delegate to these after safe file reads,
preserving current validation and errors. C13 may make this narrow extraction,
with focused record regression tests; the recovery crate does not ship until the
shared API exists. C13 adds only its tighter byte/count/canonical-byte bounds and
prefix replay orchestration, not copied field/sequence/time/identity validators.
Do not call completed-run replay that implicitly advances to the deadline, resolve
stored argv, or weaken C2's fallible input sink.

**C7 producer protocol:** the world server computes the scalar projection under
its serialized sequencer boundary after the current input, World calls and every
resulting event have received durable Witness ACKs. It submits an explicit
world-UID-only `checkpoint_complete` request containing the pins, `through_t`,
input/event counts and byte/digest declarations, and the projection. A closed
request uses the final document from the existing successful seal, with no new
live World call. Witness compares all declarations to its authoritative journals,
refuses pending calls, mismatched counters/pins, failed fsyncs or poisoned state,
and durably records the completed barrier before ACK. Only then may a read return
that Head. Witness does not own an Engine or compute the projection; the replica
independently verifies the producer's projection through replay. `head`/`page`
never acknowledge a write, advance a barrier, or add transcript entries. Source
crashes after journal ACKs but before `checkpoint_complete` leave that tail
unpublished; readers see the previous completed barrier or an explicit refusal.

**Native identity and ACL:** reuse the existing pairwise-distinct, nonroot
`ServiceRole::Observer` identity from `NativeRoleUids` as the optional read-only replica service;
C8 already reserves and charges this Observer service separately. This adds no
new implicit trusted UID. A dedicated Witness read socket admits that Observer
UID alone, using kernel peer credentials before parsing; the client likewise
checks the registered Witness UID. Its endpoint grants only `head` and `page`.
The Observer receives no world-write/`checkpoint_complete`/seal/verdict/lifecycle
capability or corresponding credential, and agent/admin identities inherit none
of this access. Observer HTTP/public snapshots must never expose private input,
final or checkpoint evidence. C7/C10 composition must prove these endpoint ACLs
and evidence separation before enabling this native adapter; if the existing
Observer cannot satisfy them, native replica remains disabled pending an explicit
separate role/reservation decision. Portable source mocks prove no native ACL.

## Files, publication and recovery

The caller provisions the parent. Creation makes a new mode-0700 replica
directory, opens it without symlinks, retains its descriptor, and uses only
descriptor-relative fixed filenames. Restore requires that directory and all
regular files to have the current replica UID; files are exactly mode 0600,
link count one, bounded, and no-follow. A descriptor-held exclusive nonblocking
lock on `.replica.lock` rejects another owner. Configuration and pinned identity
are published once; streams are `replica-inputs.jsonl` and `replica-events.jsonl`.
Unknown entries, malformed checkpoint names, symlinks, foreign ownership and
shorter-than-committed evidence refuse admission. Complete, fsynced initial
metadata and empty streams form generation-zero storage; an interrupted creation
without that complete metadata refuses admission rather than guessing identity.

Sync first verifies its accepted prefix, then appends only missing bounded pages,
enforcing aggregate disk budget before growth. Fsync both streams. A fresh replay
must match inputs, events and the declared projection before checkpoint creation.
Write a new mode-0600 pending file and fsync it; publish with rustix
`renameat_with(..., RenameFlags::NOREPLACE)` (Linux `RENAME_NOREPLACE`, macOS
`RENAME_EXCL`), then fsync the directory. Unsupported no-replace publication
refuses; there is no overwrite fallback. Only after the directory fsync return
success and update the accepted checkpoint. Creation also fsyncs the parent
entry. The legacy crash-after-link case becomes crash-after-no-replace-rename;
this protocol creates no transient hard link.

Any sync error/cancellation poisons the handle until close and explicit restore.
Failure after rename is an uncertain outcome, never success or automatic retry.
Restore validates every checkpoint's document/name/chain/pins and the latest
committed stream prefix, then replays and checks its projection **before any
truncation**. Only a private suffix past verified offsets and recognized owned
pending files may be discarded and fsynced. A corrupt committed prefix/checkpoint
is never repaired, skipped or replaced by an older checkpoint; refusal preserves
that evidence. Generation zero authorizes only removal of unpublished stream
suffixes after verifying the complete pinned initial metadata.

| Crash point | Restart outcome | Required injected test |
| --- | --- | --- |
| During append, before both stream fsyncs | Verify N, discard only suffixes after its offsets; never infer N+1. | `partial_append_restores_committed_prefix` |
| After both stream fsyncs, before checkpoint creation | Verify N, then truncate the unpublished durable tail. | `crash_after_stream_barriers` |
| Partial pending file, or after its fsync but before rename | Verify N before removing recognized pending data and stream tail. | `crash_after_pending_fsync` |
| After rename, before directory fsync | If N+1 survives, verify its complete chain/prefix/projection and accept it. If a power loss preserves only N, verify N and truncate its tail. Both are admissible; the interrupted caller was never told success. | `crash_after_rename_uses_verified_survivor` |
| After directory fsync, before the success reply | Restore N+1; syncing that same head creates no duplicate checkpoint/action. | `lost_publication_reply_is_idempotent_after_restore` |
| During restore truncation, including between streams or before fsync | Committed prefix stays untouched. Next restore verifies it again, then repeats only tail truncation. | `interrupted_restore_preserves_committed_prefix` |
| Corrupt committed evidence at any stage | Refuse without truncation, fallback or checkpoint replacement. | `committed_corruption_is_unchanged` |

Here N may be generation zero only with complete initial metadata. A gap or
malformed published checkpoint is corruption, not evidence of the valid N case.
Inject failures at actual filesystem barriers. Tests simulate both admissible
post-rename directory survivors; a process-level test alone cannot claim to
simulate storage power loss.

Errors distinguish format, foreign identity, bounds, source unavailable, replay
mismatch, unsafe storage, durability/uncertain publication, cancellation, deadline
and poisoned handle. Debug/error text contains operations and safe metadata, not
private frames/final values or world error payloads.

## Required focused evidence

Port `tests/test_replication.py` behavior: restart/idempotent sync without duplicate
accepted actions; all fourteen caller-supplied Worlds; timer-only advancement;
corrupt inputs/events/checkpoints unchanged; foreign source/spec/config/world and
record-format refusal; unpublished source tails invisible; bad page boundaries,
digests, events and projection; bounded multi-page offsets; source loss;
exclusive owner; malformed checkpoint chains/names; source append during a
frozen fetch; and cancellation requiring restore. Apply the matrix above rather
than treating a single happy restart as crash evidence. Test hard links, symlinks,
foreign/wide modes and retained directory descriptors.

For **every input cut point of `tests/fixtures/lab-market-8`**, capture the full
reference replay's event prefix at that completed transition, then replay only
that input prefix into a fresh World and explicitly advance to the same
`through_t`. Require byte-identical events to the full replay's captured prefix,
including selected timer-only cuts. Capture event offsets at the transition;
filtering solely by sequence number can accidentally include later timer events.
The closed cut additionally requires `Projection.final == final.json`. Across
all fourteen fixtures, check the deliberately bounded projection above, not an
unimplemented claim of legacy private-view serialization.

Compile-fail API tests demonstrate `act`, `head` and `page` cannot be invoked
through a replica/read-only snapshot handle; a counting fake source proves sync
uses only the two read methods and never forwards actions. Native integration
must separately refuse those write/seal/verdict requests from the Observer UID
before parsing and prove private evidence is absent from public observer output.
Native guest admission, source authentication and M8 distributed tests remain
with their owning integration lanes.
