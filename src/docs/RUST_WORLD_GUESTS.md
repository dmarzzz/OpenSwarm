# Rust world guests: isolating world code in dedicated microVMs (M4)

Status: proposed, revision 3 (slice C7, ADR only; no code in this slice). Base `72328b3`. Revision 3 applies the
integrator's seven rulings and two blockers (mailbox 21:11:38Z), the C6 world-role seam (21:12:25Z), the helper receipt
API (21:21:45Z), typed startup readback (21:39:05Z), C13's checkpoint barrier (21:43:40Z), the Witness ACK seam and the
guest `WorldSource` ruling (21:48:58Z), the rev-2 reviewer's event-frame blocker and root's five rev-3 corrections
(ownership, frame bounds, checkpoint bounds, clock epoch, helper types). For the M4 section of
[RUST_MIGRATION.md](RUST_MIGRATION.md); binds to [RUST_LIFECYCLE.md](RUST_LIFECYCLE.md), [RUST_GUEST.md](RUST_GUEST.md),
`RUST_SERVICE_COMPOSITION.md` (root's, naming the **Witness**), `openswarm-service-auth` and
[RUST_RECORDING.md](RUST_RECORDING.md). The Witness service (`openswarm-witness`) is owned exclusively by the Witness
lane (rust-replay, `codex/rust-witness`, base `2567b82`): section 3d is the contract C7 consumes from it, not a crate C7
writes. Claims are verified in code at the pins of section 8 unless marked "inferred". Nothing here is a native result.

**Helper `Recipe` additions, as the helper author is implementing them (verbatim; detail in 3e(i)):**
`Recipe.bundle: Option<Artifact>` (agent and built-in world: `None`; custom world drive max 4 MiB, read-only private
verified copy); `Recipe.upstream_port: u32` constrained to exactly `4000` for `Agent` and `4002` for
`LiveWorld`/`ReplayWorld`; `Recipe.single_connection: bool` constrained `false` for `Agent`, `true` for both world
roles; `Settings.role` must be exactly `agent` / `world` / `world-replay`. The bundle file is immutable root
registration, never runtime argv/path authority. `Recipe` is `deny_unknown_fields`, so the three new fields are
mandatory on every recipe and every `RecipeDigest` changes (pre-release; acceptable). `Config::validate`
(`config.rs:186-222` at `3a8afcb`) changes in three places: the `role != Agent` bail (`:188-190`) is removed; the
settings allowlist `openswarm_sandbox::SETTINGS` (`lib.rs:110-124`) is expanded with `role`, `world`, `bundle_sha256`,
`sdk_sha256`, `python_sha256`, `cpu_quota`, `tmp_mib`, `headroom_mib`, `output_cap_kib`, `cpu_s`, `facts_v`,
`facts_budget`, with `settings.world` XOR `settings.bundle_sha256` for world roles; and the admitted profile is
`openswarm_admission::limits_for(World)` = 1 vCPU / 512 MiB (`:210-222`), with the admitted world's `disk.host_files`
including `name: "bundle"`, `cap_bytes >=` the staged drive bytes. The existing `upstream: SocketSlot { path, uid }`,
`launches_digest`, receipts and `HostReadback` are used as they are; no arbitrary relay port, reconnect, or new verb.

## 1. Scope and non-goals

Scope: how an arbitrary world (a Python bundle, or a pinned built-in world) runs inside two dedicated no-NIC Firecracker
guests, one live and one fresh for replay; bundle packaging, hashing and placement; the engine's world calls across the
guest boundary with bounds; the Witness contract, whose durable acknowledgment precedes every observable effect and whose
verdict is the only accepted score; and the exact interfaces this needs from the helper, the transport crate, the record
crate, the guest init (C6), the world crate (C10) and the composition (C9). Non-goals: lab enrolment and export of
bundles; CLI composition (root; 3e names call sites only); rewriting the fourteen worlds (C5); service UIDs, systemd
units, the helper wire protocol (M3); snapshots, capacity admission, orphan recovery (M5, C11, C13). `process`, `docker`
and `openswarm world --program` remain unsandboxed development profiles; the native profile refuses
`WorldSource::Program` outright (`openswarm-world/src/lib.rs` `run_native`, canonical `c879eaf`).

## 2. Threat model for world code

World code is untrusted the moment it is imported. The engine trusts nothing a world program says
(`openswarm-engine/src/program.rs`: every answer and effect checked against `openswarm_proto::world_limits`, all effects
checked before any is applied). Today the program is a host child from `world.json`'s `argv`
(`crates/openswarm-world/src/lib.rs:131-139`), so a hostile world runs on the host and a recording can name a command.

| A malicious or buggy world attempts | Invariant that defeats it |
| --- | --- |
| Read host files, environment, secrets, the record | Its own kernel; read-only root drive with only the pinned image; bundle a second read-only drive; no host path, mount or socket but one vsock stream (3c). Provider keys never enter a guest. |
| Execute a host command (directly or via a recording) | No argv from a bundle or recording reaches the host: a guest `world.json` carries digests; the replayer resolves a registered deployment (3e); the helper takes no argv/path/env; `Program` is refused natively. |
| Forge root facts (probes, `survivors`, cleanup, its digest) | Facts come only from root `swarm-init` over vsock 4001 (host CID only, `swarm-init/src/main.rs:137-148`); stdout is the protocol stream, stderr a capped log, neither a fact; the Witness reads root receipts, never coordinator JSON (3d). |
| Open a second vsock stream | World-tree seccomp allows `socket` only for `AF_UNIX`/`AF_INET`/`AF_INET6` (RUST_GUEST.md §5), probed by `agent/no-vsock`; under `single_connection` a second authenticated VMM connection is closed unread, the VM cancelled before any storage, a retained root `HostFault`/log event emitted, the watcher owned after `Survivors` (3c); only init dials; the program holds fds 0-2. |
| Keep children after teardown | One root episode cgroup with `cgroup.kill` and emptiness proof (RUST_GUEST.md §3), cohort kill and `survivors`; host STOP kills the VMM and reads back nothing of the jail uid (`firecracker.rs:664-745`). Death is proven by the host. |
| Diverge between live and replay (clock, `os.urandom`, hash order, `/proc`) | A guest has all of these. The fresh replay guest gets the same sealed inputs; any differing event or final byte fails the run (3d). Replay detects observed divergence; it does not make Python deterministic. |
| Oversized, stalled, malformed, out-of-order answers; effects from a read | Line 256 KiB (`MAX_ANSWER`), call 5 s, `hello` 30 s, one unread line, strict shape per op, effects ≤ 1000, wake ≤ 64, data ≤ 8 KiB, view/final ≤ 64 KiB, stub ≤ 2 KiB: a violation fails the world, nothing partial applied (3c). |
| Exhaust the host | Recipe `cpu.max` over a bounded lifetime, `memory.max` with `oom.group`, `pids.max`, no writable disk but sized tmpfs, stderr drained under a byte budget (3b). |
| Influence the Witness or the verdict | Only the Witness writes the record; it accepts a score only from its own replay verdict over root receipts it reads itself (3d). The world path holds no handle, no Witness write, no replay slot; the Witness starts nothing. |
| Cross-talk between live and replay | Distinct recipes, jail uids, cgroups, netns, vsock and slot sockets; nothing shared but read-only drives; the Witness refuses evidence whose handles are not two distinct registered roles. |
| Replace the SDK, interpreter or stdlib from the bundle | Bundle last on `sys.path`; interpreter and SDK root-owned on the read-only root drive; `python -IB` (3a). |

## 3. Design

### 3a. Bundle: format, strict decoding, registration

Format: legacy `openswarm.world-bundle.v1` unchanged (`src/openswarm/guestworld/bundle.py`): one canonical JSON document
`{"schema", "manifest": {"name", "entry", "api": 1}, "files": {<name>.py: <source>}}`, sorted keys, no spaces, ASCII
escapes, ≤ 512 KiB, 1..32 flat files `[A-Za-z_][A-Za-z_0-9]{0,47}\.py` of ≤ 64 KiB UTF-8 without NUL, `name`
`[a-z][a-z0-9-]{2,39}`, `entry` `module:Class` with the module among the files; identity = SHA-256 of the bytes. Legacy
`world-pack` fixtures pack to the same bytes. No tar, zip, dependency install or data file.

Decoding uses the one strict parser, the leaf crate `openswarm-json` (`parse`, `object`, `MAX_DEPTH` 64, `MAX_NODES`
1,000,000, `duplicate key "<k>"`, trailing data refused, finite numbers; C2 moved it at rust-replay `1ff89ae`,
re-exported as `openswarm_record::strict::{parse, object}`), then `canonical(value) == bytes`, the manifest/file rules
and the digest, in the new leaf crate `openswarm-bundle` (C7) depending on `openswarm-json` only. Host and `swarm-init`
share it; no second parser; the guest never depends on `openswarm-record`. Packing (`openswarm world-pack DIR --name N
--entry M:C --output bundle.json`; CLI wiring root's) ports `bundle.pack`: `O_DIRECTORY|O_NOFOLLOW` directory fd,
children `O_NOFOLLOW|O_NONBLOCK`, `fstat` regular with link count one and size ≤ 64 KiB, read fully and size-compared,
decoded as UTF-8, never imported; validated before being written `O_EXCL`. Built-in worlds (`market`, `commons`, `echo`,
the fourteen ported worlds) have no bundle: their code is the SDK wheel in the image; identity = image digest + name.

Registration (ruling 2): every changed bundle is a new immutable root registration. Superseded in part by
[WORLD_DRIVES.md](WORLD_DRIVES.md) (WORLD_UX slice 3): the drive is now a per-run raw blob, not ext4 and not a kit
artifact; swarm-init hashes the whole device against `drive_sha256` before decoding. The original text follows. The privileged installation step
(`RUST_SERVICE_COMPOSITION.md` "Registered deployment") builds a 4 MiB read-only ext4 drive holding `bundle.json`
(`mkfs.ext4 -d`, fixed UUID and time as `scripts/build-rootfs.sh`), registers it as a helper `config::Artifact { file,
sha256, max_bytes }` and pins drive digest and bundle sha256 in both world recipes. There is no `world-install` verb and
no dynamic world-install authority from the coordinator: it selects a registered deployment, nothing else. `vm.json`
gains the second drive (`drive_id: bundle`, `is_read_only: true`); C6's world role mounts it, verifies with
`openswarm_bundle::verify(bytes, expected_sha256)` against the kernel-command-line setting `openswarm.bundle_sha256`,
unpacks to a root-owned 0555 tmpfs `/run/world/src` and emits `Fact::World`; a mismatch is `done: bundle digest
differs`, no program starts.

Interpreter: CPython 3.12.13 (`src/rust/.python-version`): `py_printable.rs` is generated from 3.12's Unicode table and
the engine reproduces CPython's `repr` escapes in recorded reasons (SPEC §3.5). Launch: `python3.12 -IB -m
openswarm.host --bundle /run/world/src M:C` (built-in: `... openswarm.host <name>`); `-I` is what the parity test runs
the market world with (`openswarm-world-transport/tests/parity.rs:58` at `fc2f51c`). Since 2026-10-14 (WORLD_UX slice 1)
the guests run `-sPB` with `PYTHONHASHSEED=0` instead (`-I` implies `-E`, which ignores the variable; init builds the
whole environment, so nothing else from it reaches Python): live and replay hash alike, and `openswarm play` plays
every world under two seeds so a world keyed on set/`str`-hash order fails there before a run; `det.Rng` is the supported randomness. `host.py`
gains `--bundle DIR`, appending `DIR` last on `sys.path` (today `host.py:36-55` touches `sys.path` not at all).

### 3b. Guests: two roles, ownership, the budget, the teardown order

Per secure run there are two world guests, `world-live` and `world-replay`: Firecracker microVMs under the jailer
exactly as agent guests (`firecracker.rs`: chroot, own uid/gid under the uids lock, empty netns, cgroup v2 leaf, VMM
seccomp, no `network-interfaces`, read-only root drive, `BOOT_ARGS` plus `openswarm.*` settings; start readback
`:595-662`). Helper roles `Role::LiveWorld` / `Role::ReplayWorld` (`openswarm-lifecycle/src/protocol.rs:70-77`), jail
ids `os-<run>-world-live` / `-world-replay`, hence distinct uids, cgroups, netns, `v.sock` and slot sockets. Inside:
root `swarm-init` (PID 1) and the program as uid 1000 (`world`). No runner, forwarder, control channel or edge. Lifetime
one run; a second `hello` is refused by the SDK host.

Ownership, exactly (ruling 3). **C6** owns the guest init and the world-role seam, `guest/swarm-init/src/world.rs` and
the `role`/settings/launch/facts changes, exactly as handed over in the mailbox message "C6 builder — world role seam"
(21:12:25Z): role selection, bundle mount and verification, `Fact::World`, the `world-host` launch row with stdio on the
single relayed vsock 4002 connection, the role's probe set plus `agent/no-vsock`, one episode cgroup, stderr budget with
overflow fact, bounded shutdown on EOF. That text is the seam; it is not duplicated here. C6 has landed the proto at
rust-guest `c34aef7`: `openswarm_proto::VSOCK_WORLD_PORT: u32 = 4002` and `Fact::World { bundle_sha256: String, python:
String, sdk_sha256: String }` with its strict field allowlist and the `run.rs` arm (ruling 6); `python` is the
interpreter identity C6 emits from the `world-host` row (the pinned executable digest), which the recipe's
`python_sha256` and the image provenance (3f) must equal; the helper's `RootFact` and the Witness use that one schema.
`Fact::World.bundle_sha256` is empty only for a registered built-in world (`Recipe.bundle = None` and a built-in world
name); for a custom bundle it must equal the exact 64-hex registered digest. The recipe carries an immutable
`settings.sdk_sha256`; `Fact::World.sdk_sha256` must match it, and C6 emits that digest from root-owned image
provenance (the pinned wheel in the image), never from world output; the Python digest stays the executable hash.
The literal role settings `world` (live) and `world-replay` map to `Role::LiveWorld` / `Role::ReplayWorld`; no other
value, and no per-guest arbitrary port or role, is accepted. **C7** owns `crates/openswarm-bundle` (3a), the transport split and the host crate
`crates/openswarm-world-guest` (3c), the `WorldSource::Guest` adapter in `openswarm-world` (3e(iii)), the guest record
adapter in `openswarm-record` (`Kind::Guest`, the `via: "guest"` discriminator, `verify_with`, over C13's frozen
validators `strict::inputs(raw)` / `strict::events(raw, input_count)`, no second parser), the `--bundle` flag in
`host.py`, and the world image additions `guest/world.Dockerfile` + `build-guest.sh --world` (3f) coordinated with C6's
`0606517` image pipeline (the manifest's allowed executable roots gain exactly `/opt/python/bin/python3.12`). **The
Witness lane** (claude-f8, `codex/rust-witness` @ `2567b82`) owns `crates/openswarm-witness` exclusively: the service,
`WitnessClient`, the protocol of 3d and its tests; C7 consumes them. **Codex (helper)** owns the recipe additions of
3e(i). **C9/root** owns composition and `run_profile`'s native config handling (3d). Nothing required is unassigned.

Resource budget (root's initial native test recipes; required recipe settings, no defaults, `max` refused):

| Resource | Initial recipe | Rationale |
| --- | --- | --- |
| Guest RAM | 512 MiB; host jail `memory.max` **768 MiB** (512 + 256 VMM/relay overhead; the agreed C8/C6 recipe) | CPython + SDK + a 64 KiB view for 50 agents is tens of MiB. |
| Guest memory sum | episode 256 + `work_mib` 32 + `tmp_mib` 16 + `/run/world` 16 + output caps 25 + `headroom_mib` 128 = 473 ≤ 512 | RUST_GUEST.md §3 arithmetic against `MemTotal`; refused if it does not fit. |
| CPU, pids | jail and episode `cpu.max 50000 100000`; `RLIMIT_CPU` = `cpu_s` ≤ 900 s; episode `pids.max` 32, jail 64 | Real bound `cpu.max` × lifetime; a spin ends at the 5 s call timeout first. |
| rlimits, disk, stderr | `NPROC 32`, `NOFILE 64`, `FSIZE 16 MiB`, `CORE 0`; root ro, bundle ro 4 MiB, sized tmpfs; stderr 1 MiB then drain-and-discard, `truncated`, `done: world stderr overflow` | No state survives into replay; the program never blocks on a full pipe. |
| Boot → `ready`; `hello`; call; lines; lifetime | 20 s; 30 s; 5 s; request ≤ 1 MiB, answer ≤ 256 KiB; `durationS` + replay + 120 s, ≤ 900 s | Legacy p50 boot 4.0 s; `world_limits`; the legacy workload bound. |

Teardown order (blocker 1), identical for both guests; STOP never precedes the guest's own terminal facts:

1. The host closes the carrier: `Carrier::close` → `shutdown(Both)` on the slot stream, reader/writer joined. Live: after
   the engine's close and the Witness `seal` acknowledgment. Replay: after the Witness has `replayed`.
2. Root init observes EOF on the `world-host` stdio, kills the episode cohort with the §3 proof, emits `episode`,
   `done: stream closed`, `survivors` (the terminal fact), drains and powers off (C6 seam).
3. The coordinator drains FACTS for that handle, bounded by 5 s (call) + `grace_s` + 3 s (proof) + `linger_s`.
4. Only then `STOP(handle)`. Completeness is the actual `protocol::HostReadback` at rust-lifecycle `3a8afcb`
   (`vmm_gone`, `cgroup_removed`, `jail_removed`, `namespace_removed`, `uid_claim_released`, `uid_processes_gone`,
   `tasks_drained`, `transient_files_removed`, all true in `complete()`), with the facts consumer/reader joined before
   the UID claim is released; an uncertain claim is retained, never released by absence.
5. The Witness verifies the root receipts (3d): `survivors: 0`, state `Stopped`, `HostReadback::complete()`. A guest
   stopped before its `survivors` (emergency STOP, timeout in step 3) is "guest facts incomplete": verdict refused even
   when host cleanup is complete; the two proofs stay distinct.

### 3c. RPC: the world transport over vsock, the relay, the route ACL

Protocol: SPEC §4.3 byte for byte (one JSON request line, one answer line, ids `1..`, same ops and limits);
`openswarm.host` is unchanged on the wire. The smallest change to Codex's `openswarm-world-transport` (`fc2f51c`),
preserving the subprocess behaviour, its error strings, `tests/program.rs` and the market parity test:

- `LineWorld<C: Carrier>`: everything from `call_inner` down (ids, deadlines, `Line::{Text, TooLong, Eof}`, shape and
  effect checks, `World` methods, kill-on-failure). `ProgramWorld = LineWorld<ProcessCarrier>` (alias).
- `Carrier`: `send(&mut self, line: &[u8], deadline: Instant) -> Result<(), CarrierError>` (bounded; past the deadline
  `Fault::Timeout`), `lines(&mut self) -> &Receiver<Line>` (rendezvous, one unread answer), `close(&mut self)` (unblocks
  and reaps both threads). `ProcessCarrier` is today's code. `StreamCarrier` owns a `std::os::unix::net::UnixStream`:
  per-call read/write timeouts, `shutdown(Both)` on close, joined `JoinHandle`s.
- `Fault::{Oversized, Timeout, Exited, NotObject, WrongId, Raised, Effects, Shape, Carrier}`; `From<Fault> for
  WorldError` reproduces today's strings exactly (they are close reasons inside recorded events). Answer lines are
  parsed with `openswarm_json::object`; both parsers are fuzzed (RUST_STANDARDS.md).

The stream (ruling 1): the helper already has one per-recipe upstream `config::SocketSlot { path, uid }` and the relay
of `firecracker.rs:455-475`. The world recipes carry as `upstream` the world slot (live: owned by the world server UID;
replay: by the Witness UID) plus the additions of 3e(i): `Recipe.bundle`, `Recipe.upstream_port` `4002` (the relay
listens on `v.sock_4002` instead of the agent port `4000`) and `Recipe.single_connection` `true`: a second
authenticated VMM relay connection closes unread, independently cancels the VM before any storage, and emits a retained
root `HostFault`/log event; the host-fault watcher stays owned after `Survivors`, so a late second connection cannot
get a clean Witness verdict. Before a byte is copied the helper checks
`SO_PEERCRED` of the incoming VMM connection against that slot's registered jail UID, then
`openswarm_service_auth::connect_checked` against `SocketSlot.uid` upstream. The downstream socket sees the **root
helper UID** (0) as its peer, never the VMM uid: the world server and the Witness check exactly that registered helper
UID with `authorize`; the slot mapping, immutable at registration, is the identity (ADR 0002). Nothing on the host
parses the stream but `LineWorld`. Inside the guest a second stream is impossible: `socket(AF_VSOCK)` is `EPERM`, probed.

| Route ACL row | Caller (kernel peer) | Upstream / owner | Authority |
| --- | --- | --- | --- |
| `v.sock_4002` in the `world-live` jail | the VMM, peer = that slot's jail UID (checked by the helper) | relay → `world-live` slot (owner: world server UID, `connect_checked`) | bytes only, one stream per VM lifetime |
| `v.sock_4002` in the `world-replay` jail | the VMM, peer = its jail UID | relay → `world-replay` slot (owner: Witness UID) | same |
| `world-live` slot socket | **root helper UID** (the relay), checked by the world server | world server | the one world stream |
| `world-replay` slot socket | **root helper UID**, checked by the Witness | Witness | the one replay stream |
| Witness input/publication socket | world server UID | Witness | `input`, `begin`, `complete`, `event`, `seal`, `checkpoint_complete` |
| Witness verification socket | coordinator UID | Witness | `status`, `verdict` |
| Witness read socket (C13) | Observer UID | Witness | `head`, `page` only |
| `evidence_dir/receipts/` | helper writes as root | Witness reads (root:witness_gid 0750 / 0440) | no socket, no writer but root |

`GuestWorld` (`openswarm-world-guest`) = `LineWorld<StreamCarrier>` plus the Witness round-trip of 3d through a
caller-supplied `Box<dyn WitnessExchange>` (3e(iii); the crate never imports `openswarm-witness`), built from an
already accepted, peer-checked slot connection: `GuestWorld::accept(listener: UnixListener, helper_uid: u32, deadline,
exchange) -> Result<GuestWorld, GuestError>`, one `accept`, `authorize` before any byte. Every answer passes today's checks before
the engine sees it; a violation is `Err(Fault)`: carrier closed, guest marked dead, the engine closes with `world
failed: <why>` as a logged input, the coordinator issues STOP; effects reach the engine only as a whole `Vec<Effect>`
on `Ok`. The facts gate is not in the world server: the coordinator opens the world (control `open`) only after FACTS
show `{"k":"facts","v":2}`, the role's full probe set `ok`, `Fact::Launches` = the recipe's `launches_digest`,
`Fact::World` with the expected digests and `ready`; the helper itself requires the world launch facts/digests before
it reports `Ready`/`Survivors` for a world role; and the Witness independently refuses `begin` of call 1 unless the
live role's receipts show the same.

### 3d. The Witness contract C7 consumes: acknowledgment, checkpoints, replay and the verdict

The Witness (service `witness`, `ServiceRole::Witness`, `witness_uid`/`witness_gid`) owns authoritative history and
verifies replay before any result is accepted (`RUST_SERVICE_COMPOSITION.md` identity matrix). The world path never
writes the record: natively there is no `FileInputLog`; the world server's journal is C10's `WitnessJournal` over a
`WitnessInputLog` (`openswarm-world/src/access.rs:695-790` at canonical `2702e9e`, base `4fa31f1`; at `c879eaf` the
method still returned `()` and `WrongDigest` did not exist), and its `Sinks::on_event` and `GuestWorld` are RPC
clients of the Witness. The ACK seam, exactly as integrated: `WitnessInputLog::append_acknowledged(&Input) ->
Result<Ack, WitnessError>`; `WitnessJournal` computes the expected `seq` and `sha256:<hex>` of canonical(input JSON) +
LF before the call and refuses a wrong `seq` (`WrongAcknowledgment`) or digest (`WrongDigest`) **before the input is
applied**, poisoning the journal (every later append is `Storage`). `WitnessError::{Unavailable, Timeout,
WrongAcknowledgment, WrongDigest, Storage}` is C10's; this ADR adds no variant. The Witness lane provides
`WitnessClient: WitnessInputLog + Sinks` and the service; this section is what `GuestWorld`, the guest record adapter
and the composition rely on (ported from legacy `RemoteRecording.exchange` / `WorldRecording._begin/_complete`).

Where the acks sit (verified): `on_input` before apply; `GuestWorld::call` returns `(result, effects)` applied in
`Engine::apply` (`engine.rs:381`), events via `on_event` (`:489`). Predicate: nothing observable (a reply, the next
input, a timer, a seal, a verdict, a C13 head) happens before the Witness acknowledged (a) the input, (b) the world's
answer before its effects are returned, (c) every event before the reply leaves. `on_event` returns `()`, so a failed,
late or mismatching `event` ack goes into the `Fatal` slot (`lib.rs:112`): the pending reply becomes a refusal, no
further input is accepted, the world is fatal.

Protocol (`openswarm.witness.v1`): Unix sockets owned by the Witness UID; `authorize` before any frame, then the route
ACL; four-byte big-endian length prefix and strict JSON (`openswarm_json`; unknown/duplicate fields and trailing data
refused); one request per connection; 5 s initial/read/write deadlines; at most 8 connections, one reserved for
`status`/`verdict`. Replies: every ack, `sealed`, `status` and `verdict` ≤ 16 KiB; the only larger replies are
the two Observer reads, bounded per verb: `head` ≤ `MAX_LINE` + 64 KiB (a closed projection carries the sealed
`final.json`, itself a `MAX_LINE`-bounded document) and `page` ≤ C13's page cap (192 KiB) + 4 KiB envelope. These are
conservative frame bounds, not added authority. An ack is a reply from the Witness UID whose fields match what was
sent; a same-UID file read-back is never an ack.

| Verb | Caller | Request (bound on the full frame) | Reply, after fsync |
| --- | --- | --- | --- |
| `input` | world server | `{ seq, input }` (≤ `MAX_LINE` + 4 KiB: an input is one canonical C2 line, escaped close reasons included, so no stricter validated bound exists; `seq` = previous + 1) | `ack { seq, digest }` |
| `begin` | world server | `{ call, seq, op, request_sha256, request }` (≤ 1 MiB + 4 KiB; `call` = previous + 1) | `ack { call, request_sha256 }` |
| `complete` | world server | `{ call, answer_sha256, effects_sha256, effects: n }` (≤ 4 KiB) | `ack { call, answer_sha256, effects_sha256 }` |
| `event` | world server | `{ n, seq, event }` (≤ 1 MiB + 4 KiB; `n` = previous + 1; `seq` within the inputs, non-decreasing) | `ack { n, event_sha256 }` |
| `checkpoint_complete` | world server | C13's barrier (`RUST_RECOVERY.md` "C7 producer protocol": pins, `through_t`, counts, digests, projection; a closed projection carries the sealed `final.json`, so ≤ 1 MiB + 64 KiB) | `ack { through_t, inputs, events }` once durable |
| `seal` | world server | `{ final, close_reason }` (≤ 1 MiB + 4 KiB) | `sealed { inputs, events, calls, inputs_sha256, events_sha256, final_sha256 }` |
| `status` | coordinator | `{}` | `recording`, `sealed`, `replaying`, `replayed { match }`, `accepted`, `failed { why }` |
| `verdict` | coordinator | `{}` | the published verdict, `pending { state }`, or `refused { why }`; re-reads evidence only |
| `head`, `page` | Observer (C13) | C13's (requests small) | read-only; `head` ≤ `MAX_LINE` + 64 KiB, `page` ≤ 192 KiB + 4 KiB: acknowledged inputs/events up to the last completed barrier, to the dedicated Observer UID only; never acknowledge, advance a barrier or add transcript entries |

Frame bounds come from the reviewed record caps, never from a participant count: there is no cap on agents
(`PAGE_MAX` 200 is a page size), `Engine::advance` can fire arbitrarily many due timers before the next input, and a
score effect can emit one event per agent. An acknowledged event is one C2's reader must later read, so the embedded
event is bounded by C2's JSON-lines cap `openswarm_record::MAX_LINE` (1 MiB canonical line) and the **full** frame at
1 MiB + 4 KiB, the shape of `begin`. Run totals are C2's: 100,000 inputs, 1,000,000 events, 64 MiB of evidence
(`MAX_EVIDENCE_BYTES`); the Witness refuses the frame that would exceed any of them and poisons, since the record could
not be sealed. No per-input event count exists: a valid parity run is never refused by how many events one input
produced. Bounded operation comes from the byte totals, the 5 s per-frame deadlines, one request of each kind in
flight, and the run's lifetime (3b). `GuestWorld::call` is `begin → send → receive and validate → complete → Ok((result,
effects))`; `effects_sha256` is over the canonical JSON of the validated effects. A missing, late or mismatching ack
poisons the world (no retry; an uncertain append is a failed run); the Witness refuses a repeated or out-of-order
`seq`, `call` or `n`; a poisoned Witness answers every later request `refused`.

Checkpoints (C13, ruling 21:43:40Z): at each completed transition (an input whose world calls and events are all
acknowledged) the world server, and only the world UID, submits `checkpoint_complete`; the Witness compares its
declarations to its own journals, refuses pending calls, mismatched counters or pins, failed fsyncs or a poisoned
state, records the barrier durably, then acks. `head`/`page` never advance it. The read socket admits only the
dedicated Observer UID (kernel peer credentials before parse) and does supply that UID the private input and event
bytes up to the last completed barrier, since the replica replays them; it supplies them to no other role, and nothing
from it (inputs, events, final, checkpoints, receipts) is ever forwarded to a public or HTTP surface. A source crash
after journal acks but before the barrier leaves that tail unpublished.

Record on disk: C2's `openswarm-run/1` unchanged in version (ruling 4): `config.json`, `inputs.jsonl`, `events.jsonl`,
`final.json`, `world.json`, `manifest.json`, `replay.json` (`publish::publish`, `safe` reads) plus the guest profile's
`world-transcript.jsonl` (per call `{call, seq, op, request_sha256, answer_sha256, effects_sha256}`) and
`world-verdict.json`. The profile is discriminated by `world.json`'s `via`: `via: "guest"` **requires** transcript and
verdict and refuses `argv`; `via: "dev"|"installed"` refuses the guest fields. A guest `world.json`: `{ name, via:
"guest", kind: "bundle" | "builtin", bundle_sha256?, image_digest, python, sdk_sha256, recipe: { live, replay },
source_sha256, spec_sha256 }`, no `argv`.

Config: the Witness is constructed with the pinned expanded engine config (C10's `PinnedConfig { config, digest }`
bound to the root-owned spec digest) and writes `config.json` from it. `clock.epochMs` travels as a diagnostic of the
first `input` frame, outside the **input** digest (`sha256` of canonical(input) + LF); where the Witness retains it in a
journal envelope it may still carry an evidence hash. The native engine config and the `hello` are pinned and
unchanged: `run_profile` today inserts `config["clock"] = {"epochMs": ...}` before `Engine::new`
(`openswarm-world/src/lib.rs:165-168`), which is development-only; C7 with root adjusts `run_profile` so that insertion
never mutates the native config, and `GuestWorld` sends the canonical pinned `hello` config byte for byte. `begin` of
call 1 must be `hello` with `request.config` equal to the pinned config (canonical), else refused and the world never
starts. Replay uses the same pinned config.

Evidence (ruling 1, exact scheme): the Witness consumes the helper's receipts as the source type
`openswarm_lifecycle::store::Receipt { protocol: "openswarm.lifecycle.receipt.v1", run, config: RecipeDigest, sequence:
u64, status: Status { handle, request_id, recipe, role, state, failure, facts, readback, startup: Option<RecipeDigest>
}, fact: Option<RootFact>, startup: Option<StartupReadback> }`, never a mirrored struct (dependency `openswarm-witness
→ openswarm-lifecycle`, types only). Files are `evidence_dir/receipts/event-<12-digit sequence>.json`, root:witness_gid
0440, `nlink` 1, in a 0750 directory, published atomically and fsynced (file and directory, state and Witness copies)
before the helper acks; there is no unqualified mutable `facts.jsonl`. The Witness opens each with C2's `safe` reads
through trusted root-owned ancestors and verifies owner, group, mode, link count, `protocol`, `run`, `config`,
`handle`, `recipe`, `role`, `sequence` contiguity and `kind`; on the first startup receipt it recomputes
`store::startup_digest` and matches `Status.startup`; a receipt over the typed byte budget refuses. Required before a
verdict: two distinct handles with roles `LiveWorld` and `ReplayWorld` and the registered recipe digests; `Fact::World`
equal to the recording's; `ready` before `call` 1; `survivors: 0`; state `Stopped` with `HostReadback::complete()` for
both. The coordinator may signal "evidence ready"; it can supply no receipt bytes. This adds no helper authority.

Replay, two phases. After `seal` the Witness is `sealed`; the coordinator, the only mutable helper client, `START`s the
replay recipe. The Witness starts nothing: it owns the replay slot, accepts the one relayed connection (peer = root
helper UID), gates on the replay role's receipts, builds a fresh `Engine` over `LineWorld<StreamCarrier>` with the
pinned config, feeds the sealed `inputs.jsonl`, compares with `openswarm_engine::compare` byte for byte after canonical
JSON, records `replayed { match }`, then closes its carrier (3b step 1); the coordinator drains and `STOP`s both guests
in the 3b order. Only once both stop receipts are verified does `verdict` publish `world-verdict.json` = `{ schema:
"openswarm.world-verdict.v1", match, inputs_sha256, events_sha256, final_sha256, bundle_sha256 | image_digest,
spec_sha256, live: { handle, recipe, survivors, stop_receipt_sha256 }, replay: { same }, first_mismatch? }` and move to
`accepted`; until then `pending { state }`. A mismatch is `failed { why }` (`RecordError::Mismatch` in `replay.json`);
facts without `survivors` is "guest facts incomplete". `publish::seal` of `manifest.json` requires an accepted verdict
for `via: "guest"`; `openswarm run` completes only with accounting reconciled, root episode facts, the independent
replay and cleanup readback. No score exists but the replayed, acknowledged final.

No Witness secret (ruling 7): the Witness holds no HMAC key and signs nothing. Its authentication is the root-owned
immutable registration (its UID in the deployment descriptor), kernel peer credentials on every socket, and the bound
hashes in its receipts, transcript and verdict. C10's `NativeWorld::new(..., secret: Secret, ...)` takes the **WORLD**
service's sealed edge-tag HMAC for agent envelopes; it is not a Witness secret and the Witness never reads it. The world
stream carries no agent identity; only the edge submits signed world and model calls.

### 3e. Interfaces

(i) Helper (`openswarm-lifecycle` at `e7da1a5` + `3a8afcb`, Codex): two world recipes per registered deployment
(`config::Recipe { participant, role: LiveWorld | ReplayWorld, cpus 1, memory_mib 512, settings, rootfs: Artifact,
launches_digest, upstream: SocketSlot }`) plus the additions the helper author is implementing, verbatim:
`Recipe.bundle: Option<Artifact>` (agent and built-in world: `None`; custom world drive max 4 MiB, read-only private
verified copy, attached as the second read-only drive); `Recipe.upstream_port: u32` constrained to exactly `4000` for
`Agent` and `4002` for `LiveWorld`/`ReplayWorld`; `Recipe.single_connection: bool` constrained `false` for `Agent`,
`true` for both world roles; `Settings.role` exactly `agent` / `world` / `world-replay`. The bundle file is immutable
root registration, never runtime argv/path authority. The admitted world's `disk.host_files` must include `name:
"bundle"` with `cap_bytes >=` the staged bundle drive bytes, in addition to the existing kernel/vmm/config/console/facts
charges. Both world recipes (live and replay) bind the same bundle digest and image. A built-in world uses
`settings.world`; a custom bundle uses `settings.bundle_sha256`; exclusively one of them. The helper imports C6's
`c34aef7` `Fact::World` / `VSOCK_WORLD_PORT` exactly, mirrors `World` in `RootFact`, and requires the world launch
facts/digests before `Ready`/`Survivors`. No arbitrary relay port, reconnect, or new helper verb. `Recipe` is
`deny_unknown_fields`: the three fields are mandatory on every recipe and every `RecipeDigest` changes (pre-release,
acceptable). `Config::validate` drops the `role != Agent` bail (`config.rs:188-190`), expands
`openswarm_sandbox::SETTINGS` with the world keys below (`settings.world` XOR `settings.bundle_sha256`), and admits
world recipes against `openswarm_admission::limits_for(World)` (1 vCPU / 512 MiB). A failed peer-credential check
closes the connection before bytes are relayed; it does not cancel an authenticated world's lifetime.
Other guest settings: `python_sha256`, `sdk_sha256` (immutable; `Fact::World.sdk_sha256` must equal it), `cpu_quota`, `mem_mib` 256, `pids` 32, `work_mib` 32, `tmp_mib` 16, `headroom_mib` 128,
`output_cap_kib` 1024, `cpu_s`, `facts_v` 2, `facts_budget`, `linger_s`. `DESCRIBE` (`PublicRecipe`) returns the
digests written to `world.json`. `START`: live before the world server opens; replay after `status: sealed`; an
uncertain START is never retried. `FACTS` feeds the coordinator's gate; the Witness reads receipts instead. `STOP` only
after 3b step 3; emergency STOP on any `Fault` or interruption.

(ii) Transport (`openswarm-world-transport`, C7): `LineWorld<C>`, `Carrier`, `ProcessCarrier`, `StreamCarrier`,
`ProgramWorld` (alias), `ProgramOptions`, `Fault`, `CarrierError`, the constants. Dependency direction, explicitly:
transport → engine; `openswarm-world-guest` → transport; `openswarm-witness` implements
`openswarm_world::access::WitnessInputLog` and the world-guest exchange trait, so `openswarm-witness` → `openswarm-world`,
`openswarm-world-guest`, transport, `openswarm-record`, `openswarm-lifecycle`; `openswarm-world` and the world-guest
code never import `openswarm-witness`. The binary (C9) constructs `WitnessClient`; `NativeWorld` receives abstract
clients and sinks.

(iii) World crate, the guest `WorldSource` adapter (ruling 21:48:58Z; C7 provides it): `openswarm-world/src/lib.rs`
`WorldSource` gains `Guest(GuestSlot)` with `pub struct GuestSlot { pub socket: PathBuf, pub helper_uid: u32, pub
accept_deadline: Duration }` (the registered `world-live` slot path the world server UID owns, the registered root helper
UID, boot 20 s + `hello` 30 s). `run_profile` (`lib.rs:205-220`) matches it as `WorldSource::Guest(slot) =>
Box::new(openswarm_world_guest::GuestWorld::accept(bind(slot)?, slot.helper_uid, deadline, exchange)?)`, where
`exchange: Box<dyn openswarm_world_guest::WitnessExchange>` is an externally supplied trait object (the small
world-guest trait `begin`/`complete`/`event` as needed, defined in `openswarm-world-guest`, which `WitnessClient`
implements outside it) and the event sink is likewise an externally supplied trait object. Selection: the native
composition (C9, `bin/openswarm`) constructs `WitnessClient` and builds `NativeWorld { world: WorldSource::Guest(..),
witness: WitnessRegistration::Registered(Box<dyn WitnessInputLog>), .. }` with those abstract clients and sinks from
the root deployment descriptor's socket mapping, then calls `run_native`, which already refuses `Program`;
`Native("echo")` stays allowed natively (no guest). The development profile never constructs `Guest`.

(iv) Witness (Witness lane; what C7 needs from it): a constructor taking `NativeRoleUids`, `PinnedConfig`, the evidence
and output directories and **no secret**; a server exposing `input`/`begin`/`complete`/`event`/`seal`/
`checkpoint_complete` to `roles.expected(ServiceRole::World)`, `status`/`verdict` to `Coordinator`, `head`/`page` to
`Observer`; `WitnessClient` implementing `WitnessInputLog`, the world-guest `WitnessExchange` trait and the event
sink, constructed by C9 and passed in as trait objects. Guest record adapter (`openswarm-record`,
C7, over C13's frozen `strict::inputs`/`strict::events`): `registry::Kind::Guest`; `resolve` accepting `via: "guest"`
against `DESCRIBE`; `Resolved::world_from_stream(UnixStream) -> Box<dyn World>`; `replay::verify_with(run, world)`;
`RecordError::{WorldGuest, Verdict, Witness}`; the guest-profile files; `seal` gating; `openswarm replay` on a guest
record outside its registered deployment refuses as `worldRegistry`.

Integration call sites (named, not edited; `72328b3`): `bin/openswarm/src/run.rs` resolves the world `:457-458`, writes
`world.json` `:487`, automatic replay `:512-515`, `Session::drive` starts the world server with `--program` `:683-699`
(natively: the registered `openswarm world` service with `WorldSource::Guest`, no `--program`), starts sandboxes
`:790-830` (the two world recipes are `START`ed here through the C9 controller before `open`), stops them `:1066-1079`
(the 3b order precedes this STOP loop); `main.rs:210-224` (`openswarm replay`); `openswarm-world/src/lib.rs`
`WorldSource` (`:52-57`), `run_native` (`c879eaf`), `Sinks` and `Fatal`; `openswarm-record/src/world.rs` `resolve`.

### 3f. Image preparation (ruling 5)

`guest/world.Dockerfile`, built by `scripts/build-guest.sh --world x86_64` with pinned inputs and recorded hashes: base
`debian:trixie-slim` by the same index digest as the agent image; the interpreter from the official
python-build-standalone release `20260807`, asset
`cpython-3.12.13+20260807-x86_64-unknown-linux-gnu-install_only_stripped.tar.gz` (34,163,738 bytes, URL
`https://github.com/astral-sh/python-build-standalone/releases/download/20260807/cpython-3.12.13%2B20260807-x86_64-unknown-linux-gnu-install_only_stripped.tar.gz`),
archive SHA-256 `506191be3ee7bd190a8834dcdc1b3bc70aab50608deccc711935aa007239cabd` (fetched and verified on this
machine against the release's `SHA256SUMS`), via `ADD --checksum`, unpacked at `/opt/python`; the interpreter
`/opt/python/bin/python3.12` as shipped has SHA-256 `021044895e95be79dc2f110367607e684119afbc8ce75f6f0eec94844e0acec7`
(the build records it as `python_sha256`; `swarm-init` reads it back in `Fact::World`); `ensurepip`, `pip`, `idle`,
`tkinter` and tests removed. The SDK wheel `openswarm-0.1.0.dev0-py3-none-any.whl` built from `py/openswarm` at the
registered commit with locked `hatchling==1.28.0` and `SOURCE_DATE_EPOCH=315532800`: at `72328b3` SHA-256
`b1cac1f5acc25022c248e687a82bcd73817c0e99f9c5e0777588059971feaa7b` (without the epoch pin the wheel differs,
`4e9c5c98…`, so the build script must set it); unzipped into `site-packages`, no pip, no bytecode. User `world` (uid
1000, home `/work`); the same static `swarm-init` as `ENTRYPOINT`; `/etc/openswarm/launches.json` with the `world-host`
row; no nanocodex, CA bundle, bash or setuid bit (build fails if any remains). arm64 is deferred until separately
pinned. Provenance in `manifest.json` and `world.json`: image id and drive sha256, kernel sha256,
`PreparedImage.runtime`, `python` and interpreter sha256, `launches_digest`, wheel sha256, bundle and drive sha256, both
recipe digests, `spec_sha256`. Admission and image binding: the agent image is refused for world roles; live and
replay share one image digest and one bundle digest; `DESCRIBE` checks role and image digest together.

## 4. Apple and development profiles

On macOS the `apple` provider runs the two guests (arm64 image, `--network none`, facts via `--publish-socket`, one
`--ssh` relayed socket for the world stream) only where a writable delegated cgroup v2 mount exists; otherwise
RUST_GUEST.md §3 fails closed (`done: cgroup unavailable`). What runs on a Mac regardless: packing and strict decoding,
the Witness RPC against fixture receipts, the transport split with `ProgramWorld` for the guest, under
`ExpectedPeer::development` (`hostUsers: development-same-uid`). It proves no jailer, VMM seccomp, cgroup readback,
distinct uids, peer checks or x86-64 digests. Native proof runs only on the Linux worker through the helper and
registered services, evidence under `.runs/rust-migration/m4-world-guests/<stamp>/`.

## 5. M4 acceptance → section

| RUST_MIGRATION.md M4 bullet | Section |
| --- | --- |
| Arbitrary world code in dedicated live and fresh replay guests; bounded RPC | 3b, 3c |
| Immutable bundle hashes | 3a (registration, `Fact::World`, drive digest) |
| Independent recorder/scorer (Witness) | 3d |
| Port `guestworld/`, `sandbox/world*`, fourteen historical semantics/fixtures | 3a, 3d (legacy oracle), 6 (`m4_historical_parity_through_guests`) |
| Python worlds via an explicit SDK adapter; pinned interpreter; `repr`/printable parity | 3a (`openswarm.host --bundle`), 3f |
| Every historical fixture and golden event/final state | 6 |
| Malicious world cannot read host files / exec host commands / forge root facts / keep children | 2, 3b, 3c, 6 |
| Nondeterministic, oversized, stalled, malformed responses fail | 2, 3c, 6 |
| Live/replay guests have distinct identities | 3b, 3d, 6 |
| Missing recorder acknowledgment prevents score acceptance | 3d, 6 |

## 6. Acceptance tests

Named as in `cargo test -p openswarm-bundle -p openswarm-world-guest -p openswarm-world-transport -p openswarm-record`
(unit, any host; the `m4_witness_*`, `m4_event_frame_bounds` and `m4_checkpoint_barrier` cases are the Witness lane's,
listed as the contract C7 depends on), `--test apple --ignored` (macOS) and the Linux native binary (root, KVM, helper,
registered services). A missing prerequisite is `skipped` in the evidence and the ledger, never a pass.

- `m4_bundle_pack_never_imports`, `m4_bundle_strict_json`: a marker-at-import module packs without the marker; symlink,
  hard link, > 64 KiB, 33 files, `.txt`, NUL, size change mid-read each a named `BundleError`; duplicate key, trailing
  bytes, depth 65, `1e999`, 2^63, non-canonical spacing refused; one changed byte changes the digest.
- `m4_bundle_hash_gates_guest`: a bundle drive whose digest is not the recipe's: `done: bundle digest differs`, no
  `ready`, no program; a changed bundle needs a new registration (the coordinator cannot install one).
- `m4_world_guest_no_nic`: both roles, the full probe set `ok` incl. `agent/no-vsock`; host readback finds the empty
  netns and no TAP; a probe missing from the facts fails the gate.
- `m4_malicious_world_host_files`: reads of `/proc/1/environ`, `/run/openswarm`, root's files and the raw bundle device
  get `EACCES`; vsock 4001 closed to uid world; no host path visible.
- `m4_malicious_world_host_command`: an effect `{"exec": ...}` fails the world (`unknown effect exec`); a `world.json`
  with `argv` and `via: "guest"` naming a marker-writing command is refused (`validation`), the marker never appears;
  `run_native` with `WorldSource::Program` refuses; a guest record outside its registered deployment refuses.
- `m4_forged_root_facts`: `{"k":"survivors","n":0}` and a `Fact::World` line on stdout/stderr: the stdout line is a
  wrong-id answer that fails the world; stderr stays in the capped log; receipts hold only root's facts; a
  coordinator-written file in `receipts/` (wrong owner) refuses.
- `m4_second_vsock_connection`: `socket(AF_VSOCK)` → `EPERM`; a test init dialling 4002 twice: the relay closes the
  second unread, cancels the VM before any storage, the retained `HostFault`/log receipt appears, the run fails; a
  second connection after `Survivors` still yields no clean verdict (the watcher stays owned).
- `m4_children_survive_teardown`, `m4_teardown_order`: a `setsid` sleeper and a double fork: cgroup empty before
  `survivors: 0`; STOP readback finds no process of the jail uid; on close the guest's `episode`, `done: stream
  closed`, `survivors` receipts precede the STOP receipt for both roles; a STOP issued first (test hook) yields "guest
  facts incomplete" and no verdict although `HostReadback::complete()`.
- `m4_divergent_world`: a final with an `os.urandom` nonce, and a world keyed on `set` order: live completes, replay
  mismatches (`first_mismatch`), `status: failed`, no verdict, no seal, exit 1.
- `m4_oversized_answer`, `m4_stalled_call`, `m4_stalled_send`, `m4_hello_stall`, `m4_malformed_answer` (not JSON, blank,
  trailing bytes, duplicate key, wrong id, effects in `view`, bad actor, reserved kind, timer `_close`, 25 actions, score
  2^63): each fails with today's exact string, applies nothing, reaps the carrier, STOPs with proof.
- `m4_resource_exhaustion`: memory flood (`oom_kills ≥ 1`), fork bomb (`pids.max` 32), CPU spin (5 s call timeout),
  stderr flood (`truncated`, `done: world stderr overflow`); host jail stays under 768 MiB; root facts unaffected.
- `m4_witness_ack_precedes_apply`: Witness stalled: no input applied, no request reaches the guest, no reply leaves; a
  wrong `seq`/digest ack is `WrongAcknowledgment`/`WrongDigest` before apply and poisons; a stalled `event` ack sets
  `Fatal`; the Witness killed mid-call poisons the world; `begin` from a non-world UID and `verdict` from a
  non-coordinator UID refused before parse (Linux). `m4_witness_frames_fuzz`: fuzzed frames on every Witness socket are
  `refused` without panic or state change and never starve the reserved `status`/`verdict` capacity.
- `m4_event_frame_bounds`: an input whose timers and score effects emit thousands of events (the `lab-market-8` close
  with every agent scored) is acknowledged in full, none refused by count; an event whose canonical line is `MAX_LINE`
  + 1, a full frame over 1 MiB + 4 KiB, the 1,000,001st event and the frame that would pass 64 MiB are `refused` and
  poison; C2's reader then reads every acknowledged line.
- `m4_checkpoint_barrier`: `head` before `checkpoint_complete` returns the previous barrier; a closed barrier carrying
  a 1 MiB `final.json` is acknowledged; `checkpoint_complete` from the Observer UID is refused; `page` never adds
  transcript entries; `page` from the world, coordinator or an agent UID is refused at the peer check; the Observer
  receives input/event bytes only up to the completed barrier.
- `m4_hello_config_pinned`: a `hello` whose `config` differs from the pinned config (a `clock` key included) is refused
  at `begin`; `config.json` equals the pinned config.
- `m4_live_replay_distinct_identities`: two handles, jail ids, uids, cgroups, netns; the Witness refuses equal handles,
  an unregistered recipe digest, a replay through the live slot, or a relay peer that is not the helper UID.
- `m4_verdict_from_evidence_only`: coordinator JSON claiming cleanup is ignored; `verdict` stays `pending` until both
  stop receipts verify with `HostReadback::complete()` (`uid_processes_gone: false` or `tasks_drained: false` refuses);
  a missing, non-root, symlinked, `nlink` 2, wrongly bound or over-budget receipt refuses; a startup receipt whose
  `startup_digest` differs from `Status.startup` refuses.
- `m4_relay_peer_checks`: a `v.sock_4002` connection from a non-jail uid, or a slot whose owner is not the registered
  UID, is closed before any byte; an impostor slot server receives zero bytes.
- `m4_historical_parity_through_guests`, `m4_builtin_world_in_guest`: every fixture and golden of the fourteen worlds
  (C5) replayed with the world in a guest matches `events.jsonl` and `final.json` byte for byte; one live scripted game
  per world through the guest path matches the host-process path for the same seed; `market` from the image's SDK with
  no bundle drive, `lab-market-8` parity matches.
- `m4_mixed_three_agents_two_world_guests`: three scripted agent guests plus live and replay world guests on the Linux
  worker: every receipt, exact replay, the accepted verdict.

## 7. Open questions

1. C13 ↔ Witness lane ↔ C7: the final `checkpoint_complete` request schema and whether the barrier ack doubles as the
   C13 Head digest; the 1 MiB + 64 KiB full-frame bound is provisional until C13's revision lands.
2. SDK wheel reproducibility across machines (`SOURCE_DATE_EPOCH` pinned; a cross-build mismatch on the worker is a
   build-input difference to resolve, never a tolerance); whether the image build re-derives or consumes it.
3. `run_profile` native config: whether the development-only `clock` insertion moves into `Launch::Development` or
   behind the profile (C7 with root); until then a native `hello` could carry an unpinned `clock` and be refused.
4. `Fact::World.python`: C6 emits the interpreter identity from the `world-host` row; that the recipe's `python_sha256`
   and the image's provenance compare the same digest (the executable's) is to confirm with C6. (The former question
   on helper field names is resolved by the helper author's definitions and the seam.)

## 8. References

Canonical worktree (base `72328b3`): `src/docs/{RUST_MIGRATION,RUST_STANDARDS}.md`, `src/rust/docs/{SPEC,SANDBOXES,GUEST,
SECURITY}.md`, `adr/0001-0002`, `openswarm-engine/src/{program,engine,py_printable}.rs`, `openswarm-proto/src/lib.rs`,
`openswarm-sandbox/src/firecracker.rs`, `openswarm-world/src/{lib,log}.rs`, `openswarm-record/src/{world,replay}.rs`,
`guest/swarm-init/src/*.rs`, `scripts/build-rootfs.sh`, `py/openswarm/src/openswarm/host.py`, `.python-version`,
`bin/openswarm/src/{main,run}.rs`. Canonical root `2702e9e` (base `4fa31f1`): `openswarm-world/src/access.rs`
(`WitnessInputLog::append_acknowledged -> Result<Ack, WitnessError>`, `WitnessError::WrongDigest`, `WitnessJournal`,
`NativeWorld`); `c879eaf`: `lib.rs` (`run_native`, `run_profile`). Transport at `fc2f51c`;
`openswarm-service-auth` at `f28d7e3`; `RUST_SERVICE_COMPOSITION.md` SHA-256 `9abb7b93…bb9a`. rust-lifecycle `e7da1a5`
+ `3a8afcb` (read-only): `openswarm-lifecycle/src/{config,protocol,store}.rs` (`Recipe`, `SocketSlot`, `Artifact`,
`HostReadback`, `Receipt`). rust-guest `c34aef7` (`Fact::World`, `VSOCK_WORLD_PORT`) and `0606517` (RUST_GUEST.md
revision 3, image pipeline). rust-replay `1ff89ae` (`openswarm-json`, `strict::{inputs,events}`, RUST_RECORDING.md);
Witness lane `codex/rust-witness` @ `2567b82`; rust-recovery RUST_RECOVERY.md revision 2 (`88d023bb…`).
python-build-standalone `20260807` `SHA256SUMS`. Legacy oracle: `src/openswarm/guestworld/{bundle,protocol,rpc,roles,
worker,recording,service,session,sequencer}.py`, `src/openswarm/sandbox/{world,world_worker,world_smoke,
world_roles_smoke}.py`, `world_control.h`, `docs/{GUEST_WORLDS,SANDBOX,SECURITY_GATES,CONTROL}.md` (verified there:
bundle 512 KiB/32 files/64 KiB; request 32 KiB, response 1 MiB, 6 s exchange, 900 s workload; guests 512 MiB with a
768 MiB host cap; `begin`/`complete` acks before dispatch; `accept_ack` binding recording hash, bundle, two guest
identities, final hash).
