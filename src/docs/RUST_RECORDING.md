# ADR: the Rust recording format, strict replay and durable recording (M1)

Status: accepted for M1 (`src/docs/RUST_MIGRATION.md`, "M1: strict replay and durable recording").
Code: `src/rust/crates/openswarm-record` (`format`, `registry`, `safe`, `strict`, `sealed`, `replay`, `publish`,
`error`), `src/rust/crates/openswarm-world/src/log.rs`, the call sites named at the end.
Legacy contracts ported: `src/openswarm/replay.py`, `worlds/replay.py`, `journal.py`, `recorder.py` (the legacy
copying verifier; that role is the **Witness** service in the native composition), `bounded_replay.py`. Nothing
imports them.

## 1. Format name and version

A run written by the Rust host declares

```json
"recordFormat": {"name": "openswarm-run", "version": 1}
```

in `config.json` (written by `openswarm run` before the world server starts, so the live replay has it; the engine
ignores the key, as it ignores `clock`) and again in `manifest.json`, where it also sits inside the `provenance`
block next to the build's `commit`, `donorCommit`, `sourceSha256` (from the host binary's build script through
`option_env!`, `null` when a build did not set them), `worldVia` (`dev` or `installed`), `devRoot`
(`OPENSWARM_DEV_ROOT` at run time) and `profile` (the sealed-file profile in force, §4a). Both declarations must
agree.

The version is bumped when a record this binary writes would not verify under the previous reader. M6 versions
public protocols; this is the first recording format and it is versioned here, before later milestones write records.

## 2. The dispatch table

`format::READERS` maps `(name, version)` to a reader function:

| format | reader |
|---|---|
| `openswarm-run/1` | `replay::v1::verify` |

`replay::verify(run)` reads the declaration first (`format::declared`: `config.json` strictly, `manifest.json` when
present) and dispatches. Refused by name, before any other file is read:

- no `config.json`, or no `recordFormat` in it: `recording format undeclared: ...`;
- a format or version with no reader: `recording format openswarm-run/2: no reader in this binary (readers: openswarm-run/1)`;
- a legacy Python recording, recognised by any of `arena-config.json`, `arena-inputs.jsonl`, `arena-events.jsonl`,
  `arena-final.json`, `run.json`: `legacy Python recording (... present): use the preserved legacy reader
  python -m openswarm.replay, the Rust replayer does not read it`. The legacy reader stays where it is; the Rust
  replayer never reads its files.

The verdict is `{match, events, inputs, firstMismatch?, error?, refused?, world, recordFormat?}`. A refusal is
`match: false` with `error` (the reason) and `refused` (its kind: `format`, `legacy`, `unsafeFile`, `validation`,
`worldRegistry`, `world`, `mismatch`, `incomplete`, `durability`). Where it goes (§4b): never into a refused record. The crate's boundary error is
`RecordError`: every variant names the file, line, `seq`, field, path or operation it concerns and keeps the
`io::Error` as `source()`.

## 3. No recorded command runs: the trusted world registry

`world.json` still records `argv` (what the run started), but replay never executes it. `registry::REGISTRY` is the
only source of executable worlds:

| name | kind | origin | target |
|---|---|---|---|
| `market` | SDK program | donor | `market` |
| `commons` | SDK program | donor | `commons` |
| `echo` | SDK program | donor | `echo` |
| `native-echo` | native (compiled into the engine) | donor | `echo` |
| `lab-echo` | native | lab (C5 port) | `lab-echo` (recognised and pinned; refuses to start until C5 links it in) |

Names are explicit and unique and looked up exactly (no case folding, trimming or prefixes; `Echo`, ` echo`,
`native:echo` resolve to nothing). A recorded `via` that does not match the entry's kind (the donor's `echo` under
`via: native`, say) is refused as ambiguous. The recorded `target` must be the entry's target.

An SDK world's program is built by the registry from the host's own SDK (`world::resolve`: the checkout through
`uv run --project py/openswarm python -m openswarm.host <name>` in dev, or the installed `openswarm-world` launcher),
never from the recording. Its pin is `world.json`'s `source_sha256`, computed as `digest::tree` over **every `.py`
file under the `openswarm` package directory** (`host.py`, `world.py`, `det.py`, `worlds/*.py`, ..., `__pycache__`
excluded), sorted by path relative to the package, each contributing `relative path, NUL, sha256:<hex> of its bytes,
newline`, the whole hashed with sha256. In dev that directory is `py/openswarm/src/openswarm`; for an installed SDK it
is where the launcher's interpreter (its shebang; run as `python -IB`, isolated, no bytecode) imports `openswarm`
from. The launcher script itself is not the pin. Both the dev program (`uv run ... python -IB -m openswarm.host`)
and the discovery interpreter run with `-IB`, so no bytecode lands under `src/` from a run or a replay. The registry recomputes the pin at replay and refuses on any
difference (`source digest mismatch: the recording says ..., the registry pins ...`), so a replay against a
different installed SDK refuses. The manifest's copy of `world` must agree with `world.json`.

