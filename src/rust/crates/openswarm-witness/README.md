# openswarm-witness

The independent history and replay-verification service of a native run: `ServiceRole::Witness`,
`src/docs/RUST_WORLD_GUESTS.md` §3d and §3e(iv) at rust-world-guests `6b2c23f` (independently
approved) with the integrator's rulings (no Witness secret; evidence = the helper's real
`openswarm_lifecycle::store::Receipt` files; the ack digest `openswarm_world::access::WitnessJournal`
checks; observer `head`/`page`; world-UID `checkpoint_complete`; 1 MiB + envelope record frames;
`clock.epochMs` only in the first `input` envelope; own socket paths, never passed descriptors).
`src/docs/RUST_SERVICE_COMPOSITION.md` names the role.

The world server applies nothing the Witness has not fsynced and acknowledged exactly; the Witness
verifies a fresh replay over the relayed replay guest and publishes the only accepted score,
`world-verdict.json`, once root's immutable receipts prove both guests were registered, distinct
and stopped completely. It holds no HMAC key and signs nothing: authentication is the root-owned
registration, kernel peer credentials on every socket, and the bound digests in its record.

## Protocol `openswarm.witness.v1` (`src/proto.rs`)

Four-byte big-endian length prefix, one strict JSON object (`openswarm_json::object`: duplicate and
unknown fields, trailing data, nesting over 64 and more than 1e6 values refused) carrying
`"protocol":"openswarm.witness.v1"` beside its `verb` (request) or `reply`. One request per
connection; the peer UID is checked (`openswarm_service_auth::authorize`) before the prefix is read;
initial, read and write deadlines 5 s. Record payloads (`input`, `event`) are typed through the
record structs and refused if the record would drop a field. Replies are canonical JSON.

| Verb | Caller | Request bound (full frame) | Reply, after fsync | Reply bound |
| --- | --- | --- | --- | --- |
| `input` `{seq, input, epoch_ms?}` | world | 1 MiB + 4 KiB; `seq` = previous + 1; `epoch_ms` only with `seq` 1, outside every digest | `input_ack {seq, digest}` — `sha256:<hex>` of canonical(input) + LF, the fsynced line | 16 KiB |
| `begin` `{call, seq, op, request_sha256, request}` | world | 1 MiB + 4 KiB; `call` = previous + 1; no call pending; `seq` ≤ inputs; `request_sha256` = hex sha256 of canonical(request); call 1 is `hello` with `request.config` == canonical(`expand`(pinned config)) | `begin_ack {call, request_sha256}` | 16 KiB |
| `complete` `{call, answer_sha256, effects_sha256, effects}` | world | 4 KiB; the pending call; `effects` ≤ 1000 | `complete_ack {call, answer_sha256, effects_sha256}` after the transcript line is fsynced | 16 KiB |
| `event` `{n, seq, event}` | world | 1 MiB + 4 KiB; `n` = previous + 1; `seq` the event's recorded input; no per-input count (C2's 1e6 events / 64 MiB record caps) | `event_ack {n, event_sha256}` — `sha256:<hex>` of the fsynced line | 16 KiB |
| `checkpoint_complete` (C13 `FrozenHead`: `head` + `materialized`) | world | 1 MiB + 64 KiB; no call pending; pins, counts, bytes, digests and projection compared with the journals | `barrier_ack {through_t, inputs, events, head_sha256}` after the barrier is published | 16 KiB |
| `seal` `{final, close_reason}` | world | 1 MiB + 4 KiB; `final.state == "closed"`, `final.closeReason == close_reason`, counts equal the journals | `sealed {inputs, events, calls, inputs_sha256, events_sha256, final_sha256}` | 16 KiB |
| `status {}` | coordinator | 4 KiB | `status {state, why?/match?, inputs, events, calls}` | 16 KiB |
| `verdict {}` | coordinator | 4 KiB | `verdict {...}`, `pending {state}` or `refused {why}`; re-reads evidence only | 16 KiB |
| `head {}` | observer | 4 KiB | `head` = the last completed barrier's `FrozenHead`, or `refused` | 1 MiB + 64 KiB |
| `page {stream, offset, max_bytes}` | observer | 4 KiB | `page {stream, head_sha256, offset, next, data}`: complete LF frames of the committed prefix up to the barrier, ≤ 192 KiB | 192 KiB + 4 KiB |

