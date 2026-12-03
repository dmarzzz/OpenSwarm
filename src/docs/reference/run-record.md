# The run record

Every run writes one directory, `runs/<run id>/`, and nothing about the run is known except through it. The
run id is `<spec name>-<UTC stamp>`, for example `market-8-20261013t120000z`. The record is append-only
while the run lives, every file is listed with its sha256 in `manifest.json` at the end, and `openswarm
replay` rebuilds the world from `inputs.jsonl` and compares every event before `report.md` is written. A run
whose replay does not match is a failed run, whatever the scores say.

This page lists every file. The protocol each line follows is in
[SPEC §3.8](../../rust/docs/SPEC.md#38-records-the-run-directory) and, for the native profile's strict
records, [`RUST_RECORDING.md`](../RUST_RECORDING.md).

## The directory

| File | Written by | What it holds |
|---|---|---|
| `spec.toml` | orchestrator, at start | the spec exactly as given |
| `plan.json` | orchestrator, before the first guest starts | what the run is about to start ([`LIVE_API.md` §5.3 `run.plan`](../specs/LIVE_API.md#53-kinds)): the `rid`, the directory's name as `sourceName`, the agents' slots, services by name, the image, and `world.state` (the engine config's `{every, maxBytes}`) when the run records world state; never an endpoint, port, socket or key path |
| `config.json` | orchestrator | the resolved world config the engine was started with, plus `clock.epochMs` |
| `world.json` | orchestrator | the world program's argv, where it came from (dev or installed) and the sha256 of its source |
| `edge.json`, `gateway.json` | orchestrator | the host processes' configs: paths and limits, never a key or the edge secret |
| `inputs.jsonl` | world server | the input log: every `open`, `act` and `close`, one per line, numbered by `seq`. The one source of truth for the game |
| `events.jsonl` | world server | the event stream: everything the world said happened, numbered by `n`, each stamped with the `seq` that caused it |
| `final.json` | world server | the final state at the close |
| `world/state.jsonl` | world server, when the run records world state (`world.state`) and the world has `state()` | the world state record: snapshots and diffs of the world's own state, keyed by its move number ([below](#the-world-state-record)) |
| `stats.jsonl` | world server | world-server metrics every 2 seconds |
| `access.jsonl` | edge | one line per request an agent made through its socket: agent, method, path, status, bytes, latency |
| `connections.jsonl` | edge | one line per agent connection opened, closed or refused, with the agent's slots held at that moment; a close carries how long the slot was held, the requests carried, the idle time since the last one and what ended it. A diagnostic that never stops the run: at its cap or on a write failure it ends with a `truncated` line ([`EDGE.md`](../../rust/docs/EDGE.md#connectionsjsonl)) |
| `spend.jsonl` | gateway | one line per model call: agent, model, raw prompt and completion tokens, outcome. The name is historical; nothing in it is money |
| `ledger.jsonl`, `ledger.json` | gateway | the durable request journal the gateway rebuilds its rate limits from, and its reconciled summary |
| `bodies.jsonl` | gateway, when `gateway.record_bodies` is on | every settled call's request and reply bodies |
| `facts.jsonl` | orchestrator, from each guest's root | ready, probe results and survivors, as `swarm-init` reported them over the facts socket, with the agent and `atMs` |
| `probes.jsonl` | orchestrator | every confinement probe and its result, per guest, before the world opened |
| `timings.jsonl` | orchestrator and guests | start and start-to-ready per guest on the host side; boot, ready and runner on the guest side |
| `replay.json` | `openswarm replay` | the verdict: whether a fresh engine reproduced every event and the final state, and where it first diverged if not |
| `manifest.json` | orchestrator, last | versions, the `rid`, outcome, the digests of the image, the binaries and the world, the stop proofs, for an archived run (`[archive] enabled`, not opted out) the machine (`host`: `os`, `osVersion`, `kernel`, `arch`, `cpu`, `cpus`, read at the seal, each present only when read) and the sha256 of the project's `openswarm.lock` when it has one (`lock.sha256`), and the sha256 of every other file in the directory |
| `report.md` | orchestrator, after the manifest | what happened, in one page; `openswarm report` writes it again from the record |
| `logs/world-program.log` | world server | the world program's stderr |
| `logs/{world,edge,gateway}.log` | each host process | its stderr |
| `logs/<agent>.log` | `process` sandbox only | the client's own stream, capped. A VM's log stays in the VM |
| `live/` | `openswarm collector` | the ordered event stream, run row and snapshot the live API serves while the run is open ([`LIVE_API.md`](../specs/LIVE_API.md)), and its projections: `calls/`, `perf/`, and `state/` (the world state record as `state.jsonl` with a snapshot index `snapshots.jsonl`, for `/state?at=n`). On a leased host the final collector pass runs after the evidence export, so an exported record's `live/` lacks it; the pushed bundle has it |
| `archive/bundle.tar.zst` | `openswarm collector`, after the seal, only with archiving on | the archive bundle: the run as one file for an archive service ([below](#the-archive-bundle)) |
| `archive/push.json` | `openswarm run` (a development run) or `openswarm archive push` (on a host), after the push | the push receipt ([`ARCHIVE_CONTRACT.md` §5.3](../specs/ARCHIVE_CONTRACT.md#53-push-a-run)): `rid`, `object_key`, `size`, `digest`, `etag`, `pushed_at`, `notice` (202, 409 or `failed: <why>`), one shape for both |
| `archive/backfill.json` | `openswarm archive backfill`, after the push | the backfill receipt (`openswarm.archive-backfill/1`): `rid`, `hostKey`, `sourceName`, `source` (the run directory as `<project>/runs/<id>`), `host` (the machine name the controller registers), `hostRetired` (whether the host was retired on OpenSwarm's own readback), `at`, and `push`, the push receipt above. Written in the run directory given (for a target run, beside `run.json`); a second backfill skips a run whose receipt says 202 or 409, unless `--recheck` |
| `diag/<service>.jsonl`, `benchmark/decisions.jsonl`, `benchmark.json`, `live/perf/` | probes, the gateway, the trial supervisor, the collector | the performance data of [`PERF_DATA.md`](../specs/PERF_DATA.md): specified (#8 A14), written by no binary yet (#8 A15) |

Sockets and the edge secret live in a private 0700 directory outside the record and are removed at the end.
Nothing in the record can be used to impersonate an agent or call a provider.

## What the record proves

- **The game.** `inputs.jsonl` is the whole game. Any reader with the engine and the world's source can replay
  it; `replay.json` says the orchestrator did and what it found.
- **Who did what.** Every input names its agent, and the agent's name was stamped by the edge from the socket
  the request arrived on, never from anything the guest sent.
- **Confinement before play.** `probes.jsonl` holds every probe's result. A run with a failed probe never
  opened the world, so a record with events is also a record of probes that did not fail. A probe with
  `ok: true` and a detail starting `skipped` ran no check: the process provider records every guest probe
  that way. The terminal and `report.md` count passed, skipped and failed probes from this file with one
  function, and never count a skipped probe as passed. Under `apple` or `firecracker` every guest owes its
  kind's required set (`openswarm_proto::probes`: 26 for an agent guest, 20 for a world guest). A guest that
  became ready with a required probe missing, skipped, failed or reported twice with different outcomes, or with a
  probe outside its set, never let the world open, so an opened run's record holds every required probe passed
  for every guest. Under `apple` the count adds `M missing`: the agent guests' required probes (`agent-1` to
  `agent-N`) that no record from that guest names. It covers agent guests only; a local run's world is not a
  guest.
- **Confinement on a native host.** The native controller (`openswarm run --deployment`) writes no
  `probes.jsonl` and no `report.md`. It counts root's probe facts per guest (every agent, the live and the replay
  world) against each guest's required set with the same `ProbeSummary`, and shows one value in three places:
  the line `openswarm run: probes: P passed, S skipped, F failed, M missing` in its log
  (`controller/evidence/controller-run.log`) before the world opens, covering the live side only; the end of its
  final line, covering every selected guest; and `controller.json` (the final line and counts as
  `probes.line` and `probes.summary`, the open line as `probes_at_open_line`, and both counts under
  `drive.probes` and `drive.probes_at_open`). A guest that never started counts its whole set missing. Every
  probe record is counted, so on a refused run the counts may exceed the required total (a repeated or an
  unknown probe counts too). `openswarm run --on` prints the open line while the run lasts (read by
  the progress probe) and the final line after the export, from the export's `controller.json`; the run's
  `run.json` `results` carry it as `probes` and `probe_counts`. A complete 3-agent run reads
  `98 passed ... 0 missing` at open and `118 passed, 0 skipped, 0 failed, 0 missing` at the end
  (3 x 26 + 20 + 20).
- **A clean end.** `manifest.json` carries each guest's stop proof: `swarm-init`'s survivor report (there must
  be none) and the provider's own read-back that the sandbox is gone.
- **Model usage.** `spend.jsonl` and the ledger record raw tokens and outcomes per agent. There is no price
  anywhere in the record; the operator's bill is the provider's.

## The world state record

`world/state.jsonl` holds the state of the game as the world itself defines it (a board, a job list), so a reader
sees the game at any move without replaying it. The world server writes it when the engine config carries a
`state` object (`openswarm run` adds `{"every", "maxBytes"}` from [`world.state`](spec.md#worldstate),
`world.state_every` and `world.state_max_bytes`) and the world answers the `state` call
([SPEC §4.3](../../rust/docs/SPEC.md#43-world-protocol-engine--world-program-json-lines-on-stdinstdout)); otherwise
the file does not exist. The plan names the request as `world.state`; a world that answers no state at the open
(no `state()`) gets no file, and the world server logs a warning saying so. On a native host the same file is
`public/world/state.jsonl`. The writer is
`src/rust/crates/openswarm-world/src/state.rs`.

The move number `n` counts the actions the world accepted (a refused action, a `say` and a timer are not moves). The
record has a snapshot after the open (`n` 0), after every `state_every`-th move and at the close, and a diff after
every move, when the world answers one; on a move that takes a snapshot the diff line comes first, then the snapshot. One JSON object per line, `n` never decreasing:

```json
{"n": 1024, "kind": "snapshot", "t": 1760000000000, "g": 51234, "state": {"boards": {"shared": {"0": "1111"}}}, "digest": "sha256:<64 hex>", "point": "move"}
{"n": 1025, "kind": "diff", "t": 1760000000020, "g": 51254, "state": {"boards": {"shared": {"0": "1131"}}}, "digest": "sha256:<64 hex>"}
```

| Field | Meaning |
|---|---|
| `n` | the world's move number when the line was taken |
| `kind` | `snapshot` (the whole state) or `diff` (a JSON merge patch, RFC 7396, from the state before the move to the state after it) |
| `t` | the world server's clock (unix ms), as the input log's `t` |
| `g` | game ms since the world opened |
| `state` | the snapshot or the diff, a JSON object; `null` on a skipped line |
| `digest` | `sha256:<hex>` over `state` as canonical JSON (sorted keys, no spaces, as Python's `json.dumps(sort_keys=True, separators=(",", ":"))`); `null` on a skipped line |
| `point` | snapshots only: `open`, `move` or `close` |
| `skipped`, `bytes` | on a line that records a snapshot or diff that was not kept: why (`too-large`, a snapshot over `state_max_bytes` or a diff over 64 KiB; `queue-full`, the writer fell behind; `world error: ...`) and, when known, its size |

The state at move `n` is the last snapshot at or before `n` with every diff after it up to `n` applied in order. A
skipped diff between them leaves move `n` unknown; the next accepted move after a `queue-full` line takes a snapshot,
and the record is whole again from there. A skipped snapshot (`kind` `snapshot`, `state` null) is no gap: the diff
at its move came before it, so readers carry on from the state they hold. The record is written by a thread beside the sequencer, never on its
per-event path: a full queue skips a line rather than wait, and a write failure is logged and never fails the run.
The file is complete before `final.json` is published, the manifest digests it like every record, and `openswarm
replay` asks the replayed world for its state at every kept snapshot's move and point and requires the same digest,
and that every snapshot's digest is its own state's; either difference is a mismatch, `what: "state"`, with the
record's line as `index`. Diffs are not compared.

## What the record does not prove

- Isolation. Passed probes show the guest had no route out and could not forge identity when the probes ran;
  they are not a security audit of the sandbox, and a `docker` or `process` record says so
  (`securityAcceptance: false`, `sandbox.reason`).
- Anything about the model. A record shows what an agent did, not why; `bodies.jsonl` holds the request and
  reply text when recording was on.
- The host after the run. On a leased host, the export below plus OpenSwarm's own read-back of the host's
  address are the only evidence of teardown.

## Run identifiers

A reader meets four shapes of run id, each minted by a different component (formats read from the code on
2026-10-14; the file that mints each is named in its row).

| Shape | Example | Minted by | Where it appears |
|---|---|---|---|
| `<spec name>-<UTC stamp>` | `market-8-20261013t120000z` | `openswarm run` without `--on`: `openswarm_record::run_id` (`src/rust/crates/openswarm-record/src/lib.rs`) joins the spec's `name` (1 to 48 of `[A-Za-z0-9._-]`, not starting with `.`) to the UTC start as `yyyymmdd` `t` `hhmmss` `z`, lowercase | the development run directory `runs/<run id>/`; the path given to `openswarm replay`, `report` and `compare`; the gateway's ledger binding (`gateway --run`, default the run directory's name); the collector's `rid` today (below) |
| `r<mmdd>-<hhmmss>` | `r1015-022654` | `openswarm run --on TARGET`: the host workflow (`src/host/oswhost/deploy.py`) writes `r` and the controller's local clock, month, day, hour, minute, second | `openswarm ps` (the `RUN` column), `openswarm logs RUN`, `openswarm stop RUN`; a bare id to `openswarm compare` names `runs/<id>/` (`src/rust/bin/openswarm/src/compare.rs`); the project's `runs/<id>/export/`; the run record in the user's state (`~/.local/state/openswarm/projects/…/runs/<id>.json`); on the host, `/var/lib/openswarm/<id>` and `/etc/openswarm/deployments/<id>` |
| operator-chosen | `trial-3` | the operator: `openswarm-host setup NAME` (`src/host/oswhost/cli.py`), or `--id` on the host workflow's `deploy-run` (`openswarm run` does not expose it) | `.runs/host/<id>/` with the step receipts ([`DEPLOY.md`](../DEPLOY.md#the-steps-and-their-receipts)), and the same host paths as the row above |
| `rid` | a ULID (`01M52HXAJ0BRMJXDQH542GA5Y2`), or `imp-<hex>` | a ULID ([`LIVE_API.md` §3](../specs/LIVE_API.md#3-routes) owns what it is and the `imp-` rule), minted at the plan by `openswarm run` (`openswarm_record::rid`, `src/rust/crates/openswarm-record/src/rid.rs`) when it makes the run directory, and by the host workflow (`mint_rid` in `src/host/oswhost/core.py`) when `run --on` plans a run | `plan.json` (`rid`, with the directory's name as `sourceName`), `manifest.json`, every event envelope, `row.json`, the snapshot, the stream's `hello`, `GET /v1/runs/{rid}`; for a host run, `runs/<id>/run.json` and the run record in the user's state (`rid`), and the host run's `config.json`. The row's `name` is the directory's name |

The two host-side shapes obey one rule, checked by `src/host/oswhost/core.py` (`RUN_ID`) at `setup` and by
`deploy.py` at `run --on`: 2 to 24 of `[a-z0-9-]`, starting with a letter and ending with a letter or digit;
registration caps the length at 24 so the host's group names fit. A development run id is not valid there: a spec
name may carry uppercase letters and dots and the whole id may reach 64 bytes.

Status (2026-10-16): a development run's rid is minted at the plan and reaches `plan.json`, the manifest, every
event and the row; a host run's rid is minted by the controller at the plan and recorded in the user's state, in
`runs/<id>/run.json` and in the host run's `config.json`. The native host's own record (`public/plan.json`, N2) does not
carry it yet; that lands with native publication (OpenSwarm #8 A9). The provider resolves `/v1/runs/{rid}` by the row's
`rid` first and the directory's name second, so a run collected before this still loads under its name.

## The archive bundle

With `[archive] enabled = true` ([`ARCHIVE_CONTRACT.md` §3](../specs/ARCHIVE_CONTRACT.md#3-turning-it-on)), or
`openswarm collector --archive`, the collector writes `archive/bundle.tar.zst` once the run is sealed and its live
data is final: a deterministic ustar (members in the order below, mode 0644, uid and gid 0, every mtime the seal
time, no record padding after the two zero end blocks) compressed with zstd level 3, long-distance matching and a
2^27 window, so `zstd -d --long=27` and `bsdtar` read it. The same sealed run written again gives the same bytes.

A run that failed, was interrupted or never sealed gets a bundle too (#8 A13), from the same allowlist through the
same screening, labelled `partial` with its first failure. A sealed run whose seal says `outcome.ok: false` (the
development manifest's or the native `public/seal.json`'s) is partial with the seal's `phase` and `why`. A run that
ended without a seal is packed by `openswarm collector RUN --final` (the native host's collector unit, and
`openswarm run` after its own seal step) from what was recorded by then: its kind is `unsealed`, every member's
mtime is the pack time, `sealedAt` is null, and the bundle is not byte-reproducible. A failed run whose plan was
never written has no archive policy to read, and gets no bundle.
The writer is `src/rust/crates/openswarm-collector/src/bundle.rs`. Neither `archive/` nor `live/` is part of the
record: the manifest does not list them.

| Member | From | Notes |
|---|---|---|
| `plan.json` | the snapshot's `plan` | the plan as the API serves it, one JSON line |
| `stream.jsonl` | `live/stream.jsonl` | byte for byte, up to the cursor's committed bytes |
| `row.json`, `snapshot.json` | `live/` | final |
| `calls/bodies.jsonl` | the record's `bodies.jsonl`; on a native run the gateway's byte copy `public/bodies.jsonl` | only when `archive.bodies` is on and its bytes have the manifest's digest (on native, the seal's `public/bodies.jsonl` entry); unscreened, since the digest binds its bytes and the gateway already redacted the key and recorded no header ([`LIVE_API.md` §9.2](../specs/LIVE_API.md#92-call-bodies)); `calls/stopped.json` from `live/calls/` when present |
| `perf/samples.jsonl`, `perf/summary.json` | `live/perf/` | when present, which is never on a native run (below); reserved, when present: `perf/entities.json`, `perf/spans.jsonl`, `perf/coverage.json`, `perf/observations.jsonl` |
| `verify/replay.json`, `verify/ledger.json` | the record | the verifiers' results, whole; `verify/cleanup.json` is the manifest's `stops`, `stopErrors`, `hostStops` and `hostUsers`. Screened like the record, which touches path tokens only, never a verdict |
| `coverage.json` | `live/coverage.json` | when present: the collector's coverage matrix (`openswarm.coverage/1`), which sources it expected and found |
| `provenance.json` | the record | what the run ran on (`openswarm.provenance/1`, [below](#provenancejson)), always written |
| `record/<file>` | the record | every file of the allowlist (`RECORD_FILES` in `bundle.rs`: on a development run the spec, configs, `plan.json`, the JSONL records, `final.json`, `replay.json`, `manifest.json`, `report.md` and the host services' logs; on a native run the `public/` projections, `public/lifecycle.jsonl`, `public/plan.json`, `public/seal.json`, `public/calls.jsonl`, `public/access.jsonl` and every file of `public/world/`), screened. Never `bodies.jsonl` or `public/bodies.jsonl` (under `calls/`), an agent's log, `secrets/`, a drive or the kit |
| reserved, when present | the record | `benchmark/decisions.jsonl`, `benchmark.json`, `state.jsonl` (from `world/state.jsonl`), `evidence/checkpoints.jsonl` |
| `bundle.json` | the writer | last |

Screening replaces, inside any string, a token that is an absolute path to a key, secret or socket (`.key`,
`.secret`, `.pem`, `.sock`, or under a `secrets/` or `keys/` directory), a loopback or wildcard `host:port` endpoint
or a `unix:`/`tcp://` endpoint, by `<redacted:path>`, and anything shaped like a provider key (`sk-...`) by
`<redacted:key>`. An ordinary host path (a world program's argv) stays. A file in which nothing matched is byte for
byte the record's file and keeps the manifest's digest. The rules are `src/rust/crates/openswarm-collector/src/screen.rs`.

`bundle.json` (`openswarm.bundle/2`), the fields an archive service reads:

| Field | Meaning |
|---|---|
| `schema` | `openswarm.bundle/2` |
| `rid`, `sourceName` | the run's id and the directory's name ([Run identifiers](#run-identifiers)) |
| `layout` | `dev` or `native`: which record the writer read |
| `sealedAt` | the seal, unix ms, the mtime of every member; `null` for a run that never sealed (its members carry the pack time) |
| `digest` | the run digest: the row's `digest`, over the manifest's file table, on a native run the `files` table of `public/seal.json` ([`LIVE_API.md` §3.2](../specs/LIVE_API.md#32-run-rows)) |
| `bundleDigest` | `sha256:<hex>` over the members as `<name>\t<sha256>\n` lines sorted bytewise by name, `bundle.json` itself excluded |
| `members` | in tar order: `{name, size, sha256, schema}`; `schema` is a string or `null`: the member's own (`openswarm.events/1` for the stream, the plan's and snapshot's `schema`, `openswarm.seal/1` for the seal), the record format's id (`openswarm-run/1`, `config.json`'s `recordFormat` as `name/version`) for a development run's `record/` members, else `null` |
| `partial` | `true` when the run failed, was interrupted or never sealed; `false` for a completed run. Added in #8 A13; a reader of an older bundle takes its absence as `false` |
| `failure` | the run's first failure when `partial`, else `null`: `{kind, message, atMs}`, `kind` the seal's `outcome.phase` (`setup`, `agent`, `replay`, `ledger`, a native drive phase, ...) or `unsealed`, `message` the seal's `outcome.why` (a fixed sentence for `unsealed`), `atMs` the seal time (the record does not time the failure itself) or, for `unsealed`, the pack time |
| `missing` | expected members that could not be written (for example `calls/bodies.jsonl` whose bytes did not match the manifest) |
| `receipts` | the member that holds the run's lifecycle receipts, once: `record/public/lifecycle.jsonl` (one line per receipt, N1) on a native run when it is a member, else `null`. A development run has no lifecycle helper and says `null`. The receipts themselves (`evidence/receipts` and the helper's byte copy of them) are root's private record and never members; the host export carries them ([below](#the-export-of-a-host-run)) |
| `records` | the manifest's `files` table, `{name: "sha256:<hex>"}` (on a native run the seal's, named `public/<file>` like the `record/` members), so a screened member's original digest is known |
| `screening` | `pathToken`, `keyToken`, and `replacements`: `{member, key, kind, count}` per member, JSON key (`null` for text) and kind (`path` or `key`) |

The digest the archive notice and the teardown gate compare is the sha256 over the file's bytes, not `bundleDigest`
([`ARCHIVE_CONTRACT.md` §5.3](../specs/ARCHIVE_CONTRACT.md#53-push-a-run)); the provider serves it as the file's
`ETag`.

### `provenance.json`

What a run ran on (`openswarm.provenance/1`, #8 A5), gathered by the collector when it writes the bundle from what the
run directory already holds: a development run's manifest, `world.json`, `config.json` and `spend.jsonl`; a native
run's `public/seal.json`, `public/plan.json` and `public/calls.jsonl` and nothing else under the run. Both take the
image and the agents from the bundle's `plan.json` and read `benchmark.json` when the run has one. A field the run's
kind does not have, or whose source is missing, is absent, never null and never guessed. Every digest is
`sha256:<64 lowercase hex>`. The writer is `src/rust/crates/openswarm-collector/src/provenance.rs`; on a native host,
the controller gathers `seal.json`'s `provenance` after every guest stopped (`native_provenance` in
`src/rust/bin/openswarm/src/native/controller.rs`). The manifest's `host`, `lock` and `sandbox.image.launchesDigest` and the seal's `provenance` are
written only for an archived run, so with `[archive]` off the record is as before; a bundle forced by `openswarm
collector --archive` for such a run carries only what the rest of the record holds.

| Field | Development run | Native run |
|---|---|---|
| `schema`, `rid`, `sourceName`, `layout` | `openswarm.provenance/1`, the bundle's rid and name, `dev` | the same, `native` |
| `openswarm` `{version, commit, sha256}` | the manifest's `openswarm` and `binaries.openswarm.sha256` | the controller's own version and commit; the registered `openswarm` artifact |
| `kit` `{digest, source, commit}` | absent: a development run has no kit | the controller's lock pins, from the `claims` the host workflow writes into `/etc/openswarm/deployments/<run>/config.json` beside the descriptor (a file, not flags, so an older baked controller ignores them instead of refusing the run); source and commit only when the lock pins the kit the run used. A claim, not checked on the host |
| `lock` `{sha256}` | the sha256 of `openswarm.lock` beside the spec, read at the seal | the same `config.json`'s `claims.lock_sha256`, a claim |
| `world` `{name, entry, api, bundleSha256, sourceSha256, specSha256, seed, params}` | `world.json`: name, `entry` (a built-in's name, a file world's `<module>:<Class>`), `sourceSha256` (the SDK package and the world file, `world.json`'s `source_sha256`), a guest world's `bundleSha256`; `specSha256` from the manifest's file table; `seed` from the plan; `params` from `config.json` | the registered declaration's `entry` and `api` (without one, `entry` is the live world recipe's bundle entry or built-in name in `helper.json`); `bundleSha256` from the root-owned `witness.json`; `specSha256`, the admitted descriptor's spec digest, checked against the spec's bytes at admission; `params` from its resolved engine config; the spec's name and seed |
| `sdk`, `python` `{sha256}` | a guest world's pins in `world.json`, else absent (the SDK is inside `world.sourceSha256`) | the image's SDK wheel and interpreter, from `witness.json` |
| `image` `{reference, digest, digestOf, launchesDigest}` | the plan's image; `digestOf` from the manifest: `oci-manifest` for an OCI manifest digest; `launchesDigest` from the manifest's `sandbox.image.launchesDigest`, which the seal reads from the image build's `inputs.json` (`src/rust/scripts/build-guest.sh`, in the checkout's `.runs/guest-image/`) only when its `image_manifest_digest` equals the plan's digest. The link between the two image identities is made only when those build inputs are present (a development checkout with `OPENSWARM_DEV_ROOT` and the build that made this image); otherwise it is absent, and never taken from guest output | the plan's image; `digestOf: rootfs`, the sha256 of the registered root filesystem file; `launchesDigest`, the image's launch manifest digest from `helper.json`, the identity a dev build's `inputs.json` also records |
| `vmm` `{firecracker {sha256, version}, jailer {sha256}, kernel {sha256}}` | absent | the registered artifacts; `version` from the pinned binary's `--version` (2 s and 64 KiB at most; absent on any failure) |
| `artifacts` | absent | every registered artifact by name: the world image, the pinned clients, the helpers |
| `host` `{os, osVersion, kernel, arch, cpu, cpus}` | the manifest's `host` | the controller's reading on the host |
| `agents[]` `{agent, client {name, sha256}, model {requested, served}}` | the plan's client and model per agent; `served`, the distinct models of the calls the gateway settled with a 2xx status in `spend.jsonl` | the same from `public/calls.jsonl` (`phase: settled`); `client.sha256`, the registered artifact of that client's name |
| `agentsServedComplete` | false when a cap stopped the read of the calls file (256 MiB, 16 models per agent, 10,000 agents) | the same |
| `benchmark` `{sha256, campaign, trial, role}` | the sha256 of `benchmark.json` and its names ([PERF_DATA §10](../specs/PERF_DATA.md#10-the-trial-manifest-openswarmbenchmark1)) | the same, from `public/benchmark.json` |
| `components[]` `{kind, name, digest, version, role, field}` | every digest above as one row, `field` the dotted path it came from, so an archive indexes runs by component | the same |

The agent of a served model is the gateway's, stamped from the edge's identity, never a guest's claim. `served` is
the model the gateway forwarded for a settled call; the provider's reply names a model too, which no record keeps
today. A development run has no client sha256: the client is inside the image, whose digest is in `image`.

## The export of a host run

`openswarm run --on TARGET` brings a sealed copy of the host's record back as `runs/<run>/export/`: every file
above, copied only after the host's `manifest.json` was verified and each file's hash matched it, with
`lineage.json` beside it (the lock's lineage, copied as a claim). The export holds the lifecycle receipts once,
under `evidence/receipts/`: the helper's state directory (`helper/`) is its recoverable copy of the same
`event-*.json` bytes plus `helper.lock`, so the host compares the two before packing and the export carries
`helper/` only when they differ. It carries the world's `stats.jsonl` from `public/world/` (N3), or from
`world/` for a kit from before N3, and the edge's `edge/connections.jsonl` when the host has one (never counted
missing: a kit from before the edge wrote it has none). The export's `manifest.json` (`openswarm.host.export.v1`) says where:
`receipts` is `{path, helper, helper_path}` with `helper` `same`, `differs` or `absent` (`null` when the host did
not say) and `helper_path` set only when `helper/` was carried; `world_stats` is the stats file's path in the
export, or `null` when the host had none. The host workflow's own receipts
(`receipts/<nn>-<step>.json` with `proves` and `does_not_prove`, `service-stop.json`,
`host-cleanup.json`) live under `.runs/host/<run id>/` and are described in
[`DEPLOY.md`](../DEPLOY.md#the-steps-and-their-receipts). `openswarm compare` reads an export like any
record, checking every file against the export's manifest before it labels the run.

Earlier copies under `.runs/host/<run id>/` are kept, never deleted:

| File | Writer and scope |
|---|---|
| `export/evidence.N.tar.gz` | `export`: the archive of an earlier export of the same run, moved aside before the next fetch (N from 1, `.1` the earliest); the current `manifest.json` names the one it kept as `kept_earlier_archive`. |
| `salvage/salvage.tar.gz`, `salvage/salvage.N.tar.gz` | `salvage`: unverified diagnostics; earlier copies are moved aside the same way, so a later failed fetch leaves them in place. |
| `recovery/recovery.json` | `recover`, schema `openswarm.host.recovery.v1`: `first_failure` (step, receipt, error), `ownership` (the host script's `verdict` and `why`, and what the descriptor, controller keys and controller state were read as), `service_stop`, `host_cleanup` (the `cleanup_check.py` readback), `diagnostics`, `refusal`, `deadline_s` and `unresolved`, a list of `{what, why}` entries. `accepted` is always false. |
| `recovery/recovery.N.json` | `recover`: an earlier attempt's record. |
| `recovery/salvage.tar.gz`, `recovery/salvage.N.tar.gz` | `recover`: the `salvage` diagnostics taken during recovery, unverified. |

### The run record and progress file in the user's state

`openswarm run --on` keeps one JSON object per run in the user's state, `runs/<id>.json` under the project's
state directory (`src/host/oswhost/deploy.py`), and `openswarm ps` reads it. It is the controller's own
bookkeeping, not evidence: nothing in it is sealed or verified. `state` moves through `starting`, `kit`,
`setup`, `running` and `exporting` to `completed`, `inert`, `failed`, `interrupted`, `stopped`, `recovered` or
`gone-with-host`; `run`, `stop` and `down` write it. `recovered` is a run whose process died before `execute`,
recovered by `openswarm stop` (`failed` when that recovery refused or left something unresolved); `gone-with-host`
is a run still in flight when `down` confirmed its lease destroyed
([`DEPLOY.md`](../DEPLOY.md#recovery-before-execute-ended)). `pid` and `pid_identity` (the process's start time and
command, as `ps` prints them under `TZ` `pid_identity_tz`; a record without it was read in the shell's own zone)
tell `ps` whether the run's process is still the one that wrote it. `stop` holds `runs/<id>.stop.lock` while it
works and leaves `runs/<id>.stop` as its marker.

While the run phase lasts, the controller polls the host every 10 s (`PROGRESS_POLL_S`, each poll bounded by
`PROGRESS_TIMEOUT_S`, 30 s) and writes the run's progress file, `progress/<id>.json` beside `runs/`, atomically.
It never writes the run record, so a heartbeat cannot undo what `stop` or `down` recorded, and it stops writing
and polling once the run record holds a terminal state or `stop` has left its `runs/<id>.stop` marker. The file
stays after the run as the last thing the controller saw.

| Field | What it holds |
|---|---|
| `id` | the run id |
| `phase`, `phase_at` | the host workflow step that started last (`register`, `egress`, `execute`) and when, UTC `YYYY-MM-DDTHH:MM:SSZ` |
| `heartbeat_at` | when a poll last answered, UTC; absent until the first one does |
| `failed_polls` | polls in a row that did not answer, or answered a malformed summary, since the last heartbeat |
| `progress` | that poll's summary: `ready`, `agents_seen`, `acting` (agents with a world event), `actions`, `calls`, `input_tokens`, `output_tokens` (raw usage, information only), and the per-agent split below; the controller keeps only well-formed counts and at most five printable names of at most 80 characters per list |

The per-agent split comes from authoritative records only, never from an agent's own text: each agent's state
from the lifecycle helper's `public/lifecycle.jsonl`; when it last acted from the Witness's `witness/inputs.jsonl`;
and when it last made any request from the edge's `public/access.jsonl` (a world `wait`, which the world caps at
25 s, a view, an act, a model call) and the gateway's `public/calls.jsonl` and `gateway/spend.jsonl`. `world` is
`waiting`, `open` or `closed` (the input log's `open`; the input log's `close` or the world's own `close` event in
`witness/events.jsonl`). `classes` counts every agent as one of `starting` (not yet `running`), `acting` (an
input sequenced within the threshold), `waiting` (running, and the world is not open, or the agent made a request
or started within the threshold), `finished` (running, the world open, and it spent its episode allotment: its
`episode` lifecycle facts reached the spec's `agents.episodes` and its `done` fact says `runner exited 0`; no
request is due, and the helper's state stays `running` until the stop), `stalled` (running, the world open, not
finished, and no request, input or model call for over `stall_after_s`, 120 s, `STALL_AFTER_S`, counted from the
latest of those, the open and its start), `stopped` and `failed`. Both facts are root's observations in the guest,
never the runner's or the agent's words. The runner exits 0 on every clean stop (episodes spent, world closed,
model budget spent, and "world gone" after its edge reads kept failing); only the first reaches the allotment, so
an agent whose edge path died mid-game and one whose `done` has another reason stay under the stall threshold. A
spent model budget stays under it too, unless the budget ran out in the final episode of the allotment: that agent
reads `finished`, correctly. `stalled`, `failed` and `finished` name at most five agents each (a failed one with
the helper's failure code), and `stalled_count`, `failed_count` and `finished_count` count them all; a progress
file written before `finished` existed reads as 0 finished. A kit whose host has no `public/lifecycle.jsonl` gives
helper states keyed by an opaque handle the Witness does not know: `stall_check` is then `false`, running agents
are counted only as `ready`, and no stall is claimed. The threshold is a heuristic measured on two 100-agent runs
(`STALL_AFTER_S` in `deploy.py` names them), and the progress line and `ps` say so. Every time it compares (the
Witness's `t`, the helper's `atMs`, the edge's and the gateway's `at_ms`, and now) is the run host's own wall
clock, so the controller's clock never enters an idle time; a step of the host clock during the run shifts every
idle time by that step. The probe reads only the lines added since its last poll, at most 32 MiB per file per
poll, and keeps its offsets in `/run/openswarm-progress/<id>.json` on the host (tmpfs, outside the sealed run
directory). A file that was replaced or shrank, or a state file the probe cannot use, starts every file over from
byte 0; while lines are still unread after a poll, `progress` says `catching_up: true`, `stall_check` is `false`
and no agent is named stalled. One probe per run reads at a time (a non-blocking lock); a second one answers at
once and counts as a failed poll. The controller removes the run's probe state when the run phase ends; a
controller that died leaves it until the next probe of any run on that host removes files untouched for a day, or
the host goes.

`ps` shows a running run's heartbeat age (from `phase_at` before the first heartbeat) in its `SEEN` column and
marks it `running (stale)` when that age is over 50 s (`STALE_AFTER_S`: while every poll answers, heartbeats are at
most one interval plus one poll timeout apart, 40 s, and one more interval is allowed, so a run reads stale only
after a poll failed or hung). `ps --json` adds `phase`, `heartbeat_at`, `heartbeat_age_s`, `stale` and
`failed_polls` to a running run's row, plus `catching_up`, with `stalled`, `stalled_count`, `failed_agents`,
`failed_count`, `finished` and `finished_count` from the last heartbeat's `progress`; the text output names them
under the table, finished agents on a line of their own. A running run whose `runs/<id>.stop`
marker exists reads `stopping`, never stale. A run whose controller process is gone shows `(process gone)`
instead, until `stop` or `down` records a terminal state.

### Private startup diagnostics

Native setup and startup diagnostics are advisory measurements, separate from
lifecycle authority, replay and the public collector record. These files do not
implement the [performance data contract](../specs/PERF_DATA.md). Missing records,
loss, publication failures and incomplete intervals mean unavailable coverage.
Detailed capture is off by default. The controller uses
`OPENSWARM_SETUP_PROFILE=1`; the native helper and world service use
`OPENSWARM_LIFECYCLE_STARTUP_PROFILE=1` and `OPENSWARM_WORLD_STARTUP_PROFILE=1`
in their own process environments. These private diagnostic switches do not
change the spec or any security gate.

| File | Writer and scope |
|---|---|
| `export/setup-profile.json` | Controller summary of the setup receipts' `setup_profile` fields, schema `openswarm.host.setup-profile.v1`. Unsealed and outside the native archive, but included in the controller export manifest. Named client transport intervals include SSH and remote execution; separate remote intervals may nest inside them. |
| `evidence/timings/startup-v1-<incarnation>-*.json` on the host | Native lifecycle helper, schema `openswarm.lifecycle.startup-profile.v1`. Bounded immutable preparation, START, first-Ready and accounting records. The export manifest pins their copied bytes. |
| `evidence/timings/factory-v1-<incarnation>-*.json` on the host | Native lifecycle helper, schema `openswarm.lifecycle.factory-profile.v1`, enabled by the same helper switch. One factory summary and one covering checkpoint, with separate queue and publication accounting. The export manifest pins their copied bytes. |
| `world/startup-profile.json` on the host | Native live-world service, schema `openswarm.world-startup-profile.v1`. Bounded startup milestones and synchronous initialization RPC stages, published while the service remains alive. The export manifest pins the copied bytes. |

Setup client durations use the controller's monotonic clock. Remote bootstrap
durations use the host's monotonic clock and include the timer helper's process
startup overhead. Rust intervals use process-local `Instant` values. Helper
preparation offsets start at helper entry; each START/Ready pair has its own
handle-registration origin. World milestones share that world process's origin.
Host, controller and guest clocks are not subtracted. Nested intervals are not
independent costs and must not be summed.

Factory diagnostics separate blocking-worker dispatch, execution and return to
the async caller. Fixed tool, kernel, rootfs and bundle classes distinguish fresh
copies from reused sealed files. Counts, observed bytes and aggregate durations
cover copying, the two existing file syncs, permission changes, complete target
verification and directory sync. Artifact durations contain these operation
totals; the worker interval also contains validation, cache lookup and provider
setup. The one-slot diagnostic queue retains no paths or digests. An incomplete
worker, failed operation, overflow, lost summary or missing covering checkpoint
prevents complete factory coverage. Each factory file is at most 16 KiB; these
two files do not consume the startup profile's limits or alter its accounting.

The controller export also retains egress and execute phase diagnostics. Fixed
execute labels cover the nonroot security check, deployment-config write,
initial detached-state check and controller launch. Polling and post-run
collection do not consume diagnostic records. The execute phase duration covers
the whole operation, including the workload, rather than only launch. Earlier
exports can lack these phases; absent coverage is unknown, not zero time.

The helper retains at most 4,096 observation files, eight preparation files,
256 live checkpoints and one final checkpoint per incarnation, each at most
16 KiB. Live checkpoints describe the received and durably retained prefix and
explicit queue/writer loss. A complete cohort can be checked before service
shutdown by its expected handles and a covering checkpoint. Only a final record
with closed producers reconciles the whole incarnation. Diagnostic temporary files
use the separate root-only `evidence/startup-staging/` directory and are excluded
from exports. Ordinary export stops
registered services before packing; successful diagnostic shutdown therefore
retains that final record. A missing final record leaves shutdown coverage
unavailable. The world file is at most
32 KiB with 32 initialization RPC records; the API marker means accept tasks were
spawned, not that a request completed. A `.pending` file is incomplete publication.

These records contain no model bodies, commands or credentials. Private diagnostics
are excluded from `public/` and the screened archive. Older kits lack these
records; absent measurements never become zero-duration observations.

## A native run's `public/` directory

On a native host (`openswarm run --on`, `src/docs/DEPLOY.md`) every service runs as its own user and its record is
private to it: root's receipts under `evidence/`, the Witness's journal under `witness/`, the gateway's ledger under
`gateway/`. The collector never reads those. Each producer publishes an approved projection of its own record under
`/var/lib/openswarm/<run>/public/` (root 0755; every file pre-created by registration and owned by the one service
that writes it, so the set of public files is fixed before the run starts), and `openswarm collector --once` builds
`live/` from `public/` alone ([`LIVE_API.md` §6, N1 to N5](../specs/LIVE_API.md#6-producer-changes)).

| File | Written by | What it holds |
|---|---|---|
| `public/plan.json` | the controller, before the first START | the run's plan, `openswarm.plan/1`, the same document the development run writes as `plan.json`, with `sourceName` the run directory's name (a plan without it gets the directory's name from the collector) |
| `public/lifecycle.jsonl` | the lifecycle helper (root), one line per receipt as it is committed | `{seq, atMs, participant, role, state, failure, fact}`: the receipt's sequence, the helper's wall clock, the recipe's participant (`local/agent-N`, `world`, `world-replay`), the guest's role and state, and the guest fact without guest text (a `log` fact is `{k: "log", bytes}`); never the startup readback. The receipts themselves are unchanged |
| `public/world/events.jsonl`, `public/world/stats.jsonl`, `public/world/final.json` | the world server | the bytes the development run writes at the record's root; on native the world server writes them here and nowhere else (the Witness's journal is the authoritative copy) |
| `public/world/state.jsonl` | the world server, when the run records world state | the [world state record](#the-world-state-record), the bytes the development run writes as `world/state.jsonl`. The world's `state` call goes through the Witness like every world call; the Witness replay does not compare the record yet |
| `public/world/actions.jsonl` | the Witness, at seal, from its own `inputs.jsonl` | one line per input without its body: `{k, seq, t}` plus `agent` and `a` (the verb) on an `act`, `req` when the input carries one, `why` on a close |
| `public/calls.jsonl` | the gateway, through its bounded writer thread | the `dispatched` lines of the development `calls.jsonl`, and every `spend.jsonl` line after its reply with `phase: settled` (or `refused`); never the ledger |
| `public/bodies.jsonl` | the gateway, from its bodies writer thread, only for a run with `gateway.record_bodies` and `archive.enabled` | the same bytes as `gateway/bodies.jsonl`, each line appended right after the private file took it ([`LIVE_API.md` §9.2](../specs/LIVE_API.md#92-call-bodies)) |
| `public/access.jsonl` | the edge, from its batch writer | the same lines as `edge/access.jsonl` |
| `public/seal.json` | the controller, last | `openswarm.seal/1`: `{atMs, outcome: {ok, phase, why, closeReason}, wallMs, verdict: {match, by: "witness"}, agents, files, provenance}`, the native stand-in for `manifest.json` and `replay.json`. `files` is the digest table of every other regular file of `public/` and `public/world/` once the gateway's ledger reconciled completely, so the gateway and the edge no longer append to `public/calls.jsonl`, `{"public/<file>": "sha256:<hex>"}`, the native run's manifest file table: the run digest and an `imp-<digest>` rid come from it by the development rule. It is absent when the ledger did not reconcile or the controller could not read a file (or in a seal written before it existed); the run digest is then null. `provenance`, only for an archived run, is what the host holds about the run's inputs, gathered after every guest stopped ([below](#provenancejson)) |

The edge's `edge/connections.jsonl` (connection opens, closes and refusals) stays private: it has no `public/` copy, so
neither the seal's file table nor the collector sees it. A public file is an approved projection fixed at registration
(LIVE_API N1 to N4); the connection log is a diagnostic for the edge's own slot limit, and the host export carries it
instead.

The collector writes `live/coverage.json` (`openswarm.coverage/1`) with every source it expects for the layout, whether
the file was present and how many lines it read, dropped or found malformed; a run whose edge or world wrote nothing
public lists that source as missing instead of failing. On a native run `live/perf/` is not built, because its
extractor reads development-root records that are private there; `coverage.json` lists it as missing until public
sources for it exist (OpenSwarm #8 A15). `live/calls/` is built from `public/bodies.jsonl` as a development run builds
it from `bodies.jsonl`. Its `archive` field says what became of the archive bundle:
`off` (the plan has no enabled `archive` block), `written` (with the bundle's path, size, sha256, `at` the instant its
members carry, `partial` and `failure`) or `failed` with the error, so a bundle that was not written is never silent;
the copy inside the bundle says `pending`, since it is written before the bundle completes. With archiving on, once
the run ended (sealed, or packed by `--final`), `coverage.json` also carries `partial` and `failure` at its top level,
as `bundle.json` does; with archiving off it is as before. Registration pre-creates `archive/` beside `live/` (the collector's, setgid to the
provider's group) because the collector unit's root is read-only, and the host's push step reports the recorded
failure in `push.json`'s `notice` and `collector` fields. `live/` on a native host is `openswarm-collector`'s (uid
2007, group-readable for the provider); the provider (uid 2008) reads only `live/`.

## Play records and sweeps

`openswarm play --record DIR` writes a smaller record of a scripted game: the inputs, events, final state and
the determinism and replay verdicts, enough for `compare` and `repeat`. `openswarm sweep` writes one record per
arm under `runs/sweeps/<sweep>/` with `sweep.json` listing every arm and its outcome, failures included.

## Reading a record

```sh
openswarm replay runs/<run>                 # the verdict again, from a fresh engine
openswarm report runs/<run>                 # report.md again, from the record
openswarm compare runs/<run> --lab          # beside the lab's measures, labelled
jq -c 'select(.agent=="agent-7")' runs/<run>/inputs.jsonl   # one agent's actions
```

Every `.jsonl` file is one JSON object per line and safe to read while the run is live; the collector does
exactly that.