A native world's pin is `native:<name>@openswarm-engine/<crate version>`.

Any other world, a `path/to/world.py:Class` or a bundle, is refused: `custom worlds require dedicated world guests
(M4)`. Nothing in the registry imports source from a path.

## 4. Safe reads

Every record file is read as the legacy reader read evidence (`safe.rs`):

- opened with `O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC` (a symlink fails to open with `ELOOP`; a FIFO cannot hang the open);
- judged by `fstat` on the descriptor: a regular file only (a FIFO, device, socket or directory is refused by name),
  a link count of 1 (a hard-linked substitute is refused where the filesystem reports it), a size within the file's
  bound;
- read to at most its bound plus one byte, and refused if its size changed while read;
- charged against one budget of `MAX_EVIDENCE_BYTES` = 64 MiB for the whole record.

Bounds: `config.json` and `ledger.json` 1 MiB, `world.json` 64 KiB, `final.json` 1 MiB, `manifest.json` 4 MiB, a
JSON-lines line 1 MiB, at most 100 000 inputs and 1 000 000 events. `publish::run_files` (the manifest's digests)
walks the run directory with `lstat` and refuses any symlink or non-regular entry anywhere in it, then digests each
file through the same no-follow open. No `unsafe`: the flags go through `OpenOptionsExt`, the stat through
`MetadataExt`.

## 4b. Safe destinations: nothing replay writes follows a record-controlled path

Every write during a replay obeys one rule: a record directory is untrusted until it has passed every check, and
even then nothing in it is opened for writing by name.

- A **refused** record (undeclared, legacy, unsafe, invalid, outside the registry, a world that would not start) is
  never written into. The verdict goes to the caller (`openswarm replay` prints it) and, when the caller names a
  trusted directory of its own (`--evidence <dir>`, or the live run's own directory), is published there as
  `replay.json` through `publish::publish`.
- A **verified** record (matched or mismatched: every check passed) gets its `replay.json` published into it
  through the same helper, which reaches the destination through its parent directory's verified descriptor
  (`publish::open_dir`: an `openat` walk from `/`, every component `O_DIRECTORY | O_NOFOLLOW`) and keeps that
  descriptor for every step: the temporary created new (`openat` with `O_EXCL | O_NOFOLLOW | O_NONBLOCK`),
  written, fsynced, renamed over the entry (`renameat` on the same descriptor), the directory fsynced. The
  pathname is never reopened after the safe reads, so a parent renamed or replaced by a symlink in between
  refuses rather than being followed. A temporary the call did not create (a collision) is left as it was.
  Logs (`publish::create_new`) are created the same way. A pre-planted `replay.json`, whether a symlink to a victim file
  or a FIFO, is never opened: the rename replaces the entry and the victim is untouched; a FIFO cannot hang
  anything (regression: root's `m1-audit/replay-output-repro.json`, mirrored in the crate's tests).
- An SDK world program's stderr never goes under the record. With an evidence directory it goes to
  `replay-world-program.log` there, created new and no-follow before the world starts (a planted entry refuses the
  replay as `unsafeFile`); without one it is discarded. The record's `logs/` is never created or entered.
- `openswarm run` applies the same rule to its own directory: `spec.toml`, `config.json`, `world.json`,
  `gateway.json`, `edge.json`, the copied client logs, `manifest.json`, `report.md` and `replay.json` go through
  `publish::publish`; `facts/probes/timings.jsonl` and the host logs are created new with `O_NOFOLLOW |
  O_NONBLOCK` in the freshly created run directory, and the three records are fsynced before the seal digests
  them. A pending temporary (`*.pending`) left or planted in the run directory refuses the seal.

## 4a. Sealed root files (host secrets and configuration)

A secret or configuration file a host process opens (an edge secret, a registry pin file, a service credential) is
read under one policy, `sealed::read(path, Expect {profile, gid, max})`, never under the record-file reads above:

| | native profile | dev profile |
|---|---|---|
| owner | uid 0 | the process's own uid |
| mode | exactly 0440 | exactly 0600 |
| group | the dedicated service-only gid, exact | the operator's gid, exact (when given) |
| ancestors | owned by uid 0, never group/other-writable | owned by uid 0 or the own uid, never group/other-writable |

The read is an `openat` walk from `/` (`rustix`, no `unsafe`): each ancestor is opened by one component with
`O_NOFOLLOW | O_DIRECTORY` relative to the one before and judged on its descriptor (a symlink anywhere refuses,
`.` and `..` refuse, nothing is resolved by name twice); the file is opened the same way and judged on its
descriptor: a regular file, `nlink == 1`, the owner, gid and mode above, within its size bound; only then read.
The profile is `OPENSWARM_PROFILE=native|dev` (default `dev`) and is named in the manifest's `provenance.profile`.
`sealed::walk_ancestors` (the bounded `openat` walk), `sealed::judge` (the descriptor checks) and `sealed::open` are
public and documented so the generic service reader, `openswarm-service-auth::sealed` (C10), extends them instead
of being a third copy.
The run's own record files (the writer's own 0600 files) are not under this policy. In M1 nothing in this slice
opens such a file yet (the registry computes its pins from the SDK tree; the edge secret is read by the world
server's tag module); the policy is in place for root's service-auth composition to call or replace.

## 5. Strict validation

`strict.rs` parses with a map-visitor over the raw bytes, never through a generic `Value` first, so duplicate keys
are seen before anything could normalise them: an object at the top (an array where an object is expected is
refused), no duplicate keys at any level, nesting at most 64 levels, at most 1 000 000 values, every number finite
and in range (`NaN`, `Infinity`, `1e999` refused), nothing after the document but whitespace. JSON-lines files:
every line newline-terminated (a torn last line is a truncated record and is refused, not skipped), no blank lines,
each line an object within the line bound. Shape is checked field by field (unknown fields refused; serde's
`deny_unknown_fields` is not relied on):

- `inputs.jsonl`: keys within `seq, t, k, agent, body, why, req`; `seq` exactly the line number (contiguous from 1: a
  wrong `999999`, a gap and a duplicate are refused by line and `seq`); `t` a whole number, not negative, not before
  the previous input's; `k` one of `open | act | close`; an `act` has an `agent` (a plain name) and an object `body`
  and no `why`, and may carry `req`, the edge's request id (a plain name, SPEC §3.2); an `open` or `close` has no
  `agent`, `body` or `req`; an `open` has no `why`.
- `events.jsonl`: keys within `n, seq, t, actor, kind, data, reason`; `n` exactly the line number; `seq` within the
  inputs and non-decreasing; `t` non-decreasing; `actor` and `kind` plain names; `data` present; `reason` text.
- `final.json`: an object; `state` is `closed`; `closeReason` text; `inputs` equals the inputs on disk; `events`
  equals the events on disk (the final cursor).
- the terminal record: `final.json` present, and the input log ends in a `close` input unless the game ended on its
  time limit (a timer, not an input, SPEC §3.5) or never opened (a preflight failure).
- after the replay, every input the engine applied is compared canonically with the recorded one (a body the engine
  would normalise is caught here), then every event and the final state byte for byte after canonical JSON
  (`openswarm_proto::canonical`). The first difference is the verdict's `firstMismatch`.

The lab's `tests/fixtures/lab-market-8` passes these checks unchanged.

## 6. Durability contract (`openswarm-world/src/log.rs`)

Mode `fsync-each-input`, group-commit window 0, recorded in `manifest.json` as
`"durability": {"mode": "fsync-each-input", "groupCommitMs": 0}` so benchmarks state what they measured.

- An input is written and fsynced (`write_all`, then `fsync`) **before** the engine applies anything for it and
  before any reply acknowledges it. The engine's input sink is fallible (`Sinks.on_input: FnMut(&Input) ->
  Result<(), SinkError>`): `Engine::record` builds the candidate record from the counters as they are, the sink
  makes it durable, and only then `Engine::commit` moves `seq`, `last_t` and `now`; on `Err` nothing has changed
  (no world call, no event, no budget or bucket), the reply is `{"ok": false, "error": "not recorded: ..."}`, and
  the engine is **halted**: every later input is refused the same way. `open` records before `opened` and the
  state change; `close` records before the world is told; the failure close an engine logs when its world fails is
  gated too (a failure inside the world's own close call is the one record made after a world call; if that one
  cannot be made the engine halts and nothing is published).
- Timers and an act: the timers due before an act fire inside the act (the lab's order: their events carry the
  sequence number before the act). The act is recorded first, **then** the timers fire, then the act is committed
  (`Engine::input_after_timers`): nothing time-derived is applied before the input that brought the engine to that
  time is durable. A timer that fails the world while the act is reserved records its close with the next
  sequence number after the act.
- Timers and a `close`: a `close` advances the timers **first**, then records the close, then tells the world. So
  the due world timers (their `on_timer` calls and events) have run when a close is refused by the sink; no claim
  of "no state before the close's acknowledgment" is made for them. They are anchored durably by *time*, not by
  the close: a timer's firing is a deterministic function of the recorded inputs and the time the engine was
  advanced to, and replay regenerates it from the next recorded input's `t` (or from `durationS` at the end); a
  run halted by a refused close publishes nothing, and events past the last durable input are not reproduced by
  a replay that stops at it, which is a mismatch, never a success. The order is kept because a game the timers
  close (its time limit, or a failing timer) ended before the close arrived, and that close is then not an input,
  as the lab's engine has it; recording the close first would make a replay's fed failure-close a second input.
  Replay runs the same code over the same inputs and reproduces the order; the lab fixture passes.
- A halted engine (any sink failure) advances nothing afterwards: `advance`, `advance_inner` and `close` return
  at once, so no timer, world call or event follows a durability failure.
- A failed write, fsync or Witness acknowledgment is a `DurabilityError {path, op, source}` and becomes the run's
  fatal error: the reply to that action is `500 {"ok": false, ...}`; an `open` or `close` after it answers `ok:
  false`; no `final.json` is written after it; the engine's thread ends with the named failure; the orchestrator
  records the world server's exit as the run's failure. There is no success receipt. The world server's
  post-apply check (`Core::recorded`) remains only as a second guard; the gate is in the engine.
- A log is created with `O_NOFOLLOW` (never through a symlink), refused if it already holds records, and its
  directory is fsynced after the create. The world server fsyncs the run directory before writing into it.
- `final.json` (and `config.json`): written to a temporary beside it, fsynced, renamed into place, the directory
  fsynced; the temporary is removed on failure. The event log is flushed and fsynced before `final.json` is
  published, so the events the final state counts are on disk first.
- `manifest.json`, `report.md`, `replay.json`, `spec.toml`, `world.json`, `gateway.json`, `edge.json` are published
  the same way by `openswarm run` (`publish::publish`).
- The seams for failure injection are the engine's sink (`Sinks.on_input`), the `InputLog` trait (a Witness
  acknowledgment missed, late or wrong is `op: "ack"`) and the `Backing` trait (write + sync);
  `FileInputLog::with_backing` and `EventLog::with_backing` take one. Tests inject a failed write, a failed fsync, a
  missed Witness acknowledgment and a run directory that refuses the final state's publication, and assert the
  engine's input and event counters and state unchanged, no `ok` reply, no `final.json`.

The seam between the profiles is the `InputLog` trait: `append(&Input) -> Result<Ack {seq, digest}, DurabilityError>`,
called by the engine's input sink before the input is applied, and returning only once the input is durable.

- development: `FileInputLog` writes and fsyncs `inputs.jsonl` in this process and answers the `seq` and the
  sha256 of the exact line it recorded;
- native (root's composition): the world's local journal is replaced by a synchronous sequencer → **Witness** RPC;
  the Witness answers `seq` + digest within a deadline, and a missed, late or wrong acknowledgment is a
  `DurabilityError` (`op: "ack"`) that refuses the input before apply, at the same point a failed fsync does here.
  `openswarm_world::run_with_log(args, Some(log))` takes that implementation; `run(args)` is the development path.
- compatibility with C10's seam (`openswarm-world/src/access.rs` in the transport lane, `dabab88`):
  `WitnessInputLog::append_acknowledged(&Input) -> Result<(), WitnessError>` and
  `WitnessRegistration::{NotRegistered, Registered(Box<dyn WitnessInputLog>)}` plug into the engine's sink
  directly, `on_input: |i| log.append_acknowledged(i).map_err(SinkError::from_error)`: `SinkError` carries the
  message and keeps the typed error (`WitnessError`, or `FileInputLog`'s `DurabilityError` with its `io::Error`)
  as its `source()`, and the engine stops **before** apply on `Err` (the gap C10's note names: a refusal reached
  the sequencer via `fatal` only after the input was applied once). Root integrates the adapter; `access.rs` is
  not edited here.

Group commit: a window would have to keep the same contract (no acknowledgment before the fsync, or the Witness
acknowledgment, that covers the input; recovery replays only acknowledged inputs). None is implemented; the field
exists so a later mode is declared rather than assumed.

## 7. What a completed run requires (`openswarm run`)

A run is `ok` (exit 0, `manifest.outcome.ok`, `report.md` "Outcome: ok") only when all of these hold, in this order:

1. nothing failed in setup, preflight, the run or the endgame (sandboxes stopped with proof, the private directory
   removed, every facts/probes/timings write succeeded);
2. the replay matched through the registry;
3. no process survived the cohort kill;
4. `final.json` is present, strict and `closed` (`publish::final_state`);
5. the gateway's ledger reconciled (`ledger::ledger`). Model access is read from the frozen spec: **disabled**
   (no `[gateway]`, every agent `scripted`, no gateway started) records the evidence
   `ledger: {mode: "no-model-calls", calls: 0, reconciled: true}` with `calls` counted from `spend.jsonl` (any
   call there fails the run); **configured** (any gateway, `mock` included) requires a `LedgerSummary` from a
   `LedgerSource`, the typed seam the gateway crate (C3, owner of `ledger::verify` and its on-disk schema)
   implements over its admin endpoint or a file grant. The Witness obtains that finalisation the same way, never
   from controller-supplied JSON. No source wired is `ledger: not reported` and a failed completion, never a
   fallback. The summary this reader needs, which C3 matches (camelCase on the wire, `deny_unknown_fields`):

   | field | type | requirement |
   |---|---|---|
   | `complete` | bool | true |
   | `reconciled` | bool | `unknownSettlements == 0` |
   | `calls` | u64 | recorded |
   | `heldReservations` | u64 | 0 |
   | `unknownSettlements` | u64 | recorded (each charged at its reservation) |
   | `uncertainSettlements` | u64 | 0 |
   | `budgetViolations` | u64 | 0 |
   | `storageFailures` | u64 | 0 |

   The final M2 gate cannot use dummy fields: a summary with a missing or unknown field is not a summary;
6. the manifest was built with every digest (a binary that cannot be digested is an error, never a placeholder) and
   sealed (`publish::seal`): `files` holds the no-follow digest of every file in the run directory, the manifest is
   published, then the report; if the report cannot be published the manifest is republished with the failure.

A failure anywhere after the manifest was first published republishes it with `outcome.ok: false`.

## 8. What is refused, and why

| refused | why |
|---|---|
| undeclared / unknown / unsupported `recordFormat` | the reader is chosen by the declaration, never guessed from file shapes |
| legacy `arena-*` recordings | they have their own reader; two readers for one directory is how a silent downgrade starts |
| any world outside the registry; a pin that differs | a recording must not choose what runs on the host (M1), and a different SDK is a different world |
| `argv` from `world.json` | never consulted: the registry builds the program |
| symlink, FIFO, device, socket, hard-linked, oversize or changing files; a symlink anywhere in the run directory at seal time | reads are bounded regular files, as the legacy reader required |
| duplicate keys, deep nesting, non-finite numbers, trailing data, arrays for objects, unknown or repeated fields | serde would accept several of these; the record is validated on the raw text |
| sequence, time, kind, field and count faults; a torn line; a missing `events.jsonl` or `final.json`; a log without its close | the record is a complete terminal history or it is nothing |
| an input that did not fsync | a reply must never outlive the record of what it acknowledged |

## 9. Open

- Group commit (§6): declared, not implemented.
- The Witness-backed `InputLog` (§6) and any caller of the sealed-file policy (§4a) are root's; this slice provides
  the seams and the policy.
- Custom worlds and bundles (§3): refused until M4 gives them dedicated guests.
- `lab-echo` (§3): recognised and pinned; starts once C5 links the lab's port into the engine.
- The ledger (§7): `LedgerSource` is implemented by C3's gateway crate and wired by root; until then a configured
  gateway cannot complete a run.
- `--program` on `openswarm replay` is gone (it ran an operator-supplied command); a record from another checkout
  replays through that checkout's registry, or refuses. `--evidence <dir>` names where a verdict and the world
  program's log go (§4b).