Any refusal of a world verb by an authenticated world caller (an ordering, shape, state or storage
fault) answers `refused {why}` and poisons the Witness: every later world verb is `refused {why:
"poisoned: ..."}`; a world frame after `seal` poisons from `sealed`/`replayed` too. `status`,
`verdict`, `head` and `page` never mutate and never poison, and a route refusal (a verb its socket
does not grant) is transport-level and never poisons either. Events are non-decreasing in `seq`.
`world-transcript.jsonl` carries `effects` (the count) beyond the ADR's field list. The read verbs
are answered from `state::Snapshot` (a `tokio::sync::watch` the state machine publishes after
every change), so they stay answerable while a replay holds the state machine.

## State machine (`src/state.rs`)

`recording → sealed → replaying → replayed {match} → accepted | failed {why}`; `poisoned {why}`
from any world-verb refusal. `verdict` is `pending {state}` until `replayed {match: true}` and both
guests' stop receipts verify (`survivors: 0`, `State::Stopped` with a complete `HostReadback`); a
guest stopped before its `survivors` fact is `refused` ("guest facts incomplete") and a stopped
guest with `survivors: N > 0` is `failed {why: "survivors N for <role>"}`, both terminal once that
guest's stop receipt is present (a chain still in progress stays `pending`); a mismatch is `failed`
with `RecordError::Mismatch` in `replay.json`, and stays `failed` with the first mismatch in `why`
when `replay.json` itself cannot be published (a storage fault while reporting a failure never
leaves the Witness `replaying`).

FOLLOW-UP (evidence): a guest whose chain ends in a terminal status that is not a complete stop
(`State::Failed`, or `Stopped` with an incomplete readback, without `EvidenceIncomplete`) keeps the
verdict `pending`: `GuestFacts` (frozen) carries no terminal-state field, so `state.rs` cannot tell
"not stopped yet" from "never stopped". The evidence reader should expose it (or count it as a
retained host fault) so the verdict becomes `failed {why: "guest <role> not stopped"}`.

## Route ACL

| Socket | Kernel peer | Verbs |
| --- | --- | --- |
| `witness-world.sock` | registered world UID | `input`, `begin`, `complete`, `event`, `checkpoint_complete`, `seal` |
| `witness-coordinator.sock` | registered coordinator UID (capacity reserved before any world frame is parsed) | `status`, `verdict` |
| `witness-observer.sock` | registered observer UID | `head`, `page` (private replica bytes for that UID only; never forwarded) |
| `world-replay.sock` (slot) | root helper relay (`ExpectedPeer::native_helper`) | the one replay guest stream; no verb |

Budgets: 5 + 1 + 1 + 1 = 8 connections (`WitnessListeners::in_dir`). Development profile: every peer
is the current UID (`Peers::development_current`), contract tests only.

## On disk (`openswarm-run/1`)

`config.json` (pinned config + `recordFormat`, canonical, one line), `inputs.jsonl`, `events.jsonl`,
`world-transcript.jsonl` (`{call, seq, op, request_sha256, answer_sha256, effects_sha256, effects}`
per completed call), `checkpoints/barrier-NNNNNN.json` (each charged twice its canonical line against
`journal::MAX_RECORD_BYTES`, the published file plus its pending copy; refused exactly when the
charge would pass the budget), `final.json` (at `seal`), `replay.json` and
`world-verdict.json` (`openswarm.world-verdict.v1`: `{schema, match, inputs_sha256, events_sha256,
final_sha256, world_sha256, spec_sha256, live {handle, recipe, survivors, stop_receipt_sha256},
replay {...}, first_mismatch?}`) at `accepted`. Lines are canonical JSON + LF (the lab fixtures'
form; the development `FileInputLog` writes serde field order, which the strict readers also accept),
so the input ack digest is over exactly the fsynced line, as `WitnessJournal` requires.

## Evidence checklist (`src/evidence.rs`, real `openswarm_lifecycle` types)

`receipts/` opened relative to the registered evidence descriptor (`O_DIRECTORY | O_NOFOLLOW`), uid 0,
gid witness, mode 0750; each `event-%012d.json` opened `O_RDONLY | O_NOFOLLOW | O_NONBLOCK`, judged on
its descriptor: regular, uid 0, gid witness, mode 0440, one link, ≤ 128 KiB; strict JSON then the
typed `Receipt`; `protocol == "openswarm.lifecycle.receipt.v1"`, `run`, `config` (the registered
helper digest), `sequence` contiguous from 0, per handle constant `request_id`/`recipe`/`role`; the
startup readback only on the first startup receipt with `store::startup_digest(startup) ==
status.startup`, later statuses retaining the digest; exactly one `LiveWorld` and one `ReplayWorld`
with distinct handles on the registered recipes; facts per handle `Facts {v: 2}`, `Launches`,
`Ready` before call 1, the mirrored `Fact::World` (`bundle_sha256` empty for a built-in world or the
registered bundle document digest, `python` the registered interpreter executable digest,
`sdk_sha256` the registered SDK pin), `Done`, `Survivors {n: 0}`; `State::Stopped` with
`HostReadback::complete()` (`uid_processes_gone` included) for both before a verdict; any retained
host fault (a second relay connection, a cancelled VM) refuses a clean verdict. Coordinator JSON
never establishes authenticity.

## Replay (`src/replay.rs`)

The Witness starts nothing. After `seal` the coordinator `START`s the replay recipe; the relayed
connection arrives on the slot the Witness owns, peer = the root helper. `Witness::run_replay`
re-reads the evidence (replay guest `ready`, both guests registered, distinct, verified), builds a
fresh `Engine` over the pinned config and `replay::StreamWorld` (the smallest line-world over one
`UnixStream`; to move to `openswarm-world-transport` as `LineWorld<StreamCarrier>`), feeds
`openswarm_record::strict::inputs(inputs.jsonl)`, compares with `openswarm_engine::compare` byte for
byte against `strict::events` and `final.json`, records `replayed {match}` and closes the stream.
The coordinator drains and `STOP`s both guests in the 3b order; `verdict` then publishes.

## Composition (C9)

`openswarm-witness` depends on `openswarm-world` (it implements `access::WitnessInputLog`) and on
`openswarm-world-guest` (it implements `WitnessExchange`); no world or guest crate imports it. The binary (`src/bin/openswarm-witness.rs`) runs as the Witness UID and
binds its own four socket paths (no passed descriptors, no socket activation: `SO_PEERCRED` reports
the binder). The composition constructs `client::WitnessClient` and hands it to the world server as
`Box<dyn WitnessInputLog>` and, for `begin`/`complete`/`event`/`seal`, as the guest crate's exchange
trait object (`WitnessClient` implements `openswarm_world_guest::WitnessExchange` directly; no
adapter). Inputs the binary needs from the root deployment descriptor: the role UIDs (`NativeRoleUids`), the pinned engine
config bytes and spec digest (`PinnedConfig`), the run id, helper config digest, live/replay recipe
digests, world/bundle/SDK/interpreter digests and witness gid (`Registration`), the run directory,
the evidence directory and the socket directory.

FOLLOW-UP (composition): the role UIDs arrive by flag (`--role-uids`, from the deployment
descriptor) while the Witness group arrives in the root-published registration (`witness_gid`), so
the two halves of the Witness identity have different provenance; C9 should source both from the
same root document (or have the registration carry the UIDs) so one cannot drift from the other.
Behaviour is unchanged here.

## Interfaces that must change (not in this crate's paths)

- `openswarm-world-transport`: no `LineWorld<C>`/`StreamCarrier` at base `4fa31f1`; `replay::StreamWorld`
  duplicates the process transport's answer/effect checks until the split lands.
- `openswarm-proto`/`openswarm-lifecycle`: `Fact::World` and its mirror into `RootFact` are not at
  this base (C6 `c34aef7`, helper follow-up); the evidence reader binds the world fact once they land.
- `openswarm-recovery` (`CommittedSource`, `Head`, `Page`, `Projection`) is canonical at `d096735`
  but not in this lane; `proto::{Head, Projection, FrozenHead, Extent}` mirror its wire shape field
  for field and should be replaced by its types when cherry-picked.
- `openswarm-world::run_profile` inserts `clock` into the engine config unconditionally (lib.rs:165);
  natively the pinned config and `hello` must stay byte-identical (root/C7).
- `openswarm-record::world::WorldRecord` is `deny_unknown_fields` without the guest profile
  (`via: "guest"`, `kind`, digests, `recipe {live, replay}`, no `argv`): C7's `Kind::Guest`.
- `Cargo.lock` gained the `openswarm-witness` package entry (the crate is picked up by the
  `crates/*` workspace glob).

## Checks

```sh
CARGO_TARGET_DIR=<lane>/.build/target cargo clippy --offline -p openswarm-witness --all-targets -- -D warnings
CARGO_TARGET_DIR=<lane>/.build/target cargo test --offline -p openswarm-witness
```

The native matrix (real distinct UIDs, root receipts) is `#[ignore]` and fails, never passes,
without the Linux root fixture.

## Running the Witness (`openswarm-witness`)

## Running the Witness (`openswarm-witness`)

The Witness is a standalone service that binds its own Unix sockets as the Witness UID (no passed
descriptors, no socket activation), prints one ready line, serves until `SIGTERM`/`SIGINT`, shuts
down bounded and exits non-zero unless the run was accepted. Every flag has an
`OPENSWARM_WITNESS_*` environment fallback (the flag wins); `openswarm-witness --help` prints the
same contract.

```
openswarm-witness --profile native|development \
    --run-id <id> --run-dir <abs dir> --evidence-dir <abs dir> --registration <abs file> \
    ( --socket-dir <abs dir>
    | --world-socket <abs> --coordinator-socket <abs> --observer-socket <abs> --replay-socket <abs> ) \
    [--role-uids coordinator=U,edge=U,world=U,gateway=U,witness=U,observer=U]   # native: required
    [--world-group G --coordinator-group G --observer-group G]                     # native: required
    [--shutdown-bound <secs>=10] [--log text|json]
```

| Flag | Env | Meaning |
| --- | --- | --- |
| `--profile` | `OPENSWARM_WITNESS_PROFILE` | `native` (Linux, registered identities) or `development` (the current UID everywhere). Neither upgrades into the other. |
| `--run-id` | `OPENSWARM_WITNESS_RUN_ID` | Must equal the registration's `run`. |
| `--run-dir` | `OPENSWARM_WITNESS_RUN_DIR` | The record directory (`config.json`, `inputs.jsonl`, `events.jsonl`, `world-transcript.jsonl`, `checkpoints/`, `final.json`, `replay.json`, `world-verdict.json`); writable only by the Witness UID. |
| `--evidence-dir` | `OPENSWARM_WITNESS_EVIDENCE_DIR` | The directory holding `receipts/`. A path, opened once by the Witness (`O_DIRECTORY|O_NOFOLLOW`); natively verified through root-owned ancestors, root-owned, mode `0750` or `0710`, group = the registration's `witness_gid`. |
| `--registration` | `OPENSWARM_WITNESS_REGISTRATION` | The registration document (below). Natively read through the sealed public-descriptor reader (root:root `0444`, root-owned ancestors); in development a plain bounded file. |
| `--socket-dir` | `OPENSWARM_WITNESS_SOCKET_DIR` | The four sockets are `D/witness-world.sock`, `D/witness-coordinator.sock`, `D/witness-observer.sock`, `D/world-replay.sock` (`WitnessListeners::in_dir`). |
| `--world-socket` … `--replay-socket` | `OPENSWARM_WITNESS_{WORLD,COORDINATOR,OBSERVER,REPLAY}_SOCKET` | One socket per endpoint directory (C9's layout `/run/openswarm/<R>/<endpoint>/<endpoint>.sock`). Any path; the role is fixed by the flag. All four or none; combined with `--socket-dir` → exit 2. |
| `--role-uids` | `OPENSWARM_WITNESS_ROLE_UIDS` | All six roles, pairwise distinct, non-root (`NativeRoleUids`). The process must run as the `witness` UID. Refused in development. |
| `--world-group`, `--coordinator-group`, `--observer-group` | `OPENSWARM_WITNESS_{WORLD,COORDINATOR,OBSERVER}_GROUP` | The endpoint group of each role socket (`0660`, caller role = member). The replay slot is `0600` (root connects regardless). Refused in development. |
| `--shutdown-bound` | `OPENSWARM_WITNESS_SHUTDOWN_BOUND_SECS` | How long in-flight requests may finish at shutdown (default 10). |
| `--log` | `OPENSWARM_WITNESS_LOG` | `text` or `json` on stderr; `RUST_LOG` filters. |

**Sockets.** Natively each socket's parent directory is verified (`TrustedDir::native` for the
Witness UID: owned by it, no group-write or other bits) and the socket is bound through the retained
parent descriptor. Beside each socket the Witness creates `<name>.lock` (the instance lock; never
unlinked) and refuses to replace a live listener. On exit it unlinks only the socket inode it
created. Peers: world socket = World UID, coordinator socket = Coordinator UID, observer socket =
Observer UID, replay slot = the root helper relay (`ExpectedPeer::native_helper()`). Budgets: world
5, coordinator 1 (reserved: a stalled world connection can never take it), observer 1, replay slot
one connection ever (a second is closed unread and counted). The permit is taken before `accept`, so
excess connections wait in the kernel backlog.

**Order of checks on one connection:** peer UID (nothing read or written on a mismatch) → one frame
within the listener's bound and the 5 s deadline → route ACL on the verb alone, before the body is
typed → `decode_request` (strict JSON, the verb's own bound) → `Witness::handle` off the executor →
one reply within the deadline → close.

**Registration document** (`openswarm.witness-registration.v1`, one strict JSON object, at most
1 MiB + 64 KiB, published by root, never by the coordinator):

```json
{"schema":"openswarm.witness-registration.v1","spec_sha256":"<64 hex>","engine_config":{},
 "run":"<id>","helper_config":"<64 hex>","live_recipe":"<64 hex>","replay_recipe":"<64 hex>",
 "agent_recipes":["<64 hex>",...],
 "world_sha256":"<64 hex>","bundle_sha256":"<64 hex>"|null,"sdk_sha256":"<64 hex>",
 "python_sha256":"<64 hex>","witness_gid":<u32>}
```

Every digest, `python_sha256` included, is exactly 64 lowercase hex characters (exit 2 otherwise).
`bundle_sha256: null` is a registered built-in world. `agent_recipes` (required, may be `[]`) is
every registered agent recipe digest, one per agent guest, distinct, never `live_recipe` or
`replay_recipe` (which must differ). The helper's
receipt chain is shared by every guest it owns: a row whose recipe is live or replay is a world
row, one in `agent_recipes` is an agent row (role `agent` only; agent facts parsed by their own
rules, no world launch fact demanded, launches before ready and survivors, snapshot facts refused
(cold guests only), runner and scoring content ignored, never projected into the world verdict); anything else is refused,
as is a role that does not match its recipe class, a second handle on any recipe and more than
`agent_recipes.len() + 2` distinct handles. It becomes `PinnedConfig::new(spec_sha256,
engine_config)` and `Registration`.

**Ready line** (stdout, once every socket is bound; C9 starts the world server after it):

```json
{"schema":"openswarm.witness-ready.v1","run":"<id>","profile":"native","world":"<path>",
 "coordinator":"<path>","observer":"<path>","replay_slot":"<path>"}
```

**Shutdown.** `SIGTERM` or `SIGINT`: stop accepting (accept loops joined), in-flight requests finish
within `--shutdown-bound`, the replay stream is shut so a running replay returns, the rest are
aborted and joined, sockets unlinked. The final state read takes the Witness lock within what is
left of the same bound; if it is still held then, the reason is logged and the exit is `1`.

**Exit codes.** `0` the run was accepted (verdict published). `1` shut down before acceptance
(recording, sealed, replaying, replayed, failed or poisoned; the state and the shutdown report are
logged). `2` configuration refused before anything was bound (usage, profile/flag mismatch,
registration unreadable/invalid/`run` mismatch, role map invalid, not the Witness UID, evidence or
socket directory failing verification). `3` a listener could not be bound (lock held, live
listener, bind/chmod/chown error). `4` runtime failure (runtime build, signal handler, stdout).

**Client side (C9).** The world server constructs only
`openswarm_witness::client::WitnessClient::new(<world socket>, roles.expected(ServiceRole::Witness)?)`:
one connection per request through `connect_checked`, 4-byte big-endian prefix + strict JSON
`openswarm.witness.v1`, no HTTP; it implements `openswarm_world::access::WitnessInputLog` (for
`WitnessRegistration::Registered`) and `openswarm_world_guest::WitnessExchange`
(begin/complete/event/seal). The
coordinator uses the same type against the coordinator socket for `status`/`verdict`. The
ReplayWorld recipe's upstream socket is the replay slot (`world-replay.sock`), owned by the Witness
UID; its single connection must come from the root helper relay.
